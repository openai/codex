//! Forward OAuth progress for every configured provider sharing the changed grant.

use crate::config_manager::ConfigManager;
use crate::outgoing_message::OutgoingMessageSender;
use codex_app_server_protocol::GatewayOAuthChangedNotification;
use codex_app_server_protocol::GatewayOAuthStatus;
use codex_app_server_protocol::ServerNotification;
use codex_login::AuthManager;
use codex_login::GatewayAuthStatus;
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::task::AbortOnDropHandle;

/// The picker shows one status per provider. No OAuth sessions means no status.
pub(crate) fn provider_status(
    statuses: impl IntoIterator<Item = GatewayAuthStatus>,
) -> Option<GatewayAuthStatus> {
    use GatewayAuthStatus::Failed;
    use GatewayAuthStatus::NotReady;
    use GatewayAuthStatus::Started;
    use GatewayAuthStatus::Succeeded;

    // Keep the prompt visible while any sign-in is in progress, even if another
    // session failed. Otherwise, show the last failure in session order. If none
    // failed, the provider stays `NotReady` until every session has succeeded.
    statuses
        .into_iter()
        .reduce(|current, next| match (current, next) {
            (Started, _) | (_, Started) => Started,
            (_, Failed { message }) | (Failed { message }, _) => Failed { message },
            (NotReady, _) | (_, NotReady) => NotReady,
            (Succeeded, Succeeded) => Succeeded,
        })
}

pub(crate) fn status_fields(status: GatewayAuthStatus) -> (GatewayOAuthStatus, Option<String>) {
    match status {
        GatewayAuthStatus::NotReady => (GatewayOAuthStatus::NotReady, None),
        GatewayAuthStatus::Started => (GatewayOAuthStatus::Started, None),
        GatewayAuthStatus::Succeeded => (GatewayOAuthStatus::Succeeded, None),
        GatewayAuthStatus::Failed { message } => (GatewayOAuthStatus::Failed, Some(message)),
    }
}

pub(crate) fn spawn(
    auth_manager: Arc<AuthManager>,
    config_manager: ConfigManager,
    outgoing: Arc<OutgoingMessageSender>,
) -> AbortOnDropHandle<()> {
    let mut events = codex_login::subscribe_gateway_auth_status(&auth_manager.runtime_config());
    AbortOnDropHandle::new(tokio::spawn(async move {
        loop {
            let change = match events.recv().await {
                Ok(change) => change,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            };
            let Ok(config) = config_manager
                .load_latest_config(/*fallback_cwd*/ None)
                .await
            else {
                continue;
            };
            for (provider_id, provider) in &config.model_providers {
                let Ok(Some(manager)) = codex_model_provider::create_model_provider(
                    provider.clone(),
                    Some(Arc::clone(&auth_manager)),
                )
                .gateway_auth_manager() else {
                    continue;
                };
                if !manager
                    .oauth_sessions()
                    .any(|session| session.shares_credentials_with(&change.config))
                {
                    continue;
                }
                // A shared sign-in can finish for one provider while another
                // still needs a credential. Both need an update after "started".
                let Some(state) = provider_status(manager.oauth_sessions().map(|session| {
                    if session.shares_credentials_with(&change.config) {
                        change.status.clone()
                    } else {
                        session.snapshot_status()
                    }
                })) else {
                    continue;
                };
                let (status, error) = status_fields(state);
                outgoing
                    .send_server_notification(ServerNotification::GatewayOAuthChanged(
                        GatewayOAuthChangedNotification {
                            login_id: None,
                            auth_url: None,
                            provider_id: provider_id.clone(),
                            status,
                            error,
                        },
                    ))
                    .await;
            }
        }
    }))
}
