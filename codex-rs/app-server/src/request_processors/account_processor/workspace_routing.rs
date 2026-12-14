//! Discovers routing for the selected ChatGPT workspace without crossing auth owners.
//! Discovery is coordinated per routing key; a cache miss never proves independence.
//! Credential refreshes invalidate the cache, but do not cancel same-owner discovery.
//! Model sessions retain their original bootstrap scope across configuration changes.

use super::*;
use codex_app_server_protocol::AccountRoutingOverride;
use codex_app_server_protocol::AccountUpdateReason;
use codex_backend_client::AccountEntry;
use codex_cloud_config::configured_discovery_url;
use codex_config::ConfigLoadError;
use codex_core::config::ProjectLayers::FromSession;
use codex_core::config::ProjectLayers::Refreshed;
use codex_http_client::NetworkPolicyDenied;
use codex_login::RefreshTokenError;
use codex_login::WorkspaceRouting;
use codex_login::WorkspaceRoutingRequest;
use codex_login::WorkspaceRoutingResolver;
use codex_login::auth::RefreshTokenFailedError;
use codex_model_provider::ProviderAccount;
use codex_model_provider::ProviderAccountError;
use codex_model_provider::ProviderAccountState;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Weak;
use tokio::sync::Semaphore;
use url::Url;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct WorkspaceRoutingKey {
    auth_generation: u64,
    chatgpt_account_id: String,
    discovery_override: Option<String>,
    effective_chatgpt_base_url: String,
    required_chatgpt_base_url: Option<String>,
}

// Results live through same-key waiters, even if another key replaces the cache.
// Weak entries are pruned on the next read after those requests finish.
pub(super) type WorkspaceRoutingFetches = HashMap<WorkspaceRoutingKey, Weak<WorkspaceRoutingFetch>>;

pub(super) struct WorkspaceRoutingFetch {
    discovery: Semaphore,
    routing: Mutex<Option<CachedWorkspaceRouting>>,
}

#[derive(Clone)]
pub(super) struct CachedWorkspaceRouting {
    key: WorkspaceRoutingKey,
    routing: WorkspaceRouting,
    name: Option<String>,
}

