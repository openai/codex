//! Fetch managed configuration from a custom config server.
//! Cache entries are scoped to the endpoint and the current OAuth sign-in.
//! Failed discovery is retried on later reads; successful loaders retain their refresh worker.

use crate::backend::BundleRequestError;
use crate::backend::RetryableFailureKind;
use crate::backend::fetch_bundle;
use crate::bundle_loader::managed_config_bundle_loader_for_service;
use crate::config_source::BundleSource;
use crate::discovery::resolve_config_server;
use crate::service::CLOUD_CONFIG_BUNDLE_TIMEOUT;
use crate::service::CloudConfigBundleService;
use codex_backend_client::Client as BackendClient;
use codex_config::CloudConfigBundle;
use codex_config::CloudConfigBundleLoadError;
use codex_config::CloudConfigBundleLoadErrorCode;
use codex_config::CloudConfigBundleLoader;
use codex_config::CloudConfigBundlePolicy;
use codex_config::CloudConfigBundleSnapshot;
use codex_config::ConfigServer;
use codex_config::ConfigServerResolution;
use codex_http_client::HttpClientFactory;
use codex_keyring_store::DefaultKeyringStore;
use codex_login::AuthRouteConfig;
use codex_login::OAuthSessionConfig;
use codex_login::OAuthSessionError;
use codex_login::OAuthSessionManager;
use codex_login::OAuthSessionRequest;
use sha2::Digest;
use sha2::Sha256;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::OnceCell;

pub async fn config_server_bundle_loader(
    config: ConfigServer,
    codex_home: PathBuf,
    routes: &AuthRouteConfig,
    previous: Option<&ConfigServerResolution>,
) -> CloudConfigBundleLoader {
    match create_config_server_service(&config, &codex_home, routes, previous).await {
        Ok((service, resolution)) => {
            let (loader, _) = managed_config_bundle_loader_for_service(service);
            loader.with_config_server_resolution(resolution)
        }
        Err(error) => {
            config_server_loader_after_failure(config.clone(), codex_home, routes.clone(), error)
                .with_config_server(config)
        }
    }
}

pub async fn ensure_config_server_login(
    auth: codex_login::AuthConfig,
    requirements: &codex_config::ConfigRequirementsToml,
    select_method: impl AsyncFnOnce(bool) -> crate::ConfigServerLoginMethod,
) -> std::io::Result<Option<ConfigServerResolution>> {
    let Some(config) = &requirements.config_server else {
        return Ok(None);
    };
    let (service, resolution) = create_config_server_service(
        config,
        &auth.codex_home,
        &auth.auth_route_config,
        /*previous*/ None,
    )
    .await
    .map_err(std::io::Error::other)?;
    service.ensure_login(select_method).await?;
    Ok(Some(resolution))
}

/// Replace credentials only after the caller applies policy for the new grant.
pub async fn login_to_config_server<T>(
    auth: codex_login::AuthConfig,
    config: &ConfigServer,
    method: crate::ConfigServerLoginMethod,
    before_fetch: impl AsyncFnOnce(&ConfigServerResolution) -> std::io::Result<()>,
    apply_policy: impl AsyncFnOnce(CloudConfigBundleLoader) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let (service, resolution) = create_config_server_service(
        config,
        &auth.codex_home,
        &auth.auth_route_config,
        /*previous*/ None,
    )
    .await
    .map_err(std::io::Error::other)?;
    let before_fetch_resolution = resolution.clone();
    service
        .login(
            method,
            async || before_fetch(&before_fetch_resolution).await,
            async |loader: CloudConfigBundleLoader| {
                apply_policy(loader.with_config_server_resolution(resolution)).await
            },
        )
        .await
}

impl CloudConfigBundleService<ConfigServerSource> {
    async fn ensure_login(
        mut self,
        select_method: impl AsyncFnOnce(bool) -> crate::ConfigServerLoginMethod,
    ) -> std::io::Result<()> {
        let Some(manager) = self.source.auth.take() else {
            return Ok(());
        };
        let method = || select_method(manager.config().device_authorization_url.is_some());
        if let Some(attempt) = manager.start_login_if_missing().await? {
            return crate::bundle_loader::sign_in(&manager, attempt, method().await).await;
        }
        let Some(attempt) = manager.start_reauth_if_required().await? else {
            return Ok(());
        };
        self.login_with_attempt(attempt, method().await, async || Ok(()), async |_| Ok(()))
            .await
    }

