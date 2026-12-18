//! Shared Plugin Service requests, installed inventory and cache write exclusion.
use crate::error_subtype::http_status_sub_error_type;
use crate::http_client_selector::HttpClientSelector;
use chrono::DateTime;
use chrono::Utc;
use codex_app_server_protocol::PluginAuthPolicy;
use codex_app_server_protocol::PluginAvailability;
use codex_app_server_protocol::PluginDisabledReason;
use codex_app_server_protocol::PluginInstallPolicy;
use codex_app_server_protocol::PluginInstallPolicySource;
use codex_app_server_protocol::ScheduledTaskSummary;
use codex_core_plugin_common::plugin_id::PluginId;
use codex_features::RuntimeAuthMode;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_http_client::RequestBuilder;
use codex_http_client::RouteAwareClientPool;
use codex_http_client::RouteAwareRequestError;
use codex_login::CodexAuth;
use codex_login::default_client::default_headers;
use codex_plugin_archive_verification::ArchiveVerificationFailure;
use codex_plugin_archive_verification::RemotePluginArchiveDownload;
use codex_plugin_archive_verification::SigningKeyCache;
use codex_runtime_agent_instance::RuntimeAuthSlot;
use futures::future::BoxFuture;
use http::HeaderMap;
use http::Method;
use http::StatusCode;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use url::Url;
pub const REMOTE_GLOBAL_MARKETPLACE_NAME: &str = "openai-curated-remote";
pub const REMOTE_CREATED_BY_ME_MARKETPLACE_NAME: &str = "created-by-me-remote";
pub const REMOTE_WORKSPACE_MARKETPLACE_NAME: &str = "workspace-directory";
pub const REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME: &str = "workspace-shared-with-me";
pub const REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME: &str =
    "workspace-shared-with-me-private";
pub const REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME: &str =
    "workspace-shared-with-me-unlisted";
pub const REMOTE_GLOBAL_MARKETPLACE_DISPLAY_NAME: &str = "OpenAI Curated Remote";
pub const REMOTE_CREATED_BY_ME_MARKETPLACE_DISPLAY_NAME: &str = "Created by me";
pub const REMOTE_WORKSPACE_MARKETPLACE_DISPLAY_NAME: &str = "Workspace Directory";
pub const REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_DISPLAY_NAME: &str = "Shared with me";
pub const REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_DISPLAY_NAME: &str =
    "Shared with me (unlisted)";

pub const OAI_PRODUCT_SKU_HEADER: &str = "OAI-Product-Sku";
pub const CODEX_PRODUCT_SKU: &str = "codex";
pub const REMOTE_PLUGIN_CATALOG_TIMEOUT: Duration = Duration::from_secs(30);
// Leave room within the 120-second mutation-gate wait even when successful pages keep arriving.
const REMOTE_INSTALLED_PLUGINS_FETCH_TIMEOUT: Duration = Duration::from_secs(60);
// Allow 20,000 installed plugins without unbounded cursor history.
pub const MAX_REMOTE_INSTALLED_PLUGIN_PAGES: usize = 100;

pub const REMOTE_PLUGIN_LIST_PAGE_LIMIT: u32 = 200;

pub const REMOTE_INSTALLED_MARKETPLACE_DISPLAY_ORDER: [(&str, &str); 6] = [
    (
        REMOTE_GLOBAL_MARKETPLACE_NAME,
        REMOTE_GLOBAL_MARKETPLACE_DISPLAY_NAME,
    ),
    (
        REMOTE_CREATED_BY_ME_MARKETPLACE_NAME,
        REMOTE_CREATED_BY_ME_MARKETPLACE_DISPLAY_NAME,
    ),
    (
        REMOTE_WORKSPACE_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_MARKETPLACE_DISPLAY_NAME,
    ),
    (
        REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_DISPLAY_NAME,
    ),
    (
        REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_DISPLAY_NAME,
    ),
    (
        REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME,
        REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_DISPLAY_NAME,
    ),
];

/// Builds and shares the installer's HTTP pools from the application HTTP factory.
#[derive(Debug)]
pub struct RemotePluginClientCache {
    factory: HttpClientFactory,
    plain: OnceLock<Arc<dyn HttpClientSelector>>,
    runtime: OnceLock<Arc<dyn HttpClientSelector>>,
}