pub(super) struct AccountRead {
    account_state: ProviderAccountState,
    user_id: Option<String>,
    pub(super) workspace_routing: Option<WorkspaceRouting>,
    workspace_name: Option<String>,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(super) enum AccountReadError {
    #[error(transparent)]
    InvalidAccount(#[from] ProviderAccountError),
    #[error(transparent)]
    Routing(#[from] WorkspaceRoutingError),
}

/// Routing failures carry no account, URL, or backend data. Config failures retain
/// only a location or structured error category, never the raw config error.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(super) enum WorkspaceRoutingError {
    #[error("failed to load workspace requirements: {0}")]
    RequirementsLoad(String),
    #[error("workspace routing requires a ChatGPT account id")]
    MissingAccountId,
    #[error("workspace routing discovery cancelled")]
    DiscoveryCancelled,
    #[error("account changed during workspace routing discovery")]
    AccountChanged,
    #[error("workspace routing discovery unauthorized (401)")]
    DiscoveryUnauthorized,
    #[error(transparent)]
    RefreshTokenRejected(RefreshTokenFailedError),
    #[error("workspace routing discovery failed")]
    DiscoveryFailed,
    #[error("selected workspace missing from routing discovery")]
    MissingWorkspace,
    #[error("duplicate workspace in routing discovery")]
    DuplicateWorkspace,
    #[error("failed to reload workspace requirements: {0}")]
    RequirementsReload(String),
    #[error("configuration changed during workspace routing discovery; retry account/read")]
    ConfigurationChanged,
    #[error("invalid model provider URL")]
    InvalidProviderUrl,
    #[error("invalid ChatGPT backend URL")]
    InvalidBootstrapUrl,
    #[error("invalid session ChatGPT backend URL")]
    InvalidSessionBootstrapUrl,
    #[error("ChatGPT backend changed; start a new thread before sending more content")]
    SessionBackendChanged,
    #[error("workspace routing discovery cancelled during shutdown")]
    Shutdown,
    #[error("workspace routing discovery timed out")]
    DiscoveryTimeout,
    #[error("workspace routing discovery missing backend origin")]
    MissingBackendOrigin,
    #[error("workspace routing discovery has invalid account routing override")]
    InvalidRoutingOverride,
    #[error("workspace routing discovery must return an origin")]
    BackendIsNotOrigin,
    #[error("required ChatGPT backend conflicts with workspace routing")]
    BackendConflict,
    #[error("Sign in to a government workspace to use the configured government backend.")]
    GovernmentWorkspaceRequired,
    #[error("invalid workspace backend URL")]
    InvalidBackendUrl,
    #[error("workspace backend must use an HTTPS origin without credentials")]
    InvalidBackendOrigin,
}

fn workspace_config_load_reason(error: &io::Error) -> String {
    // Parser messages and cloud bundle errors can quote secrets, even without
    // their source snippets. Retain only structured diagnostics before these
    // errors reach JSON-RPC clients, login notifications, or tracing.
    let mut current = error
        .get_ref()
        .map(|source| source as &(dyn std::error::Error + 'static));
    while let Some(source) = current {
        if let Some(config) = source.downcast_ref::<ConfigLoadError>() {
            let config = config.config_error();
            let start = config.range.start;
            // Non-file diagnostics store a display name, which can contain
            // backend-supplied policy names and IDs, in this field.
            if !config.path.is_absolute() {
                return format!(
                    "invalid non-file configuration at line {}, column {}",
                    start.line, start.column
                );
            }
            return format!(
                "invalid configuration at {}:{}:{}",
                config.path.display(),
                start.line,
                start.column
            );
        }
        if let Some(cloud) = source.downcast_ref::<CloudConfigBundleLoadError>() {
            let reason = match cloud.code() {
                CloudConfigBundleLoadErrorCode::Timeout => "request timed out",
                CloudConfigBundleLoadErrorCode::Auth
                | CloudConfigBundleLoadErrorCode::RequestFailed => {
                    // Cloud loading currently erases the typed denial. Match
                    // only known safe policy messages, never forward raw text.
                    let message = cloud.to_string();
                    if let Some(policy) = [
                        NetworkPolicyDenied::Unavailable,
                        NetworkPolicyDenied::Destination,
                        NetworkPolicyDenied::Revoked,
                        NetworkPolicyDenied::UnsupportedTransport,
                    ]
                    .into_iter()
                    .find(|policy| policy.to_string() == message)
                    {
                        return policy.to_string();
                    }
                    if cloud.code() == CloudConfigBundleLoadErrorCode::Auth {
                        "authentication failed"
                    } else {
                        "request failed"
                    }
                }
                CloudConfigBundleLoadErrorCode::InvalidBundle => "invalid bundle",
                CloudConfigBundleLoadErrorCode::Internal => "internal error",
            };
            return match cloud.status_code() {
                Some(status) => format!("cloud config: {reason} (HTTP {status})"),
                None => format!("cloud config: {reason}"),
            };
        }
        if let Some(policy) = source.downcast_ref::<NetworkPolicyDenied>() {
            return policy.to_string();
        }
        current = source.source();
    }
    // Use the OS error or kind, never an untyped error's potentially secret message.
    match error.raw_os_error() {
        Some(code) => io::Error::from_raw_os_error(code).to_string(),
        None => error.kind().to_string(),
    }
}

impl WorkspaceRoutingResolver for AccountRequestProcessor {
    fn resolve(
        &self,
        request: WorkspaceRoutingRequest,
    ) -> Pin<Box<dyn Future<Output = io::Result<Option<WorkspaceRouting>>> + Send + '_>> {
        Box::pin(async move {
            self.read_account(Some(&request))
                .await
                .map(|account| account.workspace_routing)
                .map_err(|error| match error {
                    AccountReadError::InvalidAccount(error) => io::Error::other(error),
                    AccountReadError::Routing(WorkspaceRoutingError::RefreshTokenRejected(
                        error,
                    )) => io::Error::new(io::ErrorKind::PermissionDenied, error),
                    AccountReadError::Routing(error) => io::Error::new(
                        if error == WorkspaceRoutingError::DiscoveryUnauthorized {
                            io::ErrorKind::PermissionDenied
                        } else {
                            io::ErrorKind::Other
                        },
                        error,
                    ),
                })
        })
    }
}

impl AccountRequestProcessor {
    pub(super) async fn read_account_for_background_workspace_routing(
        &self,
    ) -> Result<Option<AccountRead>, AccountReadError> {
        if !self
            .auth_manager
            .auth_cached()
            .as_ref()
            .is_some_and(CodexAuth::is_chatgpt_auth)
        {
            return Ok(None);
        }

        self.read_account(/*request*/ None).await.map(Some)
    }

    pub(crate) fn notify_workspace_routing_to_connection(&self, connection_id: ConnectionId) {
        let processor = self.clone();
        let auth_changes = self.auth_manager.auth_change_state_receiver();
        let owner_generation = auth_changes.borrow().owner_generation;
        tokio::spawn(async move {
            if auth_changes.borrow().owner_generation != owner_generation {
                return;
            }
            if let Ok(Some(response)) = processor
                .read_account_for_background_workspace_routing()
                .await
                && response.workspace_routing.is_some()
                && auth_changes.borrow().owner_generation == owner_generation
            {
                let mut notification = processor.current_account_updated_notification();
                notification.reason = Some(AccountUpdateReason::WorkspaceRoutingReady);
                processor
                    .outgoing
                    .send_account_notification(
                        Some(connection_id),
                        &auth_changes,
                        owner_generation,
                        AccountNotification::Updated(notification),
                    )
                    .await;
            }
        });
    }

    pub(crate) async fn get_account(
        &self,
        params: GetAccountParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.refresh_token_if_requested(params.refresh_token).await;
        let read = self
            .read_account(/*request*/ None)
            .await
            .map_err(|error| match error {
                AccountReadError::InvalidAccount(error) => invalid_request(error.to_string()),
                AccountReadError::Routing(
                    error @ WorkspaceRoutingError::GovernmentWorkspaceRequired,
                ) => {
                    let mut error = invalid_request(error.to_string());
                    error.data = Some(serde_json::json!({
                        "reason": "governmentWorkspaceRequired",
                        "action": "relogin",
                    }));
                    error
                }
                AccountReadError::Routing(error) => internal_error(error.to_string()),
            })?;
        let mut account = read.account_state.account.map(Account::from);
        if let Some(Account::Chatgpt { workspace_name, .. }) = &mut account {
            *workspace_name = read.workspace_name;
        }
        Ok(Some(
            GetAccountResponse {
                account,
                user_id: read.user_id,
                requires_openai_auth: read.account_state.requires_openai_auth,
                workspace_routing: read.workspace_routing.map(|routing| {
                    codex_app_server_protocol::WorkspaceRouting {
                        chatgpt_account_id: routing.chatgpt_account_id,
                        backend_origin: routing.backend_origin,
                        account_routing_override: match routing.account_routing_override.as_str() {
                            "NO_CONSTRAINT" => AccountRoutingOverride::NoConstraint,
                            "us" => AccountRoutingOverride::Us,
                            "us_cr" => AccountRoutingOverride::UsCr,
                            _ => unreachable!("routing discovery validates the override"),
                        },
                    }
                }),
            }
            .into(),
        ))
    }

    pub(super) async fn read_account(
        &self,
        request: Option<&WorkspaceRoutingRequest>,
    ) -> Result<AccountRead, AccountReadError> {
        let mut auth_changes = self.auth_manager.auth_change_state_receiver();
        let auth_state = *auth_changes.borrow_and_update();
        let current_auth_changes = auth_changes.clone();
        let read = Box::pin(async {
            let session = request.and_then(|request| request.session.as_ref());
            let load_config = |layers| {
                self.config_manager
                    .load_workspace_routing_config(session.map(Arc::as_ref), layers)
            };
            // Project config cannot select the provider or backend. If the snapshot
            // conflicts with current user settings, retry once with the current files.
            let has_candidate = session.is_some() && self.workspace_routing.lock().await.is_some();
            let mut fresh = None;
            let result = if let Some(session) = session.filter(|_| has_candidate)
                && self
                    .config_manager
                    .routing_layers_unchanged(session)
                    .await
                    .unwrap_or(false)
            {
                Ok(Arc::clone(session))
            } else if has_candidate && let Ok(config) = load_config(FromSession).await {
                Ok(Arc::new(config.workspace_routing_session()))
            } else {
                load_config(Refreshed)
                    .await
                    .map(|config| Arc::new(fresh.insert(config).workspace_routing_session()))
            };
            let config = match result {
                Ok(config) => config,
                Err(_)
                    if !self
                        .auth_manager
                        .auth_cached()
                        .as_ref()
                        .is_some_and(CodexAuth::is_chatgpt_auth) =>
                {
                    Arc::new(self.config.workspace_routing_session())
                }
                Err(error) => {
                    return Err(WorkspaceRoutingError::RequirementsLoad(
                        workspace_config_load_reason(&error),
                    )
                    .into());
                }
            };
            let auth = self.auth_manager.auth_cached();
            let provider = create_model_provider(
                config.model_provider.clone(),
                Some(self.auth_manager.clone()),
            );
            let account_state = provider
                .account_state()
                .map_err(AccountReadError::InvalidAccount)?;
            let user_id = auth
                .as_ref()
                .filter(|_| {
                    matches!(
                        &account_state.account,
                        Some(ProviderAccount::Chatgpt { .. })
                    )
                })
                .and_then(CodexAuth::get_chatgpt_user_id);
            let mut workspace_routing = if let Some((auth, account_id)) = auth
                .as_ref()
                .filter(|auth| {
                    auth.is_chatgpt_auth()
                        && (request.is_some()
                            || matches!(
                                account_state.account,
                                Some(ProviderAccount::Chatgpt { .. })
                            ))
                })
                .and_then(|auth| auth.get_account_id().map(|account_id| (auth, account_id)))
            {
                if account_id.is_empty() {
                    return Err(WorkspaceRoutingError::MissingAccountId.into());
                }
                let required_chatgpt_base_url = config
                    .config_layer_stack
                    .requirements_toml()
                    .chatgpt_base_url
                    .clone();
                let key = WorkspaceRoutingKey {
                    auth_generation: auth_state.generation,
                    chatgpt_account_id: account_id.clone(),
                    discovery_override: configured_discovery_url(&config.config_layer_stack)
                        .map(str::to_owned),
                    effective_chatgpt_base_url: config.chatgpt_base_url.clone(),
                    required_chatgpt_base_url: required_chatgpt_base_url.clone(),
                };
                let fetch = {
                    let mut fetches = self.workspace_routing_fetches.lock().await;
                    fetches.retain(|_, fetch| fetch.strong_count() > 0);
                    if let Some(fetch) = fetches.get(&key).and_then(Weak::upgrade) {
                        fetch
                    } else {
                        let fetch = Arc::new(WorkspaceRoutingFetch {
                            discovery: Semaphore::new(/*permits*/ 1),
                            routing: Mutex::new(/*t*/ None),
                        });
                        fetches.insert(key.clone(), Arc::downgrade(&fetch));
                        fetch
                    }
                };
                let cached_route = async || {
                    if let Some(cached) = fetch.routing.lock().await.clone() {
                        return Some(cached);
                    }
                    self.workspace_routing
                        .lock()
                        .await
                        .as_ref()
                        .filter(|cached| cached.key == key)
                        .cloned()
                };
                let routing = 'resolve: {
                    if let Some(cached) = cached_route().await {
                        break 'resolve cached;
                    }
                    let reload_config = async || {
                        let latest_config = load_config(Refreshed).await.map_err(|error| {
                            WorkspaceRoutingError::RequirementsReload(workspace_config_load_reason(
                                &error,
                            ))
                        })?;
                        if latest_config.chatgpt_base_url != config.chatgpt_base_url
                            || configured_discovery_url(&latest_config.config_layer_stack)
                                != key.discovery_override.as_deref()
                            || latest_config.model_provider_id != config.model_provider_id
                            || latest_config
                                .config_layer_stack
                                .requirements_toml()
                                .chatgpt_base_url
                                != required_chatgpt_base_url
                        {
                            return Err(WorkspaceRoutingError::ConfigurationChanged);
                        }
                        Ok(latest_config)
                    };
                    // Project I/O can stall on a network drive. Let other sessions with
                    // the same key discover a route while we load this project's settings.
                    let config = match &fresh {
                        Some(config) => config,
                        None => &reload_config().await?,
                    };
                    let _permit = fetch
                        .discovery
                        .acquire()
                        .await
                        .map_err(|_| WorkspaceRoutingError::DiscoveryCancelled)?;
                    if let Some(cached) = cached_route().await {
                        break 'resolve cached;
                    }
                    let runtime = self
                        .thread_manager
                        .runtime_auth_for_config(config)
                        .map_err(|_| WorkspaceRoutingError::DiscoveryFailed)?;
                    let mut recovery = self.auth_manager.unauthorized_recovery();
                    let mut discovery_auth = auth.clone();
                    let mut discovery_generation = auth_state.generation;
                    let response = loop {
                        let client = BackendClient::from_auth_with_runtime(
                            codex_cloud_config::account_check_base_url(
                                &config.config_layer_stack,
                                discovery_auth.is_fedramp_account(),
                            ),
                            &discovery_auth,
                            config.http_client_factory(),
                            runtime.as_ref(),
                            /*headers*/ &Default::default(),
                        )
                        .await
                        .map_err(|_| WorkspaceRoutingError::DiscoveryFailed)?;
                        match client.get_accounts_check().await {
                            Ok(response) => break response,
                            Err(error) => {
                                let unauthorized = error.is_unauthorized();
                                if unauthorized && recovery.has_next() {
                                    let result = recovery.next().await;
                                    let refreshed = *current_auth_changes.borrow();
                                    if refreshed.owner_generation != auth_state.owner_generation {
                                        return Err(WorkspaceRoutingError::AccountChanged.into());
                                    }
                                    if let Err(error) = result
                                        && refreshed.generation == discovery_generation
                                    {
                                        let cached_failure = self
                                            .auth_manager
                                            .refresh_failure_for_auth(&discovery_auth);
                                        if let RefreshTokenError::Permanent(failed) = error
                                            && !self.auth_manager.has_external_auth()
                                            && cached_failure.as_ref() == Some(&failed)
                                        {
                                            return Err(
                                                WorkspaceRoutingError::RefreshTokenRejected(failed)
                                                    .into(),
                                            );
                                        }
                                        return Err(
                                            WorkspaceRoutingError::DiscoveryUnauthorized.into()
                                        );
                                    }
                                    discovery_generation = refreshed.generation;
                                    discovery_auth = self
                                        .auth_manager
                                        .auth_cached()
                                        .ok_or(WorkspaceRoutingError::AccountChanged)?;
                                    continue;
                                }
                                return Err(if unauthorized {
                                    WorkspaceRoutingError::DiscoveryUnauthorized
                                } else {
                                    WorkspaceRoutingError::DiscoveryFailed
                                }
                                .into());
                            }
                        }
                    };
                    let mut accounts = response
                        .accounts
                        .into_iter()
                        .filter(|account| account.id == account_id);
                    let mut entry = accounts
                        .next()
                        .ok_or(WorkspaceRoutingError::MissingWorkspace)?;
                    if accounts.next().is_some() {
                        return Err(WorkspaceRoutingError::DuplicateWorkspace.into());
                    }
                    // Compare rebuilt providers on both sides of discovery. A session
                    // can have in-memory retry overrides, for example in Guardian.
                    if reload_config().await?.model_provider != config.model_provider {
                        return Err(WorkspaceRoutingError::ConfigurationChanged.into());
                    }
                    let name = entry.name.take();
                    let routing = resolve_routing(
                        entry,
                        required_chatgpt_base_url.as_deref(),
                        &config.chatgpt_base_url,
                    )?;
                    let routing = CachedWorkspaceRouting {
                        key: WorkspaceRoutingKey {
                            auth_generation: discovery_generation,
                            ..key
                        },
                        routing,
                        name,
                    };
                    {
                        let mut cached = self.workspace_routing.lock().await;
                        if current_auth_changes.borrow().owner_generation
                            != auth_state.owner_generation
                        {
                            return Err(WorkspaceRoutingError::AccountChanged.into());
                        }
                        // Same-owner refresh can complete a newer discovery first.
                        if current_auth_changes.borrow().generation == discovery_generation {
                            *cached = Some(routing.clone());
                        }
                    }
                    *fetch.routing.lock().await = Some(routing.clone());
                    routing
                };
                Some(routing)
            } else {
                *self.workspace_routing.lock().await = None;
                None
            };
            if let Some(request) = request.filter(|_| workspace_routing.is_some()) {
                let origin = Url::parse(&request.provider_base_url)
                    .map_err(|_| WorkspaceRoutingError::InvalidProviderUrl)?
                    .origin();
                let bootstrap_origin = Url::parse(&config.chatgpt_base_url)
                    .map_err(|_| WorkspaceRoutingError::InvalidBootstrapUrl)?
                    .origin();
                let session_bootstrap_origin = Url::parse(&request.chatgpt_base_url)
                    .map_err(|_| WorkspaceRoutingError::InvalidSessionBootstrapUrl)?
                    .origin();
                let selected_backend = workspace_routing.as_ref().is_some_and(|routing| {
                    routing.routing.backend_origin == origin.ascii_serialization()
                });
                let workspace_bound = request.previously_routed
                    || request.provider_base_url == codex_model_provider::CHATGPT_CODEX_BASE_URL
                    || origin == session_bootstrap_origin
                    || (session_bootstrap_origin == bootstrap_origin && selected_backend);
                if !workspace_bound {
                    workspace_routing = None;
                } else if session_bootstrap_origin != bootstrap_origin {
                    return Err(WorkspaceRoutingError::SessionBackendChanged.into());
                }
            }
            let (workspace_routing, workspace_name) = workspace_routing
                .map(|workspace| (Some(workspace.routing), workspace.name))
                .unwrap_or_default();
            Ok(AccountRead {
                account_state,
                user_id,
                workspace_routing,
                workspace_name,
            })
        });
        let result = tokio::select! {
            biased;
            _ = self.workspace_routing_shutdown.cancelled() => {
                return Err(WorkspaceRoutingError::Shutdown.into());
            }
            _ = auth_changes.wait_for(|state| state.owner_generation != auth_state.owner_generation) => {
                return Err(WorkspaceRoutingError::AccountChanged.into());
            }
            result = tokio::time::timeout(Duration::from_secs(/*secs*/ 15), read) => {
                result.map_err(|_| WorkspaceRoutingError::DiscoveryTimeout)?
            }
        };
        if auth_changes.borrow().owner_generation != auth_state.owner_generation {
            return Err(WorkspaceRoutingError::AccountChanged.into());
        }
        result
    }
}

fn resolve_routing(
    entry: AccountEntry,
    required_chatgpt_base_url: Option<&str>,
    effective_base_url: &str,
) -> Result<WorkspaceRouting, AccountReadError> {
    let backend = entry
        .workspace_backend_origin
        .ok_or(WorkspaceRoutingError::MissingBackendOrigin)?;
    let account_routing_override = match entry.account_routing_override.as_deref() {
        Some(value @ ("NO_CONSTRAINT" | "us" | "us_cr")) => value.to_owned(),
        _ => {
            return Err(WorkspaceRoutingError::InvalidRoutingOverride.into());
        }
    };
    let required = required_chatgpt_base_url
        .map(parse_backend_url)
        .transpose()?;
    let discovered = if backend == "NO_CONSTRAINT" {
        None
    } else {
        let url = parse_backend_url(&backend)?;
        if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
            return Err(WorkspaceRoutingError::BackendIsNotOrigin.into());
        }
        Some(url)
    };
    let selected = match (required, discovered) {
        (Some(required), Some(discovered)) => {
            if required.origin() != discovered.origin() {
                return Err(WorkspaceRoutingError::BackendConflict.into());
            }
            required
        }
        (Some(url), None) | (None, Some(url)) => url,
        (None, None) => parse_backend_url(effective_base_url)?,
    };
    if backend == "NO_CONSTRAINT" && selected.host_str() == Some("gov.chatgpt.com") {
        return Err(WorkspaceRoutingError::GovernmentWorkspaceRequired.into());
    }
    Ok(WorkspaceRouting {
        chatgpt_account_id: entry.id,
        backend_origin: selected.origin().ascii_serialization(),
        account_routing_override,
    })
}

fn parse_backend_url(value: &str) -> Result<Url, AccountReadError> {
    let url = Url::parse(value).map_err(|_| WorkspaceRoutingError::InvalidBackendUrl)?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || value.trim() != value
    {
        return Err(WorkspaceRoutingError::InvalidBackendOrigin.into());
    }
    Ok(url)
}

#[cfg(test)]
#[path = "workspace_routing_tests.rs"]
mod tests;