    async fn login<T>(
        mut self,
        method: crate::ConfigServerLoginMethod,
        before_fetch: impl AsyncFnOnce() -> std::io::Result<()>,
        apply_policy: impl AsyncFnOnce(CloudConfigBundleLoader) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let Some(manager) = self.source.auth.take() else {
            before_fetch().await?;
            return apply_policy(managed_config_bundle_loader_for_service(self).0).await;
        };
        self.login_with_attempt(
            manager.try_start_login()?,
            method,
            before_fetch,
            apply_policy,
        )
        .await
    }

    async fn login_with_attempt<T>(
        mut self,
        mut attempt: codex_login::OAuthLoginAttempt<'_>,
        method: crate::ConfigServerLoginMethod,
        before_fetch: impl AsyncFnOnce() -> std::io::Result<()>,
        apply_policy: impl AsyncFnOnce(CloudConfigBundleLoader) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let (config, publish_cache) = attempt
            .replace_login(async |candidate, attempt| {
                crate::bundle_loader::sign_in(candidate, attempt, method).await?;
                before_fetch().await?;
                self.source.auth = Some(candidate.clone());
                let (loader, publish_cache) = Box::pin(self.load_for_login()).await?;
                Ok((apply_policy(loader).await?, publish_cache))
            })
            .await?;
        publish_cache.await;
        Ok(config)
    }
}

/// Git must apply the same policy as Codex without opening the OS keyring.
/// Use the checked resolution directly so a second discovery cannot select OAuth.
pub async fn anonymous_config_server_bundle_loader(
    config: &ConfigServer,
    codex_home: PathBuf,
    routes: &AuthRouteConfig,
) -> std::io::Result<CloudConfigBundleLoader> {
    let resolved = resolve_config_server(config, routes, /*previous*/ None)
        .await?
        .resolved;
    if resolved.oauth.is_some() {
        return Err(std::io::Error::other(
            "Git cannot verify Codex workspace policy using a protected login",
        ));
    }
    let service =
        config_server_service(resolved, &codex_home, routes).map_err(std::io::Error::other)?;
    let (loader, _) = managed_config_bundle_loader_for_service(service);
    Ok(loader.with_config_server(config.clone()))
}

async fn create_config_server_service(
    config: &ConfigServer,
    codex_home: &Path,
    routes: &AuthRouteConfig,
    previous: Option<&ConfigServerResolution>,
) -> Result<
    (
        CloudConfigBundleService<ConfigServerSource>,
        ConfigServerResolution,
    ),
    CloudConfigBundleLoadError,
> {
    let resolution = resolve_config_server(config, routes, previous)
        .await
        .map_err(|error| {
            CloudConfigBundleLoadError::new(
                match error.kind() {
                    std::io::ErrorKind::TimedOut => CloudConfigBundleLoadErrorCode::Timeout,
                    _ => CloudConfigBundleLoadErrorCode::Internal,
                },
                /*status_code*/ None,
                error.to_string(),
            )
        })?;

    let service = config_server_service(resolution.resolved.clone(), codex_home, routes)?;
    Ok((service, resolution))
}

fn config_server_service(
    resolved: ConfigServer,
    codex_home: &Path,
    routes: &AuthRouteConfig,
) -> Result<CloudConfigBundleService<ConfigServerSource>, CloudConfigBundleLoadError> {
    let factory = config_server_http_client_factory(&resolved, routes);
    let codex_home = codex_home.to_path_buf();
    let source = ConfigServerSource::from_config_server(resolved, codex_home.clone(), factory)?;

    Ok(CloudConfigBundleService::from_source(
        source,
        codex_home,
        CLOUD_CONFIG_BUNDLE_TIMEOUT,
    ))
}