impl RemotePluginClientCache {
    pub fn new(factory: HttpClientFactory) -> Self {
        Self {
            factory,
            plain: OnceLock::new(),
            runtime: OnceLock::new(),
        }
    }

    /// Installs a fixture selector for tests in crates that use the installer.
    #[doc(hidden)]
    pub fn for_test(factory: HttpClientFactory, clients: Arc<dyn HttpClientSelector>) -> Self {
        Self {
            factory,
            plain: OnceLock::from(Arc::clone(&clients)),
            runtime: OnceLock::from(clients),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RemotePluginServiceConfig {
    pub chatgpt_base_url: String,
    pub product_sku: String,
    http_clients: Arc<dyn HttpClientSelector>,
    runtime_auth: Option<(RuntimeAuthSlot, RuntimeAuthMode)>,
    pub signing_key_cache: Arc<SigningKeyCache>,
}

impl RemotePluginServiceConfig {
    /// Keeps metadata and subsequent storage requests on the account that starts the operation.
    pub fn for_current_account(&self) -> Self {
        Self {
            http_clients: self.http_clients.for_current_account(),
            ..self.clone()
        }
    }

    /// Creates remote plugin service state from the effective application HTTP configuration.
    /// Every catalog, mutation, upload, and bundle request retains the configured proxy policy.
    pub fn new(
        chatgpt_base_url: String,
        http_client_factory: HttpClientFactory,
        product_sku: Option<String>,
    ) -> Self {
        Self::with_cached_clients(
            chatgpt_base_url,
            product_sku,
            /*runtime_auth*/ None,
            &RemotePluginClientCache::new(http_client_factory),
        )
    }

    /// Reuse a pool across operations with the same HTTP and runtime-auth policy.
    pub fn with_cached_clients(
        chatgpt_base_url: String,
        product_sku: Option<String>,
        runtime_auth: Option<(RuntimeAuthSlot, RuntimeAuthMode)>,
        cache: &RemotePluginClientCache,
    ) -> Self {
        let clients = if runtime_auth.is_some() {
            &cache.runtime
        } else {
            &cache.plain
        };
        let http_clients = clients.get_or_init(|| {
            let factory = if runtime_auth.is_some() {
                cache.factory.clone().with_sensitive_header_protection()
            } else {
                cache.factory.clone()
            };
            Arc::new(
                RouteAwareClientPool::with_chatgpt_cloudflare_cookies_without_request_logging(
                    factory,
                    ClientRouteClass::Api,
                ),
            )
        });
        Self {
            chatgpt_base_url,
            product_sku: product_sku.unwrap_or_else(|| CODEX_PRODUCT_SKU.to_string()),
            http_clients: Arc::clone(http_clients),
            runtime_auth,
            signing_key_cache: Arc::default(),
        }
    }

    pub async fn authenticated_request(
        &self,
        method: Method,
        url: &str,
        auth: &CodexAuth,
    ) -> Result<RequestBuilder, codex_api::AuthError> {
        let auth = ensure_chatgpt_auth(Some(auth))
            .map_err(|err| codex_api::AuthError::Build(err.to_string()))?;
        let (request, headers) = self
            .prepare_authenticated_request(method, url, auth)
            .await?;
        Ok(request.headers(headers))
    }

    // Keep runtime registration out of callers' async stack frames.
    fn prepare_authenticated_request<'a>(
        &'a self,
        method: Method,
        url: &'a str,
        auth: &'a CodexAuth,
    ) -> BoxFuture<'a, Result<(RequestBuilder, HeaderMap), codex_api::AuthError>> {
        Box::pin(async move {
            // Check the actual destination before resolving credentials or registering a runtime.
            let same_origin = matches!(
                (Url::parse(&self.chatgpt_base_url), Url::parse(url)),
                (Ok(base), Ok(target))
                    if matches!(base.scheme(), "http" | "https")
                        && target.scheme() == base.scheme()
                        && target.origin() == base.origin()
            );
            if !same_origin {
                return Err(codex_api::AuthError::Build(
                    "authenticated plugin request must use the configured service origin".into(),
                ));
            }
            if self.runtime_auth.is_some() {
                codex_model_provider::validate_runtime_destination(Some(&self.chatgpt_base_url))
                    .map_err(|error| codex_api::AuthError::Build(error.to_string()))?;
            }
            let runtime = self
                .runtime_auth
                .as_ref()
                .map(|(slot, mode)| {
                    slot.get()
                        .map(|manager| (Arc::clone(manager), *mode))
                        .ok_or_else(|| {
                            codex_api::AuthError::Build(
                                "runtime authentication has not been initialized".to_string(),
                            )
                        })
                })
                .transpose()?;
            let resolved = codex_model_provider::auth_provider_for_request(
                auth,
                runtime.as_ref(),
                &HeaderMap::new(),
            )
            .await?;
            let request = match &resolved.runtime {
                Some(runtime) => self
                    .http_clients
                    .request_for_account(
                        method,
                        url,
                        runtime.http_client_factory().network_policy(),
                    )
                    .ok_or_else(|| {
                        codex_api::AuthError::Build(
                            "plugin credentials and transport must share the application network policy"
                                .to_string(),
                        )
                    })?,
                None => self.http_clients.request(method, url),
            };
            if self.runtime_auth.is_some() && !request.protects_sensitive_headers() {
                return Err(codex_api::AuthError::Build(
                    "plugin runtime authentication requires sensitive header protection".into(),
                ));
            }
            let headers = resolved.auth.apply_auth_headers(HeaderMap::new()).await?;
            Ok((request.headers(default_headers()), headers))
        })
    }

    pub fn http_request(&self, method: Method, url: &str) -> RequestBuilder {
        self.http_clients
            .request(method, url)
            .headers(default_headers())
    }
}

impl PartialEq for RemotePluginServiceConfig {
    fn eq(&self, other: &Self) -> bool {
        self.chatgpt_base_url == other.chatgpt_base_url
            && self.product_sku == other.product_sku
            && match (&self.runtime_auth, &other.runtime_auth) {
                (Some((left, left_mode)), Some((right, right_mode))) => {
                    Arc::ptr_eq(left, right) && left_mode == right_mode
                }
                (None, None) => true,
                _ => false,
            }
            && self.http_clients.outbound_proxy_policy()
                == other.http_clients.outbound_proxy_policy()
    }
}

impl Eq for RemotePluginServiceConfig {}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RemoteAppTemplateUnavailableReason {
    NotConfiguredForWorkspace,
    NoActiveWorkspace,
}

pub fn is_valid_remote_plugin_id(plugin_id: &str) -> bool {
    !plugin_id.is_empty()
        && plugin_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '~')
}

