//! Gateway sign-in RPCs share credentials with inference and bind cancellation to the initiating connection.
//! Cancellation is acknowledged only after the active login releases its slot.

use super::*;
use crate::gateway_oauth_notifications::status_fields;
use crate::transport::ConnectionId;
use codex_app_server_protocol::GatewayOAuthCancelResponse;
use codex_app_server_protocol::GatewayOAuthLoginResponse;
use codex_app_server_protocol::GatewayOAuthReadResponse;
use codex_login::OAuthSessionError;
use codex_login::OAuthSessionManager;
use codex_model_provider::GatewayAuthManager;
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

impl AccountRequestProcessor {
    async fn gateway_client(
        &self,
        model_provider: Option<String>,
    ) -> Result<(Arc<Config>, Option<Arc<OAuthSessionManager>>), JSONRPCErrorError> {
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
        let session = manager
            .as_deref()
            .and_then(GatewayAuthManager::oauth_session);
        // Keep sign-in status alive when clients alternate between providers.
        if let Some(manager) = &manager {
            self.gateway_clients
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(config.model_provider_id.clone(), Arc::clone(manager));
        }
        Ok((config, session))
    }

    pub(super) async fn logout_gateway(&self) -> Result<(), JSONRPCErrorError> {
        // Resolve the current provider exactly as sign-in does. Never delete a grant
        // selected from stale startup configuration if the active config is unreadable.
        let session = match self.gateway_client(/*model_provider*/ None).await {
            Ok((_, session)) => session,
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
        if let Some(session) = session {
            let _attempt = session
                .try_start_login()
                .map_err(|err| internal_error(format!("gateway logout failed: {err}")))?;
            session
                .logout()
                .await
                .map_err(|err| internal_error(format!("gateway logout failed: {err}")))?;
        }
        Ok(())
    }

    pub(crate) async fn gateway_oauth_read(
        &self,
        params: codex_app_server_protocol::GatewayOAuthReadParams,
    ) -> Result<GatewayOAuthReadResponse, JSONRPCErrorError> {
        let (config, client) = self.gateway_client(params.model_provider).await?;
        let supports_device_auth = client
            .as_ref()
            .is_some_and(|client| client.config().device_authorization_url.is_some());
        let state = if let Some(client) = client {
            let status = client
                .status()
                .await
                .map_err(|err| internal_error(err.to_string()))?;
            Some(status_fields(status))
        } else {
            None
        };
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
        let (config, client) = self.gateway_client(params.model_provider).await?;
        let client = client
            .ok_or_else(|| invalid_request("The selected provider does not use gateway OAuth"))?;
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
            if client.config().device_authorization_url.is_none() {
                return Err(invalid_request(
                    "The gateway does not support device authorization",
                ));
            }
            let saved = client.as_ref().clone().without_interactive_login();
            let credentials = tokio::select! {
                result = saved.resolve_access_token() => result,
                _ = cancel.cancelled() => return Err(invalid_request("Gateway sign-in cancelled")),
            };
            match credentials {
                Ok(_) => return Ok(GatewayOAuthLoginResponse { prompt: None }),
                Err(err)
                    if matches!(
                        err.get_ref()
                            .and_then(|err| err.downcast_ref::<OAuthSessionError>()),
                        Some(OAuthSessionError::LoginRequired)
                    ) => {}
                Err(err) => return Err(internal_error(err.to_string())),
            }
            let (prompt_tx, prompt_rx) = tokio::sync::oneshot::channel();
            let login_id = uuid::Uuid::new_v4().to_string();
            let provider_id = config.model_provider_id.clone();
            let outgoing = Arc::clone(&self.outgoing);
            let login = tokio::spawn(async move {
                let result = client
                    .login_with_device_code(cancel.cancelled(), |prompt| {
                        let _ = prompt_tx.send(codex_app_server_protocol::GatewayOAuthPrompt {
                            login_id: login_id.clone(),
                            verification_url: prompt.verification_uri.to_string(),
                            user_code: prompt.user_code.clone(),
                        });
                    })
                    .await;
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
            return match prompt_rx.await {
                Ok(prompt) => Ok(GatewayOAuthLoginResponse {
                    prompt: Some(prompt),
                }),
                Err(_) => {
                    login
                        .await
                        .map_err(|err| internal_error(err.to_string()))?
                        .map_err(|err| internal_error(err.to_string()))?;
                    Ok(GatewayOAuthLoginResponse { prompt: None })
                }
            };
        }
        let (url_tx, url_rx) = tokio::sync::oneshot::channel();
        let login = client.login_with_browser(cancel.cancelled(), |url| {
            let _ = url_tx.send(url.to_string());
        });
        tokio::pin!(login);
        let result = tokio::select! {
            result = &mut login => result,
            url = url_rx => {
                if let Ok(url) = url {
                    self.outgoing.send_server_notification_to_connections(&[owner], ServerNotification::GatewayOAuthChanged(codex_app_server_protocol::GatewayOAuthChangedNotification {
                        login_id: None, auth_url: Some(url), provider_id: config.model_provider_id.clone(),
                        status: codex_app_server_protocol::GatewayOAuthStatus::Started, error: None,
                    })).await;
                }
                login.await
            }
        };
        result.map_err(|err| internal_error(err.to_string()))?;
        drop(guard);
        Ok(GatewayOAuthLoginResponse { prompt: None })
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