fn config_server_loader_after_failure(
    config: ConfigServer,
    codex_home: PathBuf,
    routes: AuthRouteConfig,
    error: CloudConfigBundleLoadError,
) -> CloudConfigBundleLoader {
    let initialized = Arc::new(OnceCell::new());
    let initial_error = Arc::new(Mutex::new(Some(error)));
    let policy = CloudConfigBundlePolicy::default();
    let snapshot_policy = policy.clone();

    let get_snapshot = move || {
        let initialized = Arc::clone(&initialized);
        let initial_error = Arc::clone(&initial_error);
        let config = config.clone();
        let codex_home = codex_home.clone();
        let routes = routes.clone();
        let policy = snapshot_policy.clone();

        async move {
            // Surface the startup error on the first read. Later reads retry
            // discovery until one can install a loader and its refresh worker.
            let saved_error = initial_error.lock().await.take();
            let loader = match saved_error {
                Some(error) => Err(error),
                None => {
                    initialized
                        .get_or_try_init(|| async move {
                            let (mut service, resolution) = create_config_server_service(
                                &config,
                                &codex_home,
                                &routes,
                                /*previous*/ None,
                            )
                            .await?;
                            service.policy = policy;
                            let (loader, _) = managed_config_bundle_loader_for_service(service);
                            Ok(loader.with_config_server_resolution(resolution))
                        })
                        .await
                }
            };

            match loader {
                Ok(loader) => loader.get_snapshot().await,
                Err(error) => CloudConfigBundleSnapshot {
                    bundle: Err(error),
                    binding: None,
                    config_server: None,
                },
            }
        }
    };

    let get_snapshot_for_bundle = get_snapshot.clone();
    CloudConfigBundleLoader::from_getter(move || {
        let snapshot = get_snapshot_for_bundle();
        async move { snapshot.await.bundle }
    })
    .with_ema_policy_snapshots(policy, get_snapshot)
}

pub async fn config_server_auth_manager(
    service_config: &ConfigServer,
    codex_home: PathBuf,
    routes: &AuthRouteConfig,
    previous: Option<&ConfigServerResolution>,
) -> std::io::Result<(ConfigServerResolution, Option<OAuthSessionManager>)> {
    let resolution = resolve_config_server(service_config, routes, previous).await?;
    let factory = config_server_http_client_factory(&resolution.resolved, routes);
    let manager =
        oauth_session_manager(resolution.resolved.explicit_oauth(), codex_home, &factory)?;
    Ok((resolution, manager))
}

fn config_server_http_client_factory(
    config: &ConfigServer,
    routes: &AuthRouteConfig,
) -> HttpClientFactory {
    let endpoint = config.validated_base_url().ok().map(|base_url| {
        BackendClient::for_config_endpoint(base_url, routes.http_client_factory().clone())
            .config_bundle_url()
    });
    let endpoints = endpoint
        .as_deref()
        .into_iter()
        .chain(
            config
                .explicit_oauth()
                .map(|oauth| oauth.token_url.as_str()),
        )
        .chain(
            config
                .explicit_oauth()
                .and_then(|oauth| oauth.device_authorization_url.as_deref()),
        )
        .filter_map(|endpoint| endpoint.parse().ok());
    routes.http_client_factory_for_bootstrap(endpoints)
}

struct ConfigServerSource {
    cache_namespace: String,
    client: BackendClient,
    auth: Option<OAuthSessionManager>,
}

fn oauth_session_manager(
    oauth: Option<&OAuthSessionConfig>,
    codex_home: PathBuf,
    factory: &HttpClientFactory,
) -> std::io::Result<Option<OAuthSessionManager>> {
    oauth
        .map(|oauth| {
            OAuthSessionManager::new(
                oauth.clone(),
                codex_home,
                factory,
                Arc::new(DefaultKeyringStore),
            )
            .map(OAuthSessionManager::without_interactive_login)
        })
        .transpose()
}

impl ConfigServerSource {
    fn from_config_server(
        config: ConfigServer,
        codex_home: PathBuf,
        factory: HttpClientFactory,
    ) -> Result<Self, CloudConfigBundleLoadError> {
        let base_url = config.validated_base_url().map_err(|message| {
            CloudConfigBundleLoadError::new(
                CloudConfigBundleLoadErrorCode::Internal,
                /*status_code*/ None,
                message,
            )
        })?;
        Self::new(
            base_url,
            config.explicit_oauth().cloned(),
            codex_home,
            factory,
        )
    }