#[derive(Debug, thiserror::Error)]
pub enum RemotePluginCatalogError {
    #[error("chatgpt authentication required for remote plugin catalog")]
    AuthRequired,

    #[error(
        "chatgpt authentication required for remote plugin catalog; api key auth is not supported"
    )]
    UnsupportedAuthMode,

    #[error("failed to read auth token for remote plugin catalog: {0}")]
    AuthToken(#[source] std::io::Error),

    #[error("failed to send remote plugin catalog request to {url}: {source}")]
    Request {
        url: String,
        #[source]
        source: RouteAwareRequestError,
    },

    #[error("remote plugin catalog request to {url} failed with status {status}: {body}")]
    UnexpectedStatus {
        url: String,
        status: StatusCode,
        body: String,
    },

    #[error("failed to parse remote plugin catalog response from {url}: {source}")]
    Decode {
        url: String,
        #[source]
        source: serde_json::Error,
    },

    #[error("invalid remote plugin catalog base URL: {0}")]
    InvalidBaseUrl(#[source] url::ParseError),

    #[error("invalid remote plugin catalog base URL path")]
    InvalidBaseUrlPath,

    #[error("remote marketplace `{marketplace_name}` is not supported")]
    UnknownMarketplace { marketplace_name: String },

    #[error(
        "remote plugin mutation returned unexpected plugin id: expected `{expected}`, got `{actual}`"
    )]
    UnexpectedPluginId { expected: String, actual: String },

    #[error(
        "remote plugin skill response returned unexpected skill name: expected `{expected}`, got `{actual}`"
    )]
    UnexpectedSkillName { expected: String, actual: String },

    #[error(
        "remote plugin mutation returned unexpected enabled state for `{plugin_id}`: expected {expected_enabled}, got {actual_enabled}"
    )]
    UnexpectedEnabledState {
        plugin_id: String,
        expected_enabled: bool,
        actual_enabled: bool,
    },

    #[error("invalid plugin path `{path}`: {reason}")]
    InvalidPluginPath { path: PathBuf, reason: String },

    #[error("remote plugin `{remote_plugin_id}` is not available for plugin/share/checkout")]
    PluginShareCheckoutNotAvailable { remote_plugin_id: String },

    #[error("failed to archive plugin at `{path}`: {source}")]
    Archive {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to join plugin archive task: {0}")]
    ArchiveJoin(#[source] tokio::task::JoinError),

    #[error(
        "plugin archive would be {bytes} bytes, exceeding the maximum upload size of {max_bytes} bytes"
    )]
    ArchiveTooLarge { bytes: usize, max_bytes: usize },

    #[error("workspace plugin upload response did not include an etag")]
    MissingUploadEtag,

    #[error("{0}")]
    UnexpectedResponse(String),

    #[error("installed plugin inventory fetch exceeded its overall time limit")]
    InstalledPluginsFetchTimeout,

    #[error("{0}")]
    CacheRemove(String),
}