    fn new(
        base_url: String,
        oauth: Option<OAuthSessionConfig>,
        codex_home: PathBuf,
        factory: HttpClientFactory,
    ) -> Result<Self, CloudConfigBundleLoadError> {
        let auth =
            oauth_session_manager(oauth.as_ref(), codex_home, &factory).map_err(auth_io_error)?;
        let client = BackendClient::for_config_endpoint(base_url, factory);
        // Reuse the OAuth session's issuer/client/audience/scope identity; the endpoint
        // additionally separates policy authorities that share one OAuth grant.
        let namespace = serde_json::to_vec(&(
            client.config_bundle_url(),
            auth.as_ref().map(OAuthSessionManager::credential_id),
        ))
        .map_err(|_| auth_failure())?;
        Ok(Self {
            client,
            cache_namespace: format!("{:x}", Sha256::digest(namespace)),
            auth,
        })
    }
}

impl BundleSource for ConfigServerSource {
    type Auth = Option<String>;
    type FetchContext = Option<OAuthSessionRequest>;
    fn begin_fetch(&self) -> Self::FetchContext {
        self.auth.as_ref().map(OAuthSessionManager::begin_request)
    }

    async fn auth(&self) -> Result<Option<Self::Auth>, CloudConfigBundleLoadError> {
        // Cache reads need the grant identity, not a refreshed access token.
        Ok(Some(match &self.auth {
            Some(auth) => Some(auth.authorization_id().await.map_err(auth_io_error)?),
            None => None,
        }))
    }

    fn cache_namespace(&self) -> Option<String> {
        Some(self.cache_namespace.clone())
    }

    fn identity(&self, auth: &Self::Auth) -> (Option<String>, Option<String>) {
        (
            Some(auth.clone().unwrap_or_else(|| "anonymous".into())),
            self.cache_namespace(),
        )
    }

    async fn get_bundle(
        &self,
        identity: &mut Self::Auth,
        context: &mut Self::FetchContext,
    ) -> Result<CloudConfigBundle, BundleRequestError> {
        let Some(request) = context else {
            return fetch_bundle(&self.client).await;
        };
        let credentials = request
            .credentials()
            .await
            .map_err(|error| auth_request_error(error, request.is_recovering()))?;
        if credentials.authorization_id.is_none() {
            return Err(BundleRequestError::Fatal {
                error: auth_failure(),
                metric_reason: Some("auth"),
            });
        }
        *identity = credentials.authorization_id;
        let client = self
            .client
            .clone()
            .with_bearer_token(credentials.access_token)
            .map_err(|_| BundleRequestError::Fatal {
                error: auth_failure(),
                metric_reason: Some("auth"),
            })?;
        fetch_bundle(&client).await
    }

    async fn recover_auth(
        &self,
        _identity: &mut Self::Auth,
        context: &mut Self::FetchContext,
        status_code: Option<u16>,
        recovery_attempt: usize,
    ) -> Result<bool, BundleRequestError> {
        let Some(auth) = context else {
            return Ok(false);
        };
        if status_code != Some(401) || recovery_attempt != 0 {
            return Ok(false);
        }
        Ok(auth.reject_credentials())
    }
}

fn auth_request_error(error: std::io::Error, recovering: bool) -> BundleRequestError {
    if error
        .get_ref()
        .is_some_and(<dyn std::error::Error + Send + Sync>::is::<OAuthSessionError>)
        || matches!(
            error.kind(),
            std::io::ErrorKind::PermissionDenied
                | std::io::ErrorKind::InvalidInput
                | std::io::ErrorKind::InvalidData
        )
    {
        BundleRequestError::Fatal {
            error: auth_io_error(error),
            metric_reason: Some("auth"),
        }
    } else {
        BundleRequestError::Retryable(if recovering {
            RetryableFailureKind::AuthRecovery {
                status_code: Some(401),
            }
        } else {
            RetryableFailureKind::Request { status_code: None }
        })
    }
}

fn auth_io_error(error: std::io::Error) -> CloudConfigBundleLoadError {
    if error
        .get_ref()
        .and_then(|source| source.downcast_ref::<OAuthSessionError>())
        == Some(&OAuthSessionError::LoginRequired)
    {
        CloudConfigBundleLoadError::login_required(
            "Sign in to the configuration server to load your organization's settings",
        )
    } else {
        auth_failure()
    }
}

fn auth_failure() -> CloudConfigBundleLoadError {
    CloudConfigBundleLoadError::new(
        CloudConfigBundleLoadErrorCode::Auth,
        /*status_code*/ None,
        "Could not authenticate with the configuration server",
    )
}

#[cfg(test)]
#[path = "config_server_tests.rs"]
mod tests;