impl RemotePluginCatalogError {
    /// Stable low-cardinality detail for plugin-install failure telemetry.
    pub fn sub_error_type(&self) -> Option<String> {
        match self {
            Self::UnexpectedStatus { status, .. } => {
                Some(http_status_sub_error_type(*status).to_string())
            }
            Self::AuthRequired
            | Self::UnsupportedAuthMode
            | Self::AuthToken(_)
            | Self::Request { .. }
            | Self::Decode { .. }
            | Self::InvalidBaseUrl(_)
            | Self::InvalidBaseUrlPath
            | Self::UnknownMarketplace { .. }
            | Self::UnexpectedPluginId { .. }
            | Self::UnexpectedSkillName { .. }
            | Self::UnexpectedEnabledState { .. }
            | Self::InvalidPluginPath { .. }
            | Self::PluginShareCheckoutNotAvailable { .. }
            | Self::Archive { .. }
            | Self::ArchiveJoin(_)
            | Self::ArchiveTooLarge { .. }
            | Self::MissingUploadEtag
            | Self::UnexpectedResponse(_)
            | Self::InstalledPluginsFetchTimeout
            | Self::CacheRemove(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
pub enum RemotePluginScope {
    #[serde(rename = "GLOBAL")]
    Global,
    #[serde(rename = "USER")]
    User,
    #[serde(rename = "WORKSPACE")]
    Workspace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteInstalledPluginScope {
    All,
    Single(RemotePluginScope),
}

impl RemotePluginScope {
    pub fn telemetry_label(self) -> &'static str {
        match self {
            Self::Global => "marketplace",
            Self::Workspace => "workspace",
            Self::User => "user",
        }
    }

    pub fn api_value(self) -> &'static str {
        match self {
            Self::Global => "GLOBAL",
            Self::User => "USER",
            Self::Workspace => "WORKSPACE",
        }
    }

    pub fn marketplace_name(self) -> &'static str {
        match self {
            Self::Global => REMOTE_GLOBAL_MARKETPLACE_NAME,
            Self::User => REMOTE_CREATED_BY_ME_MARKETPLACE_NAME,
            Self::Workspace => REMOTE_WORKSPACE_MARKETPLACE_NAME,
        }
    }

    pub fn marketplace_display_name(self) -> &'static str {
        match self {
            Self::Global => REMOTE_GLOBAL_MARKETPLACE_DISPLAY_NAME,
            Self::User => REMOTE_CREATED_BY_ME_MARKETPLACE_DISPLAY_NAME,
            Self::Workspace => REMOTE_WORKSPACE_MARKETPLACE_DISPLAY_NAME,
        }
    }

    pub fn from_marketplace_name(name: &str) -> Option<Self> {
        match name {
            REMOTE_GLOBAL_MARKETPLACE_NAME => Some(Self::Global),
            REMOTE_CREATED_BY_ME_MARKETPLACE_NAME => Some(Self::User),
            REMOTE_WORKSPACE_MARKETPLACE_NAME
            | REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME
            | REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME
            | REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME => Some(Self::Workspace),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RemotePluginPagination {
    pub next_page_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RemotePluginSkillInterfaceResponse {
    pub display_name: Option<String>,
    pub short_description: Option<String>,
    pub brand_color: Option<String>,
    pub default_prompt: Option<String>,
    pub icon_small_url: Option<String>,
    pub icon_large_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RemotePluginSkillResponse {
    pub name: String,
    pub description: String,
    pub interface: Option<RemotePluginSkillInterfaceResponse>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RemotePluginReleaseInterfaceResponse {
    pub short_description: Option<String>,
    pub long_description: Option<String>,
    pub developer_name: Option<String>,
    pub category: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    pub website_url: Option<String>,
    pub privacy_policy_url: Option<String>,
    pub terms_of_service_url: Option<String>,
    pub brand_color: Option<String>,
    pub default_prompt: Option<String>,
    pub default_prompts: Option<Vec<String>>,
    pub composer_icon_url: Option<String>,
    pub logo_url: Option<String>,
    pub logo_url_dark: Option<String>,
    #[serde(default)]
    pub screenshot_urls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RemotePluginReleaseResponse {
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_local_executor: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_executor: Option<bool>,
    pub display_name: String,
    pub description: String,
    #[serde(flatten)]
    pub archive_download: RemotePluginArchiveDownload,
    #[serde(default)]
    pub app_ids: Vec<String>,
    #[serde(default)]
    pub app_manifest: Option<JsonValue>,
    #[serde(default, alias = "unavailable_app_templates")]
    pub app_templates: Vec<RemoteAppTemplateResponse>,
    #[serde(default)]
    pub keywords: Vec<String>,
    pub interface: RemotePluginReleaseInterfaceResponse,
    #[serde(default)]
    pub skills: Vec<RemotePluginSkillResponse>,
    #[serde(default)]
    pub onboarding_skill_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<RemotePluginMcpServerResponse>,
    pub scheduled_tasks: Option<Vec<ScheduledTaskSummary>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RemotePluginMcpServerResponse {
    pub key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RemoteAppTemplateResponse {
    pub template_id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub canonical_connector_id: Option<String>,
    #[serde(default)]
    pub logo_url: Option<String>,
    #[serde(default)]
    pub logo_url_dark: Option<String>,
    #[serde(default)]
    pub materialized_app_ids: Vec<String>,
    #[serde(default)]
    pub reason: Option<RemoteAppTemplateUnavailableReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum RemotePluginInstallPolicySource {
    #[serde(rename = "WORKSPACE_SETTING")]
    WorkspaceSetting,
    #[serde(rename = "IMPLICIT_CANONICAL_APP")]
    ImplicitCanonicalApp,
    #[serde(other)]
    Unknown,
}

impl RemotePluginInstallPolicySource {
    pub fn into_protocol(self) -> Option<PluginInstallPolicySource> {
        match self {
            Self::WorkspaceSetting => Some(PluginInstallPolicySource::WorkspaceSetting),
            Self::ImplicitCanonicalApp => Some(PluginInstallPolicySource::ImplicitCanonicalApp),
            Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RemotePluginDirectoryItem {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub canonical_app_id: Option<String>,
    pub scope: RemotePluginScope,
    #[serde(default)]
    pub discoverability: Option<RemotePluginShareDiscoverability>,
    #[serde(default)]
    pub creator_account_user_id: Option<String>,
    #[serde(default)]
    pub creator_name: Option<String>,
    #[serde(default)]
    pub share_url: Option<String>,
    #[serde(default)]
    pub share_principals: Option<Vec<RemotePluginDirectorySharePrincipal>>,
    #[serde(default)]
    pub can_publish_to_workspace: Option<bool>,
    pub installation_policy: PluginInstallPolicy,
    pub installation_policy_source: Option<RemotePluginInstallPolicySource>,
    #[serde(default)]
    pub must_show_installation_interstitial: Option<bool>,
    pub authentication_policy: PluginAuthPolicy,
    #[serde(rename = "status", default)]
    pub availability: PluginAvailability,
    #[serde(default)]
    pub disabled_reason: Option<PluginDisabledReason>,
    #[serde(default)]
    pub eligible_plan_types: Option<Vec<String>>,
    pub release: RemotePluginReleaseResponse,
}

impl RemotePluginDirectoryItem {
    pub fn local_plugin_id(&self) -> Result<PluginId, RemotePluginCatalogError> {
        let marketplace_name = remote_plugin_canonical_marketplace_name(self)?;
        PluginId::new(self.name.clone(), marketplace_name.to_owned()).map_err(|err| {
            RemotePluginCatalogError::UnexpectedResponse(format!(
                "invalid remote plugin config id for `{}` in `{marketplace_name}`: {err}",
                self.name
            ))
        })
    }
}

pub fn remote_plugin_canonical_marketplace_name(
    plugin: &RemotePluginDirectoryItem,
) -> Result<&'static str, RemotePluginCatalogError> {
    match plugin.scope {
        RemotePluginScope::Global => Ok(REMOTE_GLOBAL_MARKETPLACE_NAME),
        RemotePluginScope::User => Ok(REMOTE_CREATED_BY_ME_MARKETPLACE_NAME),
        RemotePluginScope::Workspace => match workspace_plugin_discoverability(plugin)? {
            RemotePluginShareDiscoverability::Listed => Ok(REMOTE_WORKSPACE_MARKETPLACE_NAME),
            RemotePluginShareDiscoverability::Private
            | RemotePluginShareDiscoverability::Unlisted => {
                Ok(REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME)
            }
        },
    }
}

pub fn workspace_plugin_discoverability(
    plugin: &RemotePluginDirectoryItem,
) -> Result<RemotePluginShareDiscoverability, RemotePluginCatalogError> {
    plugin.discoverability.ok_or_else(|| {
        RemotePluginCatalogError::UnexpectedResponse(format!(
            "workspace plugin `{}` did not include discoverability",
            plugin.id
        ))
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RemotePluginDirectorySharePrincipal {
    pub principal_type: RemotePluginSharePrincipalType,
    pub principal_id: String,
    pub role: RemotePluginSharePrincipalRole,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RemotePluginInstalledItem {
    #[serde(flatten)]
    pub plugin: RemotePluginDirectoryItem,
    #[serde(default)]
    pub installed_at: Option<DateTime<Utc>>,
    pub enabled: bool,
    #[serde(default)]
    pub disabled_skill_names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct RemotePluginInstalledResponse {
    pub plugins: Vec<RemotePluginInstalledItem>,
    pub pagination: RemotePluginPagination,
}

/// Selects whether installed-plugin metadata needs display enrichment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InstalledPluginDisplayAssets {
    /// Resolve image URLs and creator names.
    #[default]
    Include,
    /// Skip display lookups; retain stored display fields and execution metadata.
    Skip,
}

pub async fn fetch_installed_plugins(
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    scope: RemoteInstalledPluginScope,
    include_download_urls: bool,
    display_assets: InstalledPluginDisplayAssets,
) -> Result<Vec<RemotePluginInstalledItem>, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(Some(auth))?;
    // Only a complete inventory is authoritative: every failure discards all fetched pages
    // before callers can publish the snapshot or remove plugins absent from it.
    tokio::time::timeout(REMOTE_INSTALLED_PLUGINS_FETCH_TIMEOUT, async {
        let mut plugins = Vec::new();
        let mut page_token = None;
        let mut seen_tokens = HashSet::new();
        for _ in 0..MAX_REMOTE_INSTALLED_PLUGIN_PAGES {
            let response = get_remote_plugin_installed_page(
                config,
                auth,
                scope,
                page_token.as_deref(),
                include_download_urls,
                display_assets,
            )
            .await?;
            plugins.extend(response.plugins);
            let Some(next_page_token) = response.pagination.next_page_token else {
                return Ok(plugins);
            };
            if !seen_tokens.insert(next_page_token.clone()) {
                return Err(RemotePluginCatalogError::UnexpectedResponse(
                    "installed plugin inventory pagination repeated a cursor".to_string(),
                ));
            }
            page_token = Some(next_page_token);
        }
        Err(RemotePluginCatalogError::UnexpectedResponse(
            "installed plugin inventory pagination exceeded its page limit".to_string(),
        ))
    })
    .await
    .map_err(|_| RemotePluginCatalogError::InstalledPluginsFetchTimeout)?
}

async fn get_remote_plugin_installed_page(
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    scope: RemoteInstalledPluginScope,
    page_token: Option<&str>,
    include_download_urls: bool,
    display_assets: InstalledPluginDisplayAssets,
) -> Result<RemotePluginInstalledResponse, RemotePluginCatalogError> {
    let base_url = config.chatgpt_base_url.trim_end_matches('/');
    let mut url = Url::parse(&format!("{base_url}/ps/plugins/installed"))
        .map_err(RemotePluginCatalogError::InvalidBaseUrl)?;
    if let RemoteInstalledPluginScope::Single(scope) = scope {
        url.query_pairs_mut()
            .append_pair("scope", scope.api_value());
    }
    url.query_pairs_mut()
        .append_pair("limit", &REMOTE_PLUGIN_LIST_PAGE_LIMIT.to_string());
    if include_download_urls {
        url.query_pairs_mut()
            .append_pair("includeDownloadUrls", "true");
    }
    if display_assets == InstalledPluginDisplayAssets::Skip {
        url.query_pairs_mut()
            .append_pair("includeDisplayAssets", "false");
    }
    if let Some(page_token) = page_token {
        url.query_pairs_mut().append_pair("pageToken", page_token);
    }
    let url = url.to_string();
    let request = authenticated_request(config, Method::GET, &url, auth).await?;
    send_and_decode(request, &url).await
}

pub fn ensure_chatgpt_auth(
    auth: Option<&CodexAuth>,
) -> Result<&CodexAuth, RemotePluginCatalogError> {
    let Some(auth) = auth else {
        return Err(RemotePluginCatalogError::AuthRequired);
    };
    if !auth.uses_codex_backend() {
        return Err(RemotePluginCatalogError::UnsupportedAuthMode);
    }
    Ok(auth)
}

pub async fn authenticated_request(
    config: &RemotePluginServiceConfig,
    method: Method,
    url: &str,
    auth: &CodexAuth,
) -> Result<RequestBuilder, RemotePluginCatalogError> {
    let request = config
        .authenticated_request(method, url, auth)
        .await
        .map_err(std::io::Error::other)
        .map_err(RemotePluginCatalogError::AuthToken)?;
    Ok(with_catalog_request_options(config, request))
}

/// Pair the selected transport with the exact credentials used to scope the signing-key cache.
pub(crate) async fn prepare_signing_key_request(
    config: &RemotePluginServiceConfig,
    url: String,
    auth: Option<&CodexAuth>,
) -> Result<(RequestBuilder, HeaderMap), ArchiveVerificationFailure> {
    let auth = ensure_chatgpt_auth(auth)
        .map_err(|_| ArchiveVerificationFailure::AuthenticationRequired)?;
    let (request, headers) = config
        .prepare_authenticated_request(Method::GET, &url, auth)
        .await
        .map_err(|_| ArchiveVerificationFailure::AuthenticationRequired)?;
    Ok((with_catalog_request_options(config, request), headers))
}

fn with_catalog_request_options(
    config: &RemotePluginServiceConfig,
    request: RequestBuilder,
) -> RequestBuilder {
    request
        .timeout(REMOTE_PLUGIN_CATALOG_TIMEOUT)
        .header(OAI_PRODUCT_SKU_HEADER, &config.product_sku)
}

pub async fn send_and_decode<T: for<'de> Deserialize<'de>>(
    request: RequestBuilder,
    url: &str,
) -> Result<T, RemotePluginCatalogError> {
    let response = request
        .send()
        .await
        .map_err(|source| RemotePluginCatalogError::Request {
            url: url.to_string(),
            source,
        })?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|source| RemotePluginCatalogError::Request {
            url: url.to_string(),
            source,
        })?;
    if !status.is_success() {
        return Err(RemotePluginCatalogError::UnexpectedStatus {
            url: url.to_string(),
            status,
            body,
        });
    }

    serde_json::from_str(&body).map_err(|source| RemotePluginCatalogError::Decode {
        url: url.to_string(),
        source,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RemotePluginShareDiscoverability {
    Listed,
    Unlisted,
    Private,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemotePluginSharePrincipalType {
    User,
    Group,
    Workspace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemotePluginSharePrincipalRole {
    Reader,
    Editor,
    Owner,
}

#[cfg(test)]
#[path = "remote_tests.rs"]
mod tests;
