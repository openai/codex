mod skill_catalog;

#[path = "manager_errors.rs"]
mod errors;
pub use errors::PluginInstallError;
pub use errors::PluginUninstallError;
use errors::marketplace_error_sub_error_type;
use errors::marketplace_error_type;
use errors::plugin_install_error_type;

#[path = "remote_mutations.rs"]
mod remote_mutations;
pub use remote_mutations::RemotePluginInstallOutcome;
pub use remote_mutations::RemotePluginInstallRequest;
pub use remote_mutations::RemotePluginOperationError;
pub use remote_mutations::RemotePluginOperationErrorKind;
pub use remote_mutations::RemotePluginUninstallOutcome;
#[path = "marketplace_context.rs"]
mod marketplace_context;
pub use marketplace_context::PluginMarketplaceContext;
pub use marketplace_context::PluginMarketplaceScope;

use super::LoadedPlugin;
use super::PluginLoadOutcome;
use crate::CompositePluginProvider;
use crate::LocalMarketplaceProvider;
use crate::MarketplaceQuery;
use crate::MarketplaceSources;
use crate::PluginGitMode;
use crate::PluginProvider;
use crate::RemoteMarketplaceProvider;
use crate::ToolSuggestDiscoverablePlugin;
use crate::ToolSuggestPluginDiscoveryInput;
use crate::app_mcp_routing::apply_app_mcp_routing_policy;
use crate::app_mcp_routing::plugin_supports_apps;
use crate::installed_marketplaces::installed_marketplace_roots_from_layer_stack;
use crate::is_openai_curated_marketplace_name;
use crate::loaded_cache_metrics;
use crate::loaded_cache_metrics::RequestOutcome;
use crate::loader::NonCuratedCacheRefreshMode;
use crate::loader::PluginHookLoadOutcome;
use crate::loader::TargetCuratedMarketplace;
use crate::loader::configured_curated_plugin_ids_from_codex_home;
use crate::loader::curated_plugin_cache_version;
use crate::loader::load_plugin_apps_from_manifest;
use crate::loader::load_plugin_hooks;
use crate::loader::load_plugin_hooks_from_layer_stack;
use crate::loader::load_plugin_mcp_servers_from_manifest_with_format;
use crate::loader::load_plugin_skill_inventory;
use crate::loader::load_plugins_from_layer_stack;
use crate::loader::log_plugin_load_errors;
use crate::loader::materialize_marketplace_plugin_source;
use crate::loader::plugin_capability_summary_from_root;
use crate::loader::plugin_is_eligible_for_target_marketplace;
use crate::loader::refresh_curated_plugin_cache;
use crate::loader::refresh_non_curated_plugin_cache_with_mode;
use crate::loader::remote_installed_plugins_to_config;
use crate::manifest::LoadedPluginManifest;
use crate::manifest::PluginManifestFormat;
use crate::manifest::PluginManifestInterface;
use crate::marketplace::MarketplaceError;
use crate::marketplace::MarketplaceInterface;
use crate::marketplace::MarketplaceListError;
use crate::marketplace::MarketplaceListOutcome;
use crate::marketplace::MarketplacePlugin;
use crate::marketplace::MarketplacePluginAuthPolicy;
use crate::marketplace::MarketplacePluginManifestFallback;
use crate::marketplace::MarketplacePluginPolicy;
use crate::marketplace::MarketplacePluginSource;
use crate::marketplace::ResolvedMarketplacePlugin;
use crate::marketplace::home_dir;
use crate::marketplace::list_marketplace_manifests;
use crate::marketplace::list_marketplaces_with_cache;
use crate::marketplace::load_local_manifest;
use crate::marketplace::plugin_interface_with_marketplace_category;
use crate::marketplace_policy::MarketplacePolicy;
use crate::marketplace_policy::configured_plugins_from_stack;
use crate::marketplace_upgrade::ConfigLayerReload;
use crate::marketplace_upgrade::ConfiguredMarketplaceUpgradeError;
use crate::marketplace_upgrade::ConfiguredMarketplaceUpgradeOutcome;
use crate::marketplace_upgrade::upgrade_configured_git_marketplaces_with_mode;
use crate::remote::CODEX_PRODUCT_SKU;
use crate::remote::InstalledPluginDisplayAssets;
use crate::remote::RecommendedPluginsMode;
use crate::remote::RemoteInstalledPlugin;
use crate::remote::RemoteInstalledPluginBundleSyncError;
use crate::remote::RemoteInstalledPluginBundleSyncOutcome;
use crate::remote::RemotePluginCatalogError;
use crate::remote::RemotePluginClientCache;
use crate::remote::RemotePluginMaterialization;
use crate::remote::RemotePluginScope;
use crate::remote::RemotePluginServiceConfig;
use crate::remote_legacy::RemotePluginFetchError;
use crate::remote_plugin_id_resolver::RemoteInstalledPluginsSnapshot;
use crate::remote_plugin_id_resolver::RemotePluginIdResolver;
use crate::remote_plugin_id_resolver::persisted_remote_plugin_id_for_installation;
use crate::skill_snapshots::new_plugin_skill_snapshots;
use crate::startup_sync::OPENAI_PLUGINS_GIT_URL;
use crate::startup_sync::curated_plugins_api_marketplace_path;
use crate::startup_sync::curated_plugins_repo_path;
use crate::startup_sync::read_curated_plugins_sha;
use crate::startup_sync::sync_openai_plugins_repo;
use crate::store::PluginInstallResult as StorePluginInstallResult;
use crate::store::PluginStore;
use crate::store::PluginStoreError;
use crate::store::RemoteCacheGate;
use crate::store::RemoteCacheWriter;
use crate::tool_suggest_metadata::ToolSuggestMetadataCache;
use codex_analytics::AnalyticsEventsClient;
use codex_analytics::PluginInstallSource;
use codex_config::ConfigLayerStack;
use codex_config::SkillConfigRules;
use codex_config::clear_user_plugin;
use codex_config::set_user_plugin_enabled;
use codex_config::skill_config_rules_from_stack;
use codex_config::types::PluginConfig;
use codex_config::types::PluginsConfigToml;
use codex_config::types::ToolSuggestDisabledTool;
use codex_config::types::ToolSuggestDiscoverableType;
use codex_connectors::ConnectorSnapshot;
use codex_connectors::PluginConnectorSource;
use codex_features::RuntimeAuthMode;
use codex_hooks::plugin_hook_declarations;
use codex_http_client::HttpClientFactory;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_plugin::AppConnectorId;
use codex_plugin::PluginCapabilitySummary;
use codex_plugin::PluginId;
use codex_plugin::PluginIdError;
use codex_plugin::PluginTelemetryMetadata;
use codex_plugin::app_connector_ids_from_declarations;
use codex_plugin::prompt_safe_plugin_description;
use codex_plugin_archive_verification::SigningKeyCache;
use codex_protocol::auth::AuthMode;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::Product;
use codex_runtime_agent_instance::RuntimeAuthSlot;
use codex_skills::SkillMetadata;
use codex_skills::SkillRootLoader;
use codex_skills::SkillRootSnapshots;
use codex_tools::DiscoverablePluginInfo;
use codex_tools::DiscoverableTool;
use codex_tools::filter_request_plugin_install_discoverable_tools_for_client;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use codex_utils_plugins::PluginIdentity;
use codex_utils_plugins::PluginSkillRoot;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::RwLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::OnceCell;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tracing::instrument;
use tracing::warn;

static CURATED_REPO_SYNC_STARTED: AtomicBool = AtomicBool::new(false);
const FEATURED_PLUGIN_IDS_CACHE_TTL: std::time::Duration =
    std::time::Duration::from_secs(60 * 60 * 3);
const REMOTE_INSTALLED_PLUGIN_SYNC_WAIT_TIMEOUT: Duration = Duration::from_secs(120);
const LOADED_PLUGINS_CACHE_CAPACITY: usize = 8;

type EffectivePluginsChangedCallback = Arc<dyn Fn(EffectivePluginsChange) + Send + Sync + 'static>;

/// Plugin refresh runs on a background OS thread. Capture the caller's Tokio runtime
/// so the worker can notify open chats there when their plugins change.
fn plugin_change_callback_for_worker(
    notify: EffectivePluginsChangedCallback,
) -> EffectivePluginsChangedCallback {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return notify;
    };
    Arc::new(move |change| {
        let notify = Arc::clone(&notify);
        runtime.spawn(async move { notify(change) });
    })
}

#[derive(Debug, Clone)]
pub struct PluginsConfigInput {
    pub config_layer_stack: ConfigLayerStack,
    pub plugins: PluginsConfigToml,
    pub model_provider_id: String,
    pub plugins_enabled: bool,
    pub remote_plugin_enabled: bool,
    pub chatgpt_base_url: String,
    pub product_sku: Option<String>,
    plugin_recommendations_enabled: bool,
    skill_catalog_cwd: Option<AbsolutePathBuf>,
    http_client_factory: HttpClientFactory,
    remote_http_clients: Arc<RemotePluginClientCache>,
    runtime_auth_mode: Option<RuntimeAuthMode>,
}

impl PluginsConfigInput {
    // Require validated policy at construction; a default followed by a setter could fail open.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config_layer_stack: ConfigLayerStack,
        plugins: PluginsConfigToml,
        model_provider_id: String,
        plugins_enabled: bool,
        remote_plugin_enabled: bool,
        chatgpt_base_url: String,
        http_client_factory: HttpClientFactory,
        product_sku: Option<String>,
    ) -> Self {
        Self {
            config_layer_stack,
            plugins,
            model_provider_id,
            plugins_enabled,
            remote_plugin_enabled,
            chatgpt_base_url,
            remote_http_clients: Arc::new(RemotePluginClientCache::new(
                http_client_factory.clone(),
            )),
            http_client_factory,
            product_sku,
            plugin_recommendations_enabled: false,
            skill_catalog_cwd: None,
            runtime_auth_mode: None,
        }
    }

    /// Only grouped catalogs need marketplace priority and plugin descriptions.
    pub fn with_skill_catalog(mut self, cwd: Option<AbsolutePathBuf>) -> Self {
        self.skill_catalog_cwd = cwd;
        self
    }

    pub fn with_plugin_recommendations_enabled(mut self, enabled: bool) -> Self {
        self.plugin_recommendations_enabled = enabled;
        self
    }

    pub fn with_runtime_auth_mode(mut self, mode: Option<RuntimeAuthMode>) -> Self {
        self.runtime_auth_mode = mode;
        self
    }

    /// Authenticated requests stay on the configured Plugin Service origin.
    pub fn remote_plugin_service_config(
        &self,
        runtime_auth: Option<(RuntimeAuthSlot, RuntimeAuthMode)>,
    ) -> RemotePluginServiceConfig {
        self.remote_plugin_service_config_with_signing_key_cache(runtime_auth, Arc::default())
    }

    pub(crate) fn remote_plugin_service_config_with_signing_key_cache(
        &self,
        runtime_auth: Option<(RuntimeAuthSlot, RuntimeAuthMode)>,
        signing_key_cache: Arc<SigningKeyCache>,
    ) -> RemotePluginServiceConfig {
        let runtime_auth = runtime_auth.filter(|_| {
            codex_http_client::classify_openai_api_url(&self.chatgpt_base_url)
                != codex_http_client::OpenAiDestination::Other
        });
        let mut config = RemotePluginServiceConfig::with_cached_clients(
            self.chatgpt_base_url.clone(),
            self.product_sku.clone(),
            runtime_auth,
            &self.remote_http_clients,
        );
        config.signing_key_cache = signing_key_cache;
        config
    }
}

/// Operation that requested a background sync of installed plugin bundles.
#[derive(Clone, Copy, Debug)]
pub enum InstalledPluginSyncSource {
    PluginInstalled,
    PluginList,
    Startup,
}

/// Effective-plugin changes that downstream composition layers may act on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectivePluginsChange {
    /// Joins this notification to its installed-plugin cache publication in diagnostics.
    pub metadata_change_id: Option<uuid::Uuid>,
    /// Hook verification alone doesn't change the plugin inventory.
    pub hook_trust_only: bool,
    /// A manual list is waiting to refresh the runtimes before it replies.
    pub manual_refresh_pending: bool,
    /// Remote bundles installed or checked by background installed-plugin sync.
    pub materialized_remote_plugins: Vec<RemotePluginMaterialization>,
}

/// Inputs used to select endpoint-backed plugin install candidates.
pub struct RecommendedPluginCandidatesInput<'a> {
    pub plugins_config: &'a PluginsConfigInput,
    pub auth: Option<&'a CodexAuth>,
    pub disabled_tools: &'a [ToolSuggestDisabledTool],
    pub app_server_client_name: Option<&'a str>,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct PluginServiceCacheKey {
    product_sku: String,
    scope: PluginServiceScope,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct PluginServiceScope {
    chatgpt_base_url: String,
    account_id: Option<String>,
    chatgpt_user_id: Option<String>,
    is_workspace_account: bool,
}

enum RecommendationFetchError {
    Superseded,
    Unavailable,
}

#[derive(Default)]
struct RecommendationCacheEntry {
    fetch_result: OnceCell<Result<RecommendedPluginsMode, RecommendationFetchError>>,
    initial_reconciliation: OnceLock<u64>,
    initial_installed_ids: OnceLock<Arc<HashSet<String>>>,
    // Refreshes share this identity. Clearing and recreating the key starts a new lifetime.
    cache_lifetime: Arc<()>,
    fallback: RecommendedPluginsMode,
}

impl RecommendationCacheEntry {
    fn fallback_mode(&self) -> RecommendedPluginsMode {
        let mut fallback = match self.fetch_result.get() {
            Some(Ok(mode)) => mode,
            Some(Err(_)) | None => &self.fallback,
        }
        .clone();
        if let Some(installed) = self.initial_installed_ids.get()
            && let RecommendedPluginsMode::Endpoint { plugins } = &mut fallback
        {
            plugins.retain(|plugin| !installed.contains(&plugin.remote_plugin_id));
        }
        fallback
    }

    fn for_refresh(&self) -> Arc<Self> {
        Arc::new(Self {
            cache_lifetime: Arc::clone(&self.cache_lifetime),
            fallback: self.fallback_mode(),
            ..Self::default()
        })
    }
}

#[derive(Clone)]
struct CachedFeaturedPluginIds {
    key: PluginServiceCacheKey,
    expires_at: Instant,
    featured_plugin_ids: Vec<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RemoteInstalledPluginsAuthIdentity {
    auth_mode: Option<AuthMode>,
    account_id: Option<String>,
    chatgpt_user_id: Option<String>,
    is_workspace_account: Option<bool>,
}

impl RemoteInstalledPluginsAuthIdentity {
    pub(crate) fn from_auth(auth: Option<&CodexAuth>) -> Self {
        Self {
            auth_mode: auth.map(CodexAuth::api_auth_mode),
            account_id: auth.and_then(CodexAuth::get_account_id),
            chatgpt_user_id: auth.and_then(CodexAuth::get_chatgpt_user_id),
            is_workspace_account: auth.map(CodexAuth::is_workspace_account),
        }
    }
}

#[derive(Default)]
struct RemoteInstalledPluginsCache {
    generation: u64,
    auth_identity: Option<RemoteInstalledPluginsAuthIdentity>,
    // The installed cache is shared across backends; compare inventories only within this scope.
    snapshot_scope: Option<PluginServiceScope>,
    reconciliation: ReconciliationState,
    plugins: Option<Vec<RemoteInstalledPlugin>>,
    pending_runtime_change: Option<uuid::Uuid>,
    display_assets: InstalledPluginDisplayAssets,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ReconciliationState {
    #[default]
    Idle,
    Running,
    // A cancelled pass may mutate bundles before publication; retry must notify consumers.
    RetryRequired,
    Retrying,
}

impl ReconciliationState {
    fn is_running(self) -> bool {
        matches!(self, Self::Running | Self::Retrying)
    }

    fn requires_retry(self) -> bool {
        matches!(self, Self::RetryRequired | Self::Retrying)
    }
}

struct InstalledPluginCacheUpdate {
    metadata_change_id: Option<uuid::Uuid>,
}

enum RemoteInstalledPluginsCachePublication {
    Refresh(InstalledPluginDisplayAssets),
    Reconcile,
}

struct RemoteInstalledPluginsReconciliationGuard<'a> {
    manager: &'a PluginsManager,
    generation: u64,
    committed: bool,
}

impl Drop for RemoteInstalledPluginsReconciliationGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.manager.abandon_remote_installed_plugins_reconcile(
                self.generation,
                /*require_refresh*/ true,
            );
        }
    }
}

struct RemoteInstalledPluginsCacheRefreshRequest {
    generation: u64,
    service_config: RemotePluginServiceConfig,
    auth: Option<CodexAuth>,
    notify: RemoteInstalledPluginsCacheRefreshNotify,
    // App-server attaches side effects such as skills metadata invalidation and MCP refreshes when
    // remote installed state changes.
    on_effective_plugins_changed: Option<EffectivePluginsChangedCallback>,
    change: EffectivePluginsChange,
}

#[derive(Clone, Copy)]
enum RemoteInstalledPluginsCacheRefreshNotify {
    IfCacheChanged,
    // Remote mutations may change local bundles or active MCP state even when the installed set is
    // unchanged. Notify after `/installed` succeeds so MCP refreshes are ordered after the remote
    // installed cache.
    AfterSuccessfulRefresh,
}

#[derive(Default)]
struct RemoteInstalledPluginsCacheRefreshState {
    requested: Option<RemoteInstalledPluginsCacheRefreshRequest>,
    in_flight: bool,
}

struct RemoteCatalogCacheRefreshRequest {
    service_config: RemotePluginServiceConfig,
    auth: Option<CodexAuth>,
    scopes: BTreeSet<RemotePluginScope>,
}

impl RemoteCatalogCacheRefreshRequest {
    fn has_same_cache_identity(&self, other: &Self) -> bool {
        self.service_config == other.service_config
            && self.auth.as_ref().and_then(CodexAuth::get_account_id)
                == other.auth.as_ref().and_then(CodexAuth::get_account_id)
            && self.auth.as_ref().and_then(CodexAuth::get_chatgpt_user_id)
                == other.auth.as_ref().and_then(CodexAuth::get_chatgpt_user_id)
            && self.auth.as_ref().map(CodexAuth::is_workspace_account)
                == other.auth.as_ref().map(CodexAuth::is_workspace_account)
    }
}

#[derive(Default)]
struct RemoteCatalogCacheRefreshState {
    requests: VecDeque<RemoteCatalogCacheRefreshRequest>,
    in_flight: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginListBackgroundTaskOptions {
    pub local_marketplaces: Vec<ConfiguredMarketplace>,
    pub remote_catalog_cache_refresh_scopes: BTreeSet<RemotePluginScope>,
}

#[derive(Clone, PartialEq, Eq)]
struct NonCuratedCacheRefreshRequest {
    provider: LocalMarketplaceProvider,
    roots: Vec<AbsolutePathBuf>,
    configured_plugin_sources: Vec<NonCuratedPluginSource>,
    mode: NonCuratedCacheRefreshMode,
    git_mode: PluginGitMode,
}

impl NonCuratedCacheRefreshRequest {
    fn covers_sources_for(&self, other: &Self) -> bool {
        self.roots == other.roots
            && self.configured_plugin_sources == other.configured_plugin_sources
            && (self.git_mode == other.git_mode || self.git_mode == PluginGitMode::Manual)
    }
}

#[derive(Clone, PartialEq, Eq)]
struct NonCuratedPluginSource {
    marketplace_path: AbsolutePathBuf,
    plugin_key: String,
    source: MarketplacePluginSource,
    local_version: Option<String>,
}

#[derive(Default)]
struct NonCuratedCacheRefreshState {
    // Refreshes configured plugins for the list, including ones that still need to be installed.
    // Keep this request while it runs so a matching list can reuse it. If a different list
    // replaces it, the worker finishes its current pass before handling the newer one.
    pending_configured_plugins_refresh: Option<NonCuratedCacheRefreshRequest>,
    // A manual refresh can cover or replace a background list's request.
    pending_notification: Option<EffectivePluginsChangedCallback>,
    last_refreshed: Option<NonCuratedCacheRefreshRequest>,
    in_flight: bool,
}

struct NonCuratedPluginBatchOutcome {
    completed_without_errors: bool,
    cache_changed: bool,
}

#[derive(Clone, Copy, Default)]
struct NonCuratedCacheRefreshCompletion {
    sequence: u64,
    changed_sequence: u64,
}

#[derive(Default)]
struct ConfiguredMarketplaceUpgradeState {
    in_flight: bool,
}

fn plugin_service_cache_key(
    config: &PluginsConfigInput,
    auth: Option<&CodexAuth>,
) -> PluginServiceCacheKey {
    PluginServiceCacheKey {
        product_sku: config
            .product_sku
            .as_deref()
            .unwrap_or(CODEX_PRODUCT_SKU)
            .to_owned(),
        scope: plugin_service_scope(&config.chatgpt_base_url, auth),
    }
}

fn plugin_service_scope(chatgpt_base_url: &str, auth: Option<&CodexAuth>) -> PluginServiceScope {
    PluginServiceScope {
        chatgpt_base_url: chatgpt_base_url.trim_end_matches('/').to_owned(),
        account_id: auth.and_then(CodexAuth::get_account_id),
        chatgpt_user_id: auth.and_then(CodexAuth::get_chatgpt_user_id),
        is_workspace_account: auth.is_some_and(CodexAuth::is_workspace_account),
    }
}

fn installed_plugin_recommendation_state(
    plugins: &[RemoteInstalledPlugin],
) -> HashSet<(&str, &str, &str, bool)> {
    plugins
        .iter()
        .map(|plugin| {
            (
                plugin.marketplace_name.as_str(),
                plugin.name.as_str(),
                plugin.id.as_str(),
                plugin.enabled,
            )
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInstallRequest {
    pub plugin_name: String,
    pub marketplace_path: AbsolutePathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginReadRequest {
    pub plugin_name: String,
    pub marketplace_path: AbsolutePathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInstallOutcome {
    pub plugin_id: PluginId,
    pub plugin_version: String,
    pub installed_path: AbsolutePathBuf,
    pub auth_policy: MarketplacePluginAuthPolicy,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginReadOutcome {
    pub marketplace_name: String,
    pub marketplace_path: Option<AbsolutePathBuf>,
    pub plugin: PluginDetail,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginDetail {
    pub id: String,
    pub name: String,
    pub local_version: Option<String>,
    pub description: Option<String>,
    pub source: MarketplacePluginSource,
    pub policy: MarketplacePluginPolicy,
    pub interface: Option<PluginManifestInterface>,
    pub keywords: Vec<String>,
    pub installed: bool,
    pub enabled: bool,
    pub skills: Vec<SkillMetadata>,
    pub disabled_skill_paths: HashSet<PathUri>,
    /// Packaged onboarding path; callers apply visibility and enablement.
    pub onboarding_skill: Option<AbsolutePathBuf>,
    pub hooks: Vec<PluginHookSummary>,
    pub apps: Vec<AppConnectorId>,
    pub app_category_by_id: HashMap<String, String>,
    pub mcp_server_names: Vec<String>,
    pub details_unavailable_reason: Option<PluginDetailsUnavailableReason>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginHookSummary {
    pub key: String,
    pub event_name: HookEventName,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginDetailsUnavailableReason {
    InstallRequiredForRemoteSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredMarketplace {
    pub name: String,
    pub path: AbsolutePathBuf,
    pub interface: Option<MarketplaceInterface>,
    pub plugins: Vec<ConfiguredMarketplacePlugin>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredMarketplacePlugin {
    pub id: String,
    pub name: String,
    pub local_version: Option<String>,
    pub installed_version: Option<String>,
    pub source: MarketplacePluginSource,
    pub policy: MarketplacePluginPolicy,
    pub interface: Option<PluginManifestInterface>,
    pub keywords: Vec<String>,
    pub manifest_fallback: Option<MarketplacePluginManifestFallback>,
    pub installed: bool,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfiguredMarketplaceListOutcome {
    pub marketplaces: Vec<ConfiguredMarketplace>,
    pub errors: Vec<MarketplaceListError>,
}

/// Catalog paths and plugin IDs already claimed by earlier project scopes in this request.
#[derive(Default)]
struct MarketplaceSelection {
    paths: HashSet<AbsolutePathBuf>,
    plugin_ids: HashSet<String>,
}

#[derive(Default)]
struct ConfiguredPluginStates {
    configured: HashSet<String>,
    enabled: HashSet<String>,
}

impl From<PluginDetail> for PluginCapabilitySummary {
    fn from(value: PluginDetail) -> Self {
        let has_skills = value.skills.iter().any(|skill| {
            !value
                .disabled_skill_paths
                .contains(&skill.path_to_skills_md)
        });
        Self {
            config_name: value.id,
            display_name: value.name,
            plugin_namespace: None,
            description: prompt_safe_plugin_description(value.description.as_deref()),
            has_skills,
            mcp_server_names: value.mcp_server_names,
            app_connector_ids: value.apps,
        }
    }
}

pub struct PluginsManager {
    codex_home: PathBuf,
    store: PluginStore,
    featured_plugin_ids_cache: RwLock<Option<CachedFeaturedPluginIds>>,
    recommended_plugins_cache: Mutex<HashMap<PluginServiceCacheKey, Arc<RecommendationCacheEntry>>>,
    configured_marketplace_upgrade_state: RwLock<ConfiguredMarketplaceUpgradeState>,
    non_curated_cache_refresh_lock: Semaphore,
    non_curated_cache_refresh_state: RwLock<NonCuratedCacheRefreshState>,
    non_curated_cache_refresh_completion: watch::Sender<NonCuratedCacheRefreshCompletion>,
    // Loaded capabilities vary by effective configuration and, for remote plugins, account.
    loaded_plugins_cache: Mutex<LoadedPluginsCache>,
    loaded_plugins_load_semaphore: Semaphore,
    skill_root_loader: Arc<dyn SkillRootLoader<PluginSkillRoot>>,
    tool_suggest_metadata_cache: ToolSuggestMetadataCache,
    remote_installed_plugins_cache: RwLock<RemoteInstalledPluginsCache>,
    remote_installed_plugin_bundle_sync_gate: Arc<RemoteCacheGate>,
    remote_installed_plugins_cache_refresh_state: RwLock<RemoteInstalledPluginsCacheRefreshState>,
    remote_catalog_cache_refresh_state: RwLock<RemoteCatalogCacheRefreshState>,
    signing_key_cache: Arc<SigningKeyCache>,
    restriction_product: Option<Product>,
    auth_manager: Arc<AuthManager>,
    runtime_auth: RuntimeAuthSlot,
    analytics_events_client: RwLock<Option<AnalyticsEventsClient>>,
    catalog_provider: Arc<dyn PluginProvider>,
    plugin_install_source: PluginInstallSource,
}

#[derive(Clone)]
struct LoadedPluginsCacheEntry {
    id: Arc<()>,
    key: PluginLoadCacheKey,
    plugins: Vec<LoadedPlugin>,
    plugin_skill_snapshots: SkillRootSnapshots<PluginSkillRoot>,
}

#[derive(Default)]
struct LoadedPluginsCache {
    generation: u64,
    // Most recently used first.
    entries: VecDeque<Arc<LoadedPluginsCacheEntry>>,
}

type StartupPluginScan = Weak<OnceLock<Arc<()>>>;
type PluginLookup = (PluginLoadCacheKey, StartupPluginScan);

fn record_scan(scan: &StartupPluginScan, id: &Arc<()>) {
    if let Some(scan) = scan.upgrade() {
        scan.get_or_init(|| Arc::clone(id));
    }
}

impl LoadedPluginsCache {
    fn get(
        cache: &Mutex<Self>,
        (key, scan): &PluginLookup,
        store: &PluginStore,
    ) -> Option<Arc<LoadedPluginsCacheEntry>> {
        let (generation, entry) = {
            let cache = cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = cache.entries.iter().find(|entry| &entry.key == key)?;
            (cache.generation, Arc::clone(entry))
        };
        // Another process can replace installed versions without invalidating this manager.
        // Keep the parsed skills paired with the installation whose paths they advertise.
        // Validate outside the cache lock so filesystem work does not block other cache keys.
        let checked_id = scan.upgrade().and_then(|scan| scan.get().cloned());
        let checked = checked_id.is_some_and(|id| Arc::ptr_eq(&id, &entry.id));
        let stale = entry.plugins.iter().any(|plugin| {
            // A background upgrade may have removed the active directory since the first scan.
            if checked && plugin.error.is_none() {
                let root = plugin.root.as_path();
                return plugin.enabled && !root.symlink_metadata().is_ok_and(|meta| meta.is_dir());
            }
            let Ok(plugin_id) = PluginId::parse(&plugin.config_name) else {
                return false;
            };
            let installed_root = store
                .active_plugin_root(&plugin_id)
                .unwrap_or_else(|| store.plugin_base_root(&plugin_id));
            installed_root != plugin.root
        });
        let mut cache = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.generation != generation {
            return None;
        }
        // A load can replace this key without changing the cache generation.
        let index = cache
            .entries
            .iter()
            .position(|current| Arc::ptr_eq(current, &entry))?;
        let current = cache.entries.remove(index)?;
        if stale {
            return None;
        }
        record_scan(scan, &entry.id);
        cache.entries.push_front(current);
        Some(entry)
    }
}

#[derive(Clone, PartialEq, Eq)]
struct PluginLoadCacheKey {
    configured_plugins: HashMap<String, PluginConfig>,
    plugin_policy: PluginsConfigToml,
    skill_config_rules: SkillConfigRules,
    remote_global_catalog_active: bool,
    auth_identity: Option<RemoteInstalledPluginsAuthIdentity>,
}

impl PluginLoadCacheKey {
    fn from_config(
        config: &PluginsConfigInput,
        codex_home: &Path,
        remote_global_catalog_active: bool,
        auth_identity: RemoteInstalledPluginsAuthIdentity,
    ) -> Self {
        let mut configured_plugins =
            configured_plugins_from_stack(&config.config_layer_stack, codex_home);
        let mut plugin_policy = config.plugins.clone();
        // Apps policy is resolved separately and does not affect loaded plugin contents.
        for plugin in configured_plugins
            .values_mut()
            .chain(plugin_policy.plugins.values_mut())
        {
            plugin.apps.clear();
        }
        Self {
            configured_plugins,
            plugin_policy,
            skill_config_rules: skill_config_rules_from_stack(&config.config_layer_stack),
            remote_global_catalog_active,
            // Local curated loads are auth-independent; only remote snapshots vary by account.
            auth_identity: remote_global_catalog_active.then_some(auth_identity),
        }
    }
}

fn target_curated_marketplace(auth_mode: Option<AuthMode>) -> TargetCuratedMarketplace {
    if auth_mode.is_some_and(AuthMode::uses_codex_backend) {
        TargetCuratedMarketplace::OpenAiWithRemote
    } else {
        TargetCuratedMarketplace::OpenAiApi
    }
}

impl PluginsManager {
    /// Build remote service state from the request's effective mode and this harness's runtime.
    pub fn remote_plugin_service_config(
        &self,
        config: &PluginsConfigInput,
    ) -> RemotePluginServiceConfig {
        config.remote_plugin_service_config_with_signing_key_cache(
            config
                .runtime_auth_mode
                .map(|mode| (Arc::clone(&self.runtime_auth), mode)),
            Arc::clone(&self.signing_key_cache),
        )
    }

    pub fn auth_manager(&self) -> Arc<AuthManager> {
        Arc::clone(&self.auth_manager)
    }

    pub fn pending_hook_trust_root(&self, plugin_key: &str) -> Option<AbsolutePathBuf> {
        let id = PluginId::parse(plugin_key).ok()?;
        codex_plugin_materialization::reconcile::pending_hook_trust_root(&self.store, &id)
    }

    /// Build the cache path for an already selected version without scanning again.
    pub fn cached_plugin_path(&self, key: &str, version: Option<&str>) -> Option<AbsolutePathBuf> {
        let version = version?;
        crate::store::validate_plugin_version_segment(version).ok()?;
        let id = PluginId::parse(key).ok()?;
        Some(self.store.plugin_root(&id, version))
    }

    /// Return the version of the materialized remote package matching its catalog identity.
    pub fn local_remote_plugin_version(
        &self,
        plugin_key: &str,
        remote_plugin_id: &str,
    ) -> Option<String> {
        let plugin_id = PluginId::parse(plugin_key).ok()?;
        let root = self.matching_remote_plugin_root(&plugin_id, remote_plugin_id)?;
        root.as_path().file_name()?.to_str().map(str::to_owned)
    }

    fn matching_remote_plugin_root(
        &self,
        plugin_id: &PluginId,
        remote_plugin_id: &str,
    ) -> Option<AbsolutePathBuf> {
        let installation = self.store.active_plugin_installation(plugin_id)?;
        if installation.persisted_remote_plugin_id().ok()?.as_deref() != Some(remote_plugin_id) {
            return None;
        }
        codex_utils_plugins::find_plugin_manifest_path(installation.root.as_path())?;
        Some(installation.root)
    }

    /// Read the version and hook declarations from the same matching installed bundle.
    pub fn local_remote_plugin_details(
        &self,
        plugin_key: &str,
        remote_plugin_id: &str,
    ) -> (Option<String>, Vec<PluginHookSummary>) {
        let Ok(plugin_id) = PluginId::parse(plugin_key) else {
            return (None, Vec::new());
        };
        let Some(root) = self.matching_remote_plugin_root(&plugin_id, remote_plugin_id) else {
            return (None, Vec::new());
        };
        let version = root
            .as_path()
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned);
        let hooks = self
            .store
            .manifest_cache
            .load(root.as_path())
            .map(|manifest| self.plugin_hook_summaries(&root, &plugin_id, &manifest))
            .unwrap_or_default();
        (version, hooks)
    }

    fn plugin_hook_summaries(
        &self,
        root: &AbsolutePathBuf,
        plugin_id: &PluginId,
        manifest: &LoadedPluginManifest,
    ) -> Vec<PluginHookSummary> {
        let (sources, _) = load_plugin_hooks(
            root,
            plugin_id,
            &self
                .store
                .plugin_data_root_for_format(plugin_id, manifest.format),
            &manifest.manifest.paths,
            manifest.format,
        );
        plugin_hook_declarations(&sources)
            .into_iter()
            .map(|hook| PluginHookSummary {
                key: hook.key,
                event_name: hook.event_name,
            })
            .collect()
    }

    pub fn runtime_auth_slot(&self) -> RuntimeAuthSlot {
        Arc::clone(&self.runtime_auth)
    }

    /// Reuse host configuration without sharing another actor's remote caches or credentials.
    pub fn for_auth_context(
        &self,
        auth_manager: Arc<AuthManager>,
        runtime_auth: RuntimeAuthSlot,
    ) -> Self {
        Self::new_with_options(
            self.codex_home.clone(),
            self.restriction_product,
            auth_manager,
            runtime_auth,
            Arc::clone(&self.skill_root_loader),
            Arc::clone(&self.catalog_provider),
        )
        .with_plugin_install_source(self.plugin_install_source)
    }

    // TODO: Remove this constructor once all callers explicitly provide a PluginProvider.
    pub fn new(
        codex_home: PathBuf,
        auth_manager: Arc<AuthManager>,
        skill_root_loader: Arc<dyn SkillRootLoader<PluginSkillRoot>>,
    ) -> Self {
        Self::new_with_options(
            codex_home,
            Some(Product::Codex),
            auth_manager,
            RuntimeAuthSlot::default(),
            skill_root_loader,
            Arc::new(CompositePluginProvider::local_and_remote()),
        )
    }

    pub fn new_with_options(
        codex_home: PathBuf,
        restriction_product: Option<Product>,
        auth_manager: Arc<AuthManager>,
        runtime_auth: RuntimeAuthSlot,
        skill_root_loader: Arc<dyn SkillRootLoader<PluginSkillRoot>>,
        catalog_provider: Arc<dyn PluginProvider>,
    ) -> Self {
        // Product restrictions are enforced at marketplace admission time for a given CODEX_HOME:
        // listing, install, and curated refresh all consult this restriction context before new
        // plugins enter local config or cache. After admission, runtime plugin loading trusts the
        // contents of that CODEX_HOME and does not re-filter configured plugins by product, so
        // already-admitted plugins may continue exposing MCP servers/tools from shared local state.
        //
        // This assumes a single CODEX_HOME is only used by one product.
        let remote_installed_plugin_bundle_sync_gate =
            crate::remote::remote_installed_plugin_bundle_sync_gate(&codex_home);
        let store = PluginStore::new(codex_home.clone());
        let tool_suggest_metadata_cache =
            ToolSuggestMetadataCache::new(Arc::clone(&store.manifest_cache));
        Self {
            codex_home,
            store,
            featured_plugin_ids_cache: RwLock::new(None),
            recommended_plugins_cache: Mutex::new(HashMap::new()),
            configured_marketplace_upgrade_state: RwLock::new(
                ConfiguredMarketplaceUpgradeState::default(),
            ),
            non_curated_cache_refresh_lock: Semaphore::new(/*permits*/ 1),
            non_curated_cache_refresh_state: RwLock::new(NonCuratedCacheRefreshState::default()),
            non_curated_cache_refresh_completion: watch::channel(
                NonCuratedCacheRefreshCompletion::default(),
            )
            .0,
            loaded_plugins_cache: Mutex::new(LoadedPluginsCache::default()),
            loaded_plugins_load_semaphore: Semaphore::new(/*permits*/ 1),
            skill_root_loader,
            tool_suggest_metadata_cache,
            remote_installed_plugins_cache: RwLock::new(RemoteInstalledPluginsCache::default()),
            remote_installed_plugin_bundle_sync_gate,
            remote_installed_plugins_cache_refresh_state: RwLock::new(
                RemoteInstalledPluginsCacheRefreshState::default(),
            ),
            remote_catalog_cache_refresh_state: RwLock::new(
                RemoteCatalogCacheRefreshState::default(),
            ),
            signing_key_cache: Arc::default(),
            restriction_product,
            auth_manager,
            runtime_auth,
            analytics_events_client: RwLock::new(None),
            catalog_provider,
            plugin_install_source: PluginInstallSource::Manual,
        }
    }

    /// Select registered discovery sources for the effective request settings.
    /// Installed packages and hooks remain available independently of discovery.
    pub fn marketplace_sources(
        &self,
        remote_plugin_enabled: bool,
        auth_mode: Option<AuthMode>,
    ) -> MarketplaceSources {
        self.catalog_provider.marketplace_sources(MarketplaceQuery {
            remote_plugin_enabled,
            auth_mode,
        })
    }

    pub(crate) fn codex_home(&self) -> &Path {
        &self.codex_home
    }

    pub fn plugin_provider(&self) -> &dyn PluginProvider {
        self.catalog_provider.as_ref()
    }

    pub async fn list_tool_suggest_discoverable_plugins(
        &self,
        input: &ToolSuggestPluginDiscoveryInput,
        auth: Option<&CodexAuth>,
    ) -> anyhow::Result<Vec<ToolSuggestDiscoverablePlugin>> {
        if !input.plugins.plugins_enabled {
            return Ok(vec![]);
        }
        let sources = self.marketplace_sources(
            input.plugins.remote_plugin_enabled,
            auth.map(CodexAuth::api_auth_mode),
        );
        self.catalog_provider
            .list_suggestions(self, input, auth, sources)
            .await
    }

    pub fn with_plugin_install_source(mut self, source: PluginInstallSource) -> Self {
        self.plugin_install_source = source;
        self
    }

    pub fn auth_mode(&self) -> Option<AuthMode> {
        self.auth_manager.get_api_auth_mode()
    }

    fn remote_global_catalog_active(&self, config: &PluginsConfigInput) -> bool {
        RemoteMarketplaceProvider::is_active(MarketplaceQuery {
            remote_plugin_enabled: config.remote_plugin_enabled,
            auth_mode: self.auth_mode(),
        })
    }

    /// Starts the local curated marketplace sync when the remote catalog is unavailable.
    pub fn maybe_start_curated_repo_sync_for_config(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        on_effective_plugins_changed: Option<EffectivePluginsChangedCallback>,
    ) {
        if config.plugins_enabled
            && self
                .marketplace_sources(config.remote_plugin_enabled, self.auth_mode())
                .curated_sync()
                .is_some()
            && MarketplacePolicy::from_requirements(config.config_layer_stack.requirements())
                .validate_git_source(OPENAI_PLUGINS_GIT_URL, /*ref_name*/ None)
                .is_ok()
        {
            self.start_curated_repo_sync(
                config.http_client_factory.clone(),
                on_effective_plugins_changed,
            );
        }
    }

    pub fn set_analytics_events_client(&self, analytics_events_client: AnalyticsEventsClient) {
        let mut stored_client = match self.analytics_events_client.write() {
            Ok(client_guard) => client_guard,
            Err(err) => err.into_inner(),
        };
        *stored_client = Some(analytics_events_client);
    }

    fn restriction_product_matches(&self, products: Option<&[Product]>) -> bool {
        match products {
            None => true,
            Some([]) => false,
            Some(products) => self
                .restriction_product
                .is_some_and(|product| product.matches_product_restriction(products)),
        }
    }

    /// Returns skill snapshots parsed while loading the matching plugin cache entry.
    pub fn plugin_skill_snapshots_for_config(
        &self,
        config: &PluginsConfigInput,
    ) -> Option<SkillRootSnapshots<PluginSkillRoot>> {
        if !config.plugins_enabled {
            return None;
        }
        let auth = self.auth_manager.auth_cached();
        let key = PluginLoadCacheKey::from_config(
            config,
            self.codex_home.as_path(),
            self.remote_global_catalog_active(config),
            RemoteInstalledPluginsAuthIdentity::from_auth(auth.as_ref()),
        );
        let key = (key, config.config_layer_stack.startup_plugin_scan.clone());
        LoadedPluginsCache::get(&self.loaded_plugins_cache, &key, &self.store)
            .map(|cached| cached.plugin_skill_snapshots.clone())
    }

    #[instrument(
        name = "plugins_for_config",
        level = "info",
        skip_all,
        fields(
            otel.name = "plugins_for_config",
            plugins_enabled = config.plugins_enabled
        )
    )]
    pub async fn plugins_for_config(&self, config: &PluginsConfigInput) -> PluginLoadOutcome {
        if !config.plugins_enabled {
            return PluginLoadOutcome::default();
        }

        // Both the semaphore wait and skill loading can outlive the auth state captured at the
        // start of this load. Account switches require a restart, so discard those passes;
        // same-account revisions also cover ordinary token refreshes, where returning no plugins
        // is wrong, so retry those instead.
        let auth_change_receiver = self.auth_manager.auth_change_receiver();
        let mut cache_outcome = RequestOutcome::Hit;
        let scan = &config.config_layer_stack.startup_plugin_scan;

        loop {
            let auth_revision = *auth_change_receiver.borrow();
            let remote_global_catalog_active = self.remote_global_catalog_active(config);
            let auth = self.auth_manager.auth_cached();
            let auth_mode = auth.as_ref().map(CodexAuth::api_auth_mode);
            let auth_identity = RemoteInstalledPluginsAuthIdentity::from_auth(auth.as_ref());
            let cache_key = PluginLoadCacheKey::from_config(
                config,
                self.codex_home.as_path(),
                remote_global_catalog_active,
                auth_identity.clone(),
            );
            let cache_key = (cache_key, scan.clone());
            if let Some(plugins) = self.cached_loaded_plugins(&cache_key) {
                let outcome = self
                    .resolve_loaded_plugins_for_auth(plugins, auth_mode, config)
                    .await;
                if *auth_change_receiver.borrow() == auth_revision {
                    cache_outcome.record();
                    return outcome;
                }
                if !self.remote_installed_plugins_auth_is_current(&auth_identity) {
                    return PluginLoadOutcome::default();
                }
                continue;
            }

            if matches!(cache_outcome, RequestOutcome::Hit) {
                cache_outcome = RequestOutcome::HitAfterWait;
            }
            let wait_started = Instant::now();
            let load_permit = self.loaded_plugins_load_semaphore.acquire().await;
            loaded_cache_metrics::record_duration(
                loaded_cache_metrics::WAIT_DURATION,
                wait_started.elapsed(),
            );
            let Ok(_load_permit) = load_permit else {
                warn!("plugin load semaphore closed");
                return PluginLoadOutcome::default();
            };
            if *auth_change_receiver.borrow() != auth_revision {
                if !self.remote_installed_plugins_auth_is_current(&auth_identity) {
                    return PluginLoadOutcome::default();
                }
                continue;
            }
            if let Some(plugins) = self.cached_loaded_plugins(&cache_key) {
                let outcome = self
                    .resolve_loaded_plugins_for_auth(plugins, auth_mode, config)
                    .await;
                if *auth_change_receiver.borrow() == auth_revision {
                    cache_outcome.record();
                    return outcome;
                }
                if !self.remote_installed_plugins_auth_is_current(&auth_identity) {
                    return PluginLoadOutcome::default();
                }
                continue;
            }
            let cache_generation = self.loaded_plugins_cache_generation();
            let plugin_skill_snapshots = new_plugin_skill_snapshots();
            cache_outcome = RequestOutcome::Load;
            let load_started = Instant::now();
            let plugins = load_plugins_from_layer_stack(
                &config.config_layer_stack,
                &config.plugins,
                self.remote_installed_plugins_snapshot(),
                &self.store,
                Some(&plugin_skill_snapshots),
                self.restriction_product,
                remote_global_catalog_active,
                self.skill_root_loader.as_ref(),
            )
            .await;
            loaded_cache_metrics::record_duration(
                loaded_cache_metrics::LOAD_DURATION,
                load_started.elapsed(),
            );
            if *auth_change_receiver.borrow() != auth_revision {
                if !self.remote_installed_plugins_auth_is_current(&auth_identity) {
                    return PluginLoadOutcome::default();
                }
                continue;
            }
            log_plugin_load_errors(&plugins);
            self.cache_loaded_plugins_if_current(
                cache_generation,
                cache_key,
                plugins.clone(),
                plugin_skill_snapshots,
            );
            let outcome = self
                .resolve_loaded_plugins_for_auth(plugins, auth_mode, config)
                .await;
            if *auth_change_receiver.borrow() == auth_revision {
                cache_outcome.record();
                return outcome;
            }
            if !self.remote_installed_plugins_auth_is_current(&auth_identity) {
                return PluginLoadOutcome::default();
            }
        }
    }

    async fn resolve_loaded_plugins_for_auth(
        &self,
        mut plugins: Vec<LoadedPlugin>,
        auth_mode: Option<AuthMode>,
        config: &PluginsConfigInput,
    ) -> PluginLoadOutcome {
        let target_curated_marketplace = target_curated_marketplace(auth_mode);
        plugins.retain(|plugin| {
            plugin_is_eligible_for_target_marketplace(
                &plugin.config_name,
                target_curated_marketplace,
            )
        });
        for plugin in &mut plugins {
            let plugin_active = plugin.is_active();
            apply_app_mcp_routing_policy(
                &mut plugin.apps,
                &mut plugin.mcp_servers,
                auth_mode,
                plugin_active,
            );
        }
        let mut outcome = PluginLoadOutcome::from_plugins(plugins);
        // Marketplace policy and display data can change independently of installed skills.
        if let Some(cwd) = &config.skill_catalog_cwd {
            outcome.skill_catalog =
                Arc::new(self.load_plugin_index(config, outcome.plugins(), cwd).await);
        }
        outcome
    }

    pub fn clear_cache(&self) {
        self.clear_loaded_plugins_cache();
        let mut featured_plugin_ids_cache = match self.featured_plugin_ids_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        *featured_plugin_ids_cache = None;
    }

    pub fn clear_recommended_plugins_cache(&self) {
        self.recommended_plugins_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Reload the affected actors' SKU-specific catalogs on demand after a known tooling change.
    pub fn invalidate_recommendations_for_actors<'a>(
        &self,
        chatgpt_base_url: &str,
        actors: impl IntoIterator<Item = &'a CodexAuth>,
    ) {
        let scopes = actors
            .into_iter()
            .map(|auth| plugin_service_scope(chatgpt_base_url, Some(auth)))
            .collect::<Vec<_>>();
        let mut cache = self
            .recommended_plugins_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (key, entry) in cache.iter_mut() {
            if scopes.contains(&key.scope) {
                *entry = entry.for_refresh();
            }
        }
    }

    fn clear_loaded_plugins_cache(&self) {
        self.tool_suggest_metadata_cache.clear();
        let mut cache = match self.loaded_plugins_cache.lock() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        cache.generation = cache.generation.wrapping_add(1);
        cache.entries.clear();
        drop(cache);
        loaded_cache_metrics::record_event("clear");
    }

    fn clear_caches_after_marketplace_source_refresh(
        &self,
        installed_plugin_cache_refreshed: bool,
        on_effective_plugins_changed: Option<&EffectivePluginsChangedCallback>,
    ) {
        if installed_plugin_cache_refreshed {
            self.clear_cache();
            if let Some(on_effective_plugins_changed) = on_effective_plugins_changed {
                on_effective_plugins_changed(EffectivePluginsChange::default());
            }
        } else {
            self.tool_suggest_metadata_cache.clear();
        }
    }

    /// Resolve plugin hooks for a config layer stack without loading other plugin capabilities.
    pub async fn plugin_hooks_for_layer_stack(
        &self,
        config_layer_stack: &ConfigLayerStack,
        config: &PluginsConfigInput,
    ) -> PluginHookLoadOutcome {
        if !config.plugins_enabled {
            return PluginHookLoadOutcome::default();
        }
        let target_curated_marketplace = target_curated_marketplace(self.auth_mode());
        load_plugin_hooks_from_layer_stack(
            config_layer_stack,
            &config.plugins,
            self.remote_installed_plugin_configs(),
            &self.store,
            target_curated_marketplace,
            self.remote_global_catalog_active(config),
        )
        .await
    }

    fn cached_loaded_plugins(&self, key: &PluginLookup) -> Option<Vec<LoadedPlugin>> {
        LoadedPluginsCache::get(&self.loaded_plugins_cache, key, &self.store)
            .map(|cached| cached.plugins.clone())
    }

    fn loaded_plugins_cache_generation(&self) -> u64 {
        match self.loaded_plugins_cache.lock() {
            Ok(cache) => cache.generation,
            Err(err) => err.into_inner().generation,
        }
    }

    fn cache_loaded_plugins_if_current(
        &self,
        generation: u64,
        (key, scan): PluginLookup,
        plugins: Vec<LoadedPlugin>,
        plugin_skill_snapshots: SkillRootSnapshots<PluginSkillRoot>,
    ) {
        let mut cache = match self.loaded_plugins_cache.lock() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if cache.generation != generation {
            return;
        }
        cache.entries.retain(|entry| entry.key != key);
        let id = Arc::new(());
        record_scan(&scan, &id);
        cache.entries.push_front(Arc::new(LoadedPluginsCacheEntry {
            id,
            key,
            plugins,
            plugin_skill_snapshots,
        }));
        let evicted = cache.entries.len() > LOADED_PLUGINS_CACHE_CAPACITY;
        cache.entries.truncate(LOADED_PLUGINS_CACHE_CAPACITY);
        drop(cache);
        if evicted {
            loaded_cache_metrics::record_event("capacity_eviction");
        }
    }

    /// Applies plugin exclusions and canonical ownership from the current account's installed cache.
    /// A canonical owner's bundle need not be installed on this host.
    pub fn connector_snapshot(
        &self,
        sources: impl IntoIterator<Item = PluginConnectorSource>,
        disabled_plugin_ids: &[String],
    ) -> ConnectorSnapshot {
        let mut canonical_app_ids = HashSet::new();
        if !disabled_plugin_ids.is_empty() {
            let cache = match self.remote_installed_plugins_cache.read() {
                Ok(cache) => cache,
                Err(err) => err.into_inner(),
            };
            if self.remote_installed_plugins_cache_matches_current_auth(&cache) {
                canonical_app_ids = cache
                    .plugins
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|plugin| {
                        let app_id = plugin.canonical_app_id.as_ref()?;
                        let plugin_id =
                            PluginId::new(plugin.name.clone(), plugin.marketplace_name.clone())
                                .ok()?;
                        disabled_plugin_ids
                            .contains(&plugin_id.as_key())
                            .then(|| app_id.clone())
                    })
                    .collect();
            }
        }
        ConnectorSnapshot::from_plugin_sources(sources, disabled_plugin_ids, canonical_app_ids)
    }

    fn remote_installed_plugin_configs(&self) -> HashMap<String, PluginConfig> {
        let cache = match self.remote_installed_plugins_cache.read() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if !self.remote_installed_plugins_cache_matches_current_auth(&cache) {
            return HashMap::new();
        }
        let Some(plugins) = cache.plugins.as_ref() else {
            return HashMap::new();
        };

        remote_installed_plugins_to_config(plugins, &self.store)
    }

    fn remote_installed_plugins_snapshot(&self) -> RemoteInstalledPluginsSnapshot {
        let cache = match self.remote_installed_plugins_cache.read() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if !self.remote_installed_plugins_cache_matches_current_auth(&cache) {
            return RemoteInstalledPluginsSnapshot::default();
        }
        let Some(plugins) = cache.plugins.as_ref() else {
            return RemoteInstalledPluginsSnapshot::default();
        };

        RemoteInstalledPluginsSnapshot {
            configs: remote_installed_plugins_to_config(plugins, &self.store),
            remote_plugin_id_resolver: RemotePluginIdResolver::new(plugins),
        }
    }

    fn remote_plugin_id_for(&self, plugin_id: &PluginId) -> Option<String> {
        let cache = match self.remote_installed_plugins_cache.read() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if self.remote_installed_plugins_cache_matches_current_auth(&cache)
            && let Some(plugins) = cache.plugins.as_ref()
        {
            return plugins.iter().find_map(|plugin| {
                (plugin.name == plugin_id.plugin_name
                    && plugin.marketplace_name == plugin_id.marketplace_name)
                    .then(|| plugin.id.clone())
            });
        }
        drop(cache);

        RemotePluginScope::from_marketplace_name(&plugin_id.marketplace_name)?;
        let installation = self.store.active_plugin_installation(plugin_id)?;
        persisted_remote_plugin_id_for_installation(&installation)
    }

    fn remote_installed_plugins_cache_matches_current_auth(
        &self,
        cache: &RemoteInstalledPluginsCache,
    ) -> bool {
        let auth = self.auth_manager.auth_cached();
        cache.auth_identity.as_ref()
            == Some(&RemoteInstalledPluginsAuthIdentity::from_auth(
                auth.as_ref(),
            ))
    }

    fn remote_installed_plugins_auth_is_current(
        &self,
        auth_identity: &RemoteInstalledPluginsAuthIdentity,
    ) -> bool {
        let auth = self.auth_manager.auth_cached();
        RemoteInstalledPluginsAuthIdentity::from_auth(auth.as_ref()) == *auth_identity
    }

    pub async fn telemetry_metadata_for_installed_plugin(
        &self,
        plugin_id: &PluginId,
    ) -> PluginTelemetryMetadata {
        let mut metadata = self.telemetry_metadata_for_plugin_id(plugin_id);
        metadata.capability_summary = match self.store.active_plugin_root(plugin_id) {
            Some(plugin_root) => {
                plugin_capability_summary_from_root(
                    plugin_id,
                    &plugin_root,
                    self.skill_root_loader.as_ref(),
                    &self.store.manifest_cache,
                )
                .await
            }
            None => None,
        };
        metadata
    }

    pub async fn telemetry_metadata_for_installed_plugin_with_remote_id(
        &self,
        plugin_id: &PluginId,
        remote_plugin_id: &str,
    ) -> PluginTelemetryMetadata {
        let mut metadata =
            self.telemetry_metadata_for_plugin_id_with_remote_id(plugin_id, remote_plugin_id);
        metadata.capability_summary = match self.store.active_plugin_root(plugin_id) {
            Some(plugin_root) => {
                plugin_capability_summary_from_root(
                    plugin_id,
                    &plugin_root,
                    self.skill_root_loader.as_ref(),
                    &self.store.manifest_cache,
                )
                .await
            }
            None => None,
        };
        metadata
    }

    pub fn telemetry_metadata_for_plugin_id(
        &self,
        plugin_id: &PluginId,
    ) -> PluginTelemetryMetadata {
        PluginTelemetryMetadata {
            plugin_id: Some(plugin_id.clone()),
            remote_plugin_id: self.remote_plugin_id_for(plugin_id),
            capability_summary: None,
        }
    }

    pub fn telemetry_metadata_for_plugin_id_with_remote_id(
        &self,
        plugin_id: &PluginId,
        remote_plugin_id: &str,
    ) -> PluginTelemetryMetadata {
        PluginTelemetryMetadata {
            remote_plugin_id: Some(remote_plugin_id.to_string()),
            ..self.telemetry_metadata_for_plugin_id(plugin_id)
        }
    }

    pub fn telemetry_metadata_for_capability_summary(
        &self,
        summary: &PluginCapabilitySummary,
    ) -> Option<PluginTelemetryMetadata> {
        let plugin_id = PluginId::parse(&summary.config_name).ok()?;
        Some(PluginTelemetryMetadata {
            remote_plugin_id: self.remote_plugin_id_for(&plugin_id),
            plugin_id: Some(plugin_id),
            capability_summary: Some(summary.clone()),
        })
    }

    pub fn build_remote_installed_plugin_marketplaces_from_cache(
        &self,
        visible_marketplaces: &[&str],
    ) -> Option<Vec<crate::remote::RemoteMarketplace>> {
        self.build_remote_installed_plugin_marketplaces_from_cache_with_display_assets(
            visible_marketplaces,
            InstalledPluginDisplayAssets::Include,
        )
    }

    /// A runtime snapshot cannot satisfy a caller that requires display enrichment.
    pub fn build_remote_installed_plugin_marketplaces_from_cache_with_display_assets(
        &self,
        visible_marketplaces: &[&str],
        display_assets: InstalledPluginDisplayAssets,
    ) -> Option<Vec<crate::remote::RemoteMarketplace>> {
        let auth = self.auth_manager.auth_cached();
        self.build_remote_installed_plugin_marketplaces_from_cache_for_auth(
            auth.as_ref(),
            visible_marketplaces,
            display_assets,
        )
    }

    fn build_remote_installed_plugin_marketplaces_from_cache_for_auth(
        &self,
        auth: Option<&CodexAuth>,
        visible_marketplaces: &[&str],
        display_assets: InstalledPluginDisplayAssets,
    ) -> Option<Vec<crate::remote::RemoteMarketplace>> {
        let cache = match self.remote_installed_plugins_cache.read() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if cache.auth_identity.as_ref()
            != Some(&RemoteInstalledPluginsAuthIdentity::from_auth(auth))
        {
            return None;
        }
        if display_assets == InstalledPluginDisplayAssets::Include
            && cache.display_assets == InstalledPluginDisplayAssets::Skip
        {
            return None;
        }
        let plugins = cache.plugins.as_ref()?;
        Some(
            crate::remote::group_remote_installed_plugins_by_marketplaces(
                plugins,
                visible_marketplaces,
            ),
        )
    }

    pub fn cached_global_remote_discoverable_plugins_for_config(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
    ) -> Vec<crate::remote::RemoteDiscoverablePlugin> {
        if !config.plugins_enabled || !config.remote_plugin_enabled {
            return Vec::new();
        }
        let Some(auth) = auth.filter(|auth| auth.uses_codex_backend()) else {
            return Vec::new();
        };
        let Some(account_id) = auth.get_account_id() else {
            return Vec::new();
        };
        if account_id.is_empty() {
            return Vec::new();
        }

        crate::remote::cached_global_remote_discoverable_plugins(
            self.codex_home.as_path(),
            &self.remote_plugin_service_config(config),
            auth,
        )
    }

    pub async fn build_and_cache_remote_installed_plugin_marketplaces(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
        visible_marketplaces: &[&str],
        on_effective_plugins_changed: Option<EffectivePluginsChangedCallback>,
    ) -> Result<Vec<crate::remote::RemoteMarketplace>, RemotePluginCatalogError> {
        self.build_and_cache_remote_installed_plugin_marketplaces_with_display_assets(
            config,
            auth,
            visible_marketplaces,
            on_effective_plugins_changed,
            InstalledPluginDisplayAssets::Include,
        )
        .await
    }

    /// Fetch installed runtime metadata without optional display enrichment.
    pub async fn build_and_cache_remote_installed_plugin_marketplaces_with_display_assets(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
        visible_marketplaces: &[&str],
        on_effective_plugins_changed: Option<EffectivePluginsChangedCallback>,
        display_assets: InstalledPluginDisplayAssets,
    ) -> Result<Vec<crate::remote::RemoteMarketplace>, RemotePluginCatalogError> {
        let generation = self
            .prepare_remote_installed_plugins_cache_generation(auth)
            .ok_or(RemotePluginCatalogError::AuthRequired)?;
        let plugins = crate::remote::fetch_remote_installed_plugins_with_display_assets(
            &self.remote_plugin_service_config(config),
            auth,
            display_assets,
        )
        .await?;
        let marketplaces = crate::remote::group_remote_installed_plugins_by_marketplaces(
            &plugins,
            visible_marketplaces,
        );
        let Some(_) = self.write_remote_installed_plugins_cache_snapshot(
            generation,
            plugins,
            auth,
            Some(&config.chatgpt_base_url),
            RemoteInstalledPluginsCachePublication::Refresh(display_assets),
        ) else {
            let auth_identity = RemoteInstalledPluginsAuthIdentity::from_auth(auth);
            if !self.remote_installed_plugins_auth_is_current(&auth_identity) {
                return Err(RemotePluginCatalogError::AuthRequired);
            }
            return Ok(self
                .build_remote_installed_plugin_marketplaces_from_cache_for_auth(
                    auth,
                    visible_marketplaces,
                    display_assets,
                )
                .unwrap_or(marketplaces));
        };
        if let Some(on_effective_plugins_changed) = on_effective_plugins_changed
            && let Some(change_id) = self.take_pending_runtime_change()
        {
            on_effective_plugins_changed(EffectivePluginsChange {
                metadata_change_id: Some(change_id),
                ..Default::default()
            });
        }
        Ok(self
            .build_remote_installed_plugin_marketplaces_from_cache_for_auth(
                auth,
                visible_marketplaces,
                display_assets,
            )
            .unwrap_or(marketplaces))
    }

    fn prepare_remote_installed_plugins_cache_generation(
        &self,
        auth: Option<&CodexAuth>,
    ) -> Option<u64> {
        let auth_identity = RemoteInstalledPluginsAuthIdentity::from_auth(auth);
        if !self.remote_installed_plugins_auth_is_current(&auth_identity) {
            return None;
        }
        let mut cache = match self.remote_installed_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        let cache_changed = if cache.auth_identity.as_ref() != Some(&auth_identity) {
            cache.generation = cache.generation.wrapping_add(1);
            cache.auth_identity = Some(auth_identity);
            cache.snapshot_scope = None;
            cache.reconciliation = ReconciliationState::Idle;
            cache.pending_runtime_change = None;
            cache.plugins.take().is_some()
        } else {
            false
        };
        let generation = cache.generation;
        drop(cache);
        if cache_changed {
            self.clear_loaded_plugins_cache();
        }
        Some(generation)
    }

    fn begin_remote_installed_plugins_reconcile(&self, auth: Option<&CodexAuth>) -> Option<u64> {
        let generation = self.prepare_remote_installed_plugins_cache_generation(auth)?;
        let auth_identity = RemoteInstalledPluginsAuthIdentity::from_auth(auth);
        let mut cache = match self.remote_installed_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if cache.generation != generation || cache.auth_identity.as_ref() != Some(&auth_identity) {
            return None;
        }
        cache.generation = cache.generation.wrapping_add(1);
        cache.reconciliation = if cache.reconciliation.requires_retry() {
            ReconciliationState::Retrying
        } else {
            ReconciliationState::Running
        };
        Some(cache.generation)
    }

    fn abandon_remote_installed_plugins_reconcile(&self, generation: u64, require_refresh: bool) {
        let mut cache = match self.remote_installed_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if cache.generation != generation || !cache.reconciliation.is_running() {
            return;
        }
        cache.reconciliation = if require_refresh || cache.reconciliation.requires_retry() {
            ReconciliationState::RetryRequired
        } else {
            ReconciliationState::Idle
        };
        cache.generation = cache.generation.wrapping_add(1);
        drop(cache);
        if require_refresh {
            self.clear_loaded_plugins_cache();
        }
    }

    fn remote_installed_plugins_cache_generation_if_current(
        &self,
        auth: Option<&CodexAuth>,
    ) -> Option<u64> {
        let auth_identity = RemoteInstalledPluginsAuthIdentity::from_auth(auth);
        if !self.remote_installed_plugins_auth_is_current(&auth_identity) {
            return None;
        }
        let cache = match self.remote_installed_plugins_cache.read() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        (cache.auth_identity.as_ref() == Some(&auth_identity)).then_some(cache.generation)
    }

    fn active_remote_plugin_bundle(
        &self,
        id: &PluginId,
    ) -> Option<crate::remote::ActiveRemotePluginBundle> {
        let installation = self.store.active_plugin_installation(id)?;
        Some(crate::remote::ActiveRemotePluginBundle {
            directory_version: installation
                .root
                .as_path()
                .file_name()?
                .to_str()?
                .to_owned(),
            remote_plugin_id: installation.persisted_remote_plugin_id().ok().flatten(),
        })
    }

    fn write_remote_installed_plugins_cache_snapshot(
        &self,
        generation: u64,
        mut plugins: Vec<RemoteInstalledPlugin>,
        auth: Option<&CodexAuth>,
        chatgpt_base_url: Option<&str>,
        publication: RemoteInstalledPluginsCachePublication,
    ) -> Option<InstalledPluginCacheUpdate> {
        let auth_identity = RemoteInstalledPluginsAuthIdentity::from_auth(auth);
        if !self.remote_installed_plugins_auth_is_current(&auth_identity) {
            return None;
        }
        let mut cache = match self.remote_installed_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if cache.generation != generation
            || cache
                .auth_identity
                .as_ref()
                .is_some_and(|current| current != &auth_identity)
        {
            return None;
        }
        let is_reconcile = matches!(
            publication,
            RemoteInstalledPluginsCachePublication::Reconcile
        );
        if !is_reconcile && cache.reconciliation.is_running() {
            return None;
        }
        if cache.auth_identity.is_none() {
            cache.auth_identity = Some(auth_identity);
        }
        let needs_effective_plugins_refresh = is_reconcile && cache.reconciliation.requires_retry();
        if is_reconcile {
            cache.reconciliation = ReconciliationState::Idle;
            cache.generation = cache.generation.wrapping_add(1);
        }
        cache.display_assets = match publication {
            RemoteInstalledPluginsCachePublication::Refresh(display_assets) => display_assets,
            RemoteInstalledPluginsCachePublication::Reconcile => {
                InstalledPluginDisplayAssets::Include
            }
        };
        for plugin in &mut plugins {
            plugin.active_bundle =
                PluginId::new(plugin.name.clone(), plugin.marketplace_name.clone())
                    .ok()
                    .and_then(|id| self.active_remote_plugin_bundle(&id));
        }
        let previous = cache.plugins.as_deref();
        let payload_changed = previous != Some(plugins.as_slice());
        let snapshot_scope = chatgpt_base_url.map(|url| plugin_service_scope(url, auth));
        let installed_state_changed = snapshot_scope.is_some()
            && (cache.snapshot_scope != snapshot_scope
                || payload_changed
                    && previous.is_none_or(|old| {
                        installed_plugin_recommendation_state(old)
                            != installed_plugin_recommendation_state(&plugins)
                    }));
        let metadata_changed = payload_changed
            && previous.is_none_or(|old| {
                !crate::remote_metadata::installed_plugin_metadata_eq(old, &plugins)
            });
        let changed = needs_effective_plugins_refresh || metadata_changed;
        let metadata_change_id = changed.then(uuid::Uuid::new_v4);
        let initial_snapshot = previous.is_none();
        let changes = if metadata_changed && tracing::enabled!(tracing::Level::INFO) {
            crate::remote_metadata::installed_plugin_metadata_changes(
                previous.unwrap_or_default(),
                &plugins,
            )
        } else {
            Default::default()
        };
        if let Some(change_id) = metadata_change_id {
            cache.pending_runtime_change = Some(change_id);
        }
        if let Some(scope) = &snapshot_scope {
            let mut recommendations = self
                .recommended_plugins_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut installed_ids = None;
            for (key, entry) in recommendations.iter_mut() {
                if &key.scope != scope {
                    continue;
                }
                if initial_snapshot
                    && is_reconcile
                    && entry.initial_reconciliation.get() == Some(&generation)
                {
                    let ids = installed_ids.get_or_insert_with(|| {
                        Arc::new(plugins.iter().map(|plugin| plugin.id.clone()).collect())
                    });
                    let _ = entry.initial_installed_ids.set(Arc::clone(ids));
                } else if installed_state_changed || entry.initial_installed_ids.get().is_some() {
                    // A concurrent uninstall can be absent from both reads. Revalidate
                    // retained catalogs once on the next snapshot, even if unchanged.
                    *entry = entry.for_refresh();
                }
            }
        }
        if payload_changed {
            cache.plugins = Some(plugins);
        }
        cache.snapshot_scope = snapshot_scope;
        drop(cache);
        if let Some(change_id) = metadata_change_id {
            tracing::info!(%change_id, ?changes, initial_snapshot, reconciliation_retry = needs_effective_plugins_refresh, is_reconcile, "installed plugin runtime metadata invalidated");
            self.clear_loaded_plugins_cache();
        }
        Some(InstalledPluginCacheUpdate { metadata_change_id })
    }

    fn take_pending_runtime_change(&self) -> Option<uuid::Uuid> {
        self.remote_installed_plugins_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_runtime_change
            .take()
    }

    #[cfg(test)]
    fn write_remote_installed_plugins_cache(&self, plugins: Vec<RemoteInstalledPlugin>) -> bool {
        let auth = self.auth_manager.auth_cached();
        let generation = self
            .prepare_remote_installed_plugins_cache_generation(auth.as_ref())
            .expect("test cache identity should remain current");
        self.write_remote_installed_plugins_cache_snapshot(
            generation,
            plugins,
            auth.as_ref(),
            /*chatgpt_base_url*/ None,
            RemoteInstalledPluginsCachePublication::Refresh(InstalledPluginDisplayAssets::Include),
        )
        .expect("test cache generation should remain current")
        .metadata_change_id
        .is_some()
    }

    pub fn clear_remote_installed_plugins_cache(&self) -> bool {
        let mut cache = match self.remote_installed_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        cache.generation = cache.generation.wrapping_add(1);
        cache.auth_identity = None;
        cache.snapshot_scope = None;
        cache.reconciliation = ReconciliationState::Idle;
        cache.pending_runtime_change = None;
        if cache.plugins.take().is_none() {
            return false;
        }
        drop(cache);
        self.clear_loaded_plugins_cache();
        true
    }

    fn clear_remote_installed_plugins_cache_if_current(&self, generation: u64) -> Option<bool> {
        let mut cache = match self.remote_installed_plugins_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        if cache.generation != generation {
            return None;
        }
        cache.generation = cache.generation.wrapping_add(1);
        cache.auth_identity = None;
        cache.snapshot_scope = None;
        cache.reconciliation = ReconciliationState::Idle;
        cache.pending_runtime_change = None;
        if cache.plugins.take().is_none() {
            return Some(false);
        }
        drop(cache);
        self.clear_loaded_plugins_cache();
        Some(true)
    }

    pub fn maybe_start_remote_plugin_caches_refresh(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
        on_effective_plugins_changed: Option<EffectivePluginsChangedCallback>,
    ) {
        self.maybe_start_remote_installed_plugins_cache_refresh_with_notify(
            config,
            auth.clone(),
            RemoteInstalledPluginsCacheRefreshNotify::IfCacheChanged,
            on_effective_plugins_changed,
            EffectivePluginsChange::default(),
        );

        if !config.plugin_recommendations_enabled {
            return;
        }

        let manager = Arc::clone(self);
        let config = config.clone();
        tokio::spawn(async move {
            manager
                .recommended_plugins_mode_for_config(&config, auth.as_ref())
                .await;
        });
    }

    fn maybe_start_remote_installed_plugins_cache_refresh_after_mutation(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
        on_effective_plugins_changed: Option<EffectivePluginsChangedCallback>,
    ) {
        self.invalidate_recommendations_for_actors(&config.chatgpt_base_url, auth.iter());
        self.maybe_start_remote_installed_plugins_cache_refresh_with_notify(
            config,
            auth,
            RemoteInstalledPluginsCacheRefreshNotify::AfterSuccessfulRefresh,
            on_effective_plugins_changed,
            EffectivePluginsChange::default(),
        );
    }

    fn maybe_start_remote_installed_plugins_cache_refresh_with_notify(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
        notify: RemoteInstalledPluginsCacheRefreshNotify,
        on_effective_plugins_changed: Option<EffectivePluginsChangedCallback>,
        change: EffectivePluginsChange,
    ) {
        if !config.plugins_enabled {
            return;
        }

        let Some(generation) =
            self.prepare_remote_installed_plugins_cache_generation(auth.as_ref())
        else {
            return;
        };
        self.schedule_remote_installed_plugins_cache_refresh(
            RemoteInstalledPluginsCacheRefreshRequest {
                generation,
                service_config: self.remote_plugin_service_config(config),
                auth,
                notify,
                on_effective_plugins_changed,
                change,
            },
        );
    }

    pub fn maybe_start_remote_installed_plugin_bundle_sync(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
        on_effective_plugins_changed: Option<EffectivePluginsChangedCallback>,
        source: InstalledPluginSyncSource,
    ) {
        if !config.plugins_enabled {
            return;
        }

        let Some(auth) = auth else {
            return;
        };
        let writer = match self.remote_installed_plugin_bundle_sync_gate.try_acquire() {
            Ok(Some(writer)) => writer,
            Ok(None) => return,
            Err(error) => {
                warn!(%error, "could not acquire remote plugin writer");
                return;
            }
        };
        let manager = Arc::clone(self);
        let config = config.clone();
        tokio::spawn(async move {
            let result = manager
                .reconcile_remote_installed_plugins_after_acquiring_gate(
                    &writer,
                    &config,
                    Some(&auth),
                    on_effective_plugins_changed
                        .as_ref()
                        .map(|_| &config.plugins),
                )
                .await;
            match result {
                Ok((outcome, update)) => {
                    tracing::info!(
                        materialized_remote_plugins = ?outcome.materialized_remote_plugins,
                        changed_plugins = ?outcome.changed_plugins,
                        failed_remote_plugin_ids = ?outcome.failed_remote_plugin_ids,
                        failed_materialization_remote_plugin_ids = ?outcome.failed_materialization_remote_plugin_ids,
                        ?source,
                        metadata_change_id = ?update.metadata_change_id,
                        "completed remote installed plugin bundle sync"
                    );
                    if let Some(on_effective_plugins_changed) = on_effective_plugins_changed {
                        let change_id = manager.take_pending_runtime_change();
                        let hook_trust_only =
                            change_id.is_none() && outcome.changed_plugins.is_empty();
                        if !hook_trust_only || !outcome.materialized_remote_plugins.is_empty() {
                            on_effective_plugins_changed(EffectivePluginsChange {
                                metadata_change_id: change_id,
                                hook_trust_only,
                                manual_refresh_pending: false,
                                materialized_remote_plugins: outcome.materialized_remote_plugins,
                            });
                        }
                    }
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        "remote installed plugin bundle sync failed"
                    );
                    manager.maybe_start_remote_installed_plugins_cache_refresh_with_notify(
                        &config,
                        Some(auth),
                        RemoteInstalledPluginsCacheRefreshNotify::IfCacheChanged,
                        on_effective_plugins_changed,
                        EffectivePluginsChange::default(),
                    );
                }
            }
        });
    }

    /// Acquires the cache-root gate shared by full installed-bundle sync, reconciliation, and
    /// direct remote plugin mutations.
    async fn acquire_remote_installed_plugin_sync_guard(
        &self,
    ) -> Result<RemoteCacheWriter, RemoteInstalledPluginBundleSyncError> {
        tokio::time::timeout(
            REMOTE_INSTALLED_PLUGIN_SYNC_WAIT_TIMEOUT,
            self.remote_installed_plugin_bundle_sync_gate.acquire(),
        )
        .await
        .map_err(|_| RemoteInstalledPluginBundleSyncError::LockTimeout)?
        .map_err(RemoteInstalledPluginBundleSyncError::Store)
    }

    /// Synchronizes remote bundles and publishes the same installed-plugin snapshot.
    ///
    /// The shared gate orders this blocking path with background bundle synchronization. A
    /// reconciled publication advances the cache generation so metadata fetches that started
    /// before or during the bundle pass cannot overwrite its snapshot afterward.
    pub async fn reconcile_remote_installed_plugins(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
    ) -> Result<RemoteInstalledPluginBundleSyncOutcome, RemoteInstalledPluginBundleSyncError> {
        self.reconcile_remote_installed_plugins_with_notify(config, auth, /*callback*/ None)
            .await
    }

    /// Synchronize bundles and deliver any pending host runtime invalidation.
    pub async fn reconcile_remote_installed_plugins_with_notify(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
        callback: Option<EffectivePluginsChangedCallback>,
    ) -> Result<RemoteInstalledPluginBundleSyncOutcome, RemoteInstalledPluginBundleSyncError> {
        let writer = self.acquire_remote_installed_plugin_sync_guard().await?;
        let (outcome, _) = self
            .reconcile_remote_installed_plugins_after_acquiring_gate(
                &writer,
                config,
                auth,
                Some(&config.plugins),
            )
            .await?;
        if let Some(callback) = callback
            && let Some(change_id) = self.take_pending_runtime_change()
        {
            callback(EffectivePluginsChange {
                metadata_change_id: Some(change_id),
                ..Default::default()
            });
        }
        Ok(outcome)
    }

    async fn reconcile_remote_installed_plugins_after_acquiring_gate(
        &self,
        writer: &RemoteCacheWriter,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
        hook_config: Option<&PluginsConfigToml>,
    ) -> Result<
        (
            RemoteInstalledPluginBundleSyncOutcome,
            InstalledPluginCacheUpdate,
        ),
        RemoteInstalledPluginBundleSyncError,
    > {
        let generation = self
            .begin_remote_installed_plugins_reconcile(auth)
            .ok_or(RemoteInstalledPluginBundleSyncError::Superseded)?;
        let mut reconciliation = RemoteInstalledPluginsReconciliationGuard {
            manager: self,
            generation,
            committed: false,
        };
        let previous_enabled = {
            let cache = match self.remote_installed_plugins_cache.read() {
                Ok(cache) => cache,
                Err(err) => err.into_inner(),
            };
            cache.plugins.as_ref().map(|plugins| {
                plugins
                    .iter()
                    .filter_map(|plugin| {
                        PluginId::new(plugin.name.clone(), plugin.marketplace_name.clone())
                            .ok()
                            .map(|plugin_id| (plugin_id, plugin.enabled))
                    })
                    .collect::<HashMap<_, _>>()
            })
        };
        let managed_hooks_only = config
            .config_layer_stack
            .requirements()
            .allow_managed_hooks_only
            .as_ref()
            .is_some_and(|requirement| requirement.value);
        let result = crate::remote::sync_remote_installed_plugin_bundles_once_with_snapshot(
            writer.clone(),
            &self.remote_plugin_service_config(config),
            auth,
            hook_config.filter(|_| !managed_hooks_only),
            previous_enabled.as_ref(),
        )
        .await;
        let result = match result {
            Err(err @ RemoteInstalledPluginBundleSyncError::Catalog(_)) => {
                // Catalog errors precede any bundle mutations, so no recovery refresh is needed.
                self.abandon_remote_installed_plugins_reconcile(
                    generation, /*require_refresh*/ false,
                );
                reconciliation.committed = true;
                return Err(err);
            }
            result => result?,
        };
        let outcome = result.outcome;
        let Some(update) = self.write_remote_installed_plugins_cache_snapshot(
            generation,
            result.installed_plugins,
            auth,
            Some(&config.chatgpt_base_url),
            RemoteInstalledPluginsCachePublication::Reconcile,
        ) else {
            return Err(RemoteInstalledPluginBundleSyncError::Superseded);
        };
        reconciliation.committed = true;
        if update.metadata_change_id.is_none() && !outcome.changed_plugins.is_empty() {
            self.clear_loaded_plugins_cache();
        }
        Ok((outcome, update))
    }

    fn maybe_start_remote_catalog_cache_refresh(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        auth: Option<CodexAuth>,
        scopes: BTreeSet<RemotePluginScope>,
    ) {
        if !config.plugins_enabled || scopes.is_empty() {
            return;
        }

        self.schedule_remote_catalog_cache_refresh(RemoteCatalogCacheRefreshRequest {
            service_config: self.remote_plugin_service_config(config),
            auth,
            scopes,
        });
    }

    pub fn maybe_start_plugin_list_background_tasks(
        self: &Arc<Self>,
        context: &PluginMarketplaceContext,
        auth: Option<CodexAuth>,
        options: PluginListBackgroundTaskOptions,
        on_effective_plugins_changed: Option<EffectivePluginsChangedCallback>,
    ) {
        self.maybe_start_non_curated_cache_refresh(
            context,
            &options.local_marketplaces,
            on_effective_plugins_changed.clone(),
        );
        self.maybe_start_remote_catalog_cache_refresh(
            &context.global_config,
            auth.clone(),
            options.remote_catalog_cache_refresh_scopes,
        );
        self.maybe_start_remote_plugin_caches_refresh(
            &context.global_config,
            auth.clone(),
            on_effective_plugins_changed.clone(),
        );
        self.maybe_start_remote_installed_plugin_bundle_sync(
            &context.global_config,
            auth,
            on_effective_plugins_changed,
            InstalledPluginSyncSource::PluginList,
        );
    }

    fn cached_featured_plugin_ids(&self, cache_key: &PluginServiceCacheKey) -> Option<Vec<String>> {
        {
            let cache = match self.featured_plugin_ids_cache.read() {
                Ok(cache) => cache,
                Err(err) => err.into_inner(),
            };
            let now = Instant::now();
            if let Some(cached) = cache.as_ref()
                && now < cached.expires_at
                && cached.key == *cache_key
            {
                return Some(cached.featured_plugin_ids.clone());
            }
        }

        let mut cache = match self.featured_plugin_ids_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        let now = Instant::now();
        if cache
            .as_ref()
            .is_some_and(|cached| now >= cached.expires_at || cached.key != *cache_key)
        {
            *cache = None;
        }
        None
    }

    fn write_featured_plugin_ids_cache(
        &self,
        cache_key: PluginServiceCacheKey,
        featured_plugin_ids: &[String],
    ) {
        let mut cache = match self.featured_plugin_ids_cache.write() {
            Ok(cache) => cache,
            Err(err) => err.into_inner(),
        };
        *cache = Some(CachedFeaturedPluginIds {
            key: cache_key,
            expires_at: Instant::now() + FEATURED_PLUGIN_IDS_CACHE_TTL,
            featured_plugin_ids: featured_plugin_ids.to_vec(),
        });
    }

    pub async fn featured_plugin_ids_for_config(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
    ) -> Result<Vec<String>, RemotePluginFetchError> {
        if !config.plugins_enabled {
            return Ok(Vec::new());
        }

        let cache_key = plugin_service_cache_key(config, auth);
        if let Some(featured_plugin_ids) = self.cached_featured_plugin_ids(&cache_key) {
            return Ok(featured_plugin_ids);
        }
        let featured_plugin_ids = crate::remote_legacy::fetch_remote_featured_plugin_ids(
            &self.remote_plugin_service_config(config),
            auth,
            self.restriction_product,
        )
        .await?;
        self.write_featured_plugin_ids_cache(cache_key, &featured_plugin_ids);
        Ok(featured_plugin_ids)
    }

    #[instrument(
        level = "trace",
        skip_all,
        fields(
            plugins_enabled = config.plugins_enabled,
            remote_plugin_enabled = config.remote_plugin_enabled
        )
    )]
    pub async fn recommended_plugins_mode_for_config(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
    ) -> RecommendedPluginsMode {
        if !config.plugins_enabled
            || !config.remote_plugin_enabled
            || !auth.is_some_and(CodexAuth::uses_codex_backend)
        {
            return RecommendedPluginsMode::Legacy;
        }

        let cache_key = plugin_service_cache_key(config, auth);
        let mut entry = {
            let mut cache = self
                .recommended_plugins_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = cache.entry(cache_key).or_default();
            // Existing waiters share the failed attempt. The next lookup starts a new one.
            if entry.fetch_result.get().is_some_and(Result::is_err) {
                *entry = entry.for_refresh();
            }
            Arc::clone(entry)
        };

        loop {
            let result = entry
                .fetch_result
                .get_or_init(|| async {
                    // A canceled initializer may have left snapshot markers behind.
                    // Its replacement needs a fresh entry for the new service read.
                    if entry.initial_reconciliation.get().is_some() {
                        return Err(RecommendationFetchError::Superseded);
                    }
                    // Only catalogs requested during the first sync can share its snapshot.
                    {
                        let installed = self
                            .remote_installed_plugins_cache
                            .read()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if installed.plugins.is_none() && installed.reconciliation.is_running() {
                            let _ = entry.initial_reconciliation.set(installed.generation);
                        }
                    }
                    // A waiter can become the initializer after a cancellation. Never
                    // start a request for an entry cleared while that caller was waiting.
                    let key = plugin_service_cache_key(config, auth);
                    if !self
                        .recommended_plugins_cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get(&key)
                        .is_some_and(|current| Arc::ptr_eq(current, &entry))
                    {
                        return Err(RecommendationFetchError::Superseded);
                    }
                    crate::remote::fetch_recommended_plugins(
                        &self.remote_plugin_service_config(config),
                        auth,
                    )
                    .await
                    .map_err(|err| {
                        warn!(
                            sub_error_type = err.sub_error_type(),
                            "failed to load recommended plugins"
                        );
                        RecommendationFetchError::Unavailable
                    })
                })
                .await;
            // Either service read can come first. If they disagree, share a new
            // request started after publication instead of guessing which read was stale.
            match result {
                Ok(RecommendedPluginsMode::Endpoint { plugins })
                    if entry.initial_installed_ids.get().is_some_and(|installed| {
                        plugins
                            .iter()
                            .any(|plugin| installed.contains(&plugin.remote_plugin_id))
                    }) => {}
                Ok(mode) => return mode.clone(),
                Err(RecommendationFetchError::Unavailable) => return entry.fallback_mode(),
                Err(RecommendationFetchError::Superseded) => {}
            }
            let key = plugin_service_cache_key(config, auth);
            let mut cache = self
                .recommended_plugins_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(current) = cache.get_mut(&key) else {
                return entry.fallback_mode();
            };
            if !Arc::ptr_eq(&current.cache_lifetime, &entry.cache_lifetime) {
                return entry.fallback_mode();
            }
            if Arc::ptr_eq(current, &entry) {
                *current = entry.for_refresh();
            }
            entry = Arc::clone(current);
        }
    }

    /// Returns endpoint recommendations eligible for installation in the current client.
    /// `None` selects the legacy discovery workflow.
    #[instrument(level = "trace", skip_all)]
    pub async fn recommended_plugin_candidates_for_config(
        &self,
        input: RecommendedPluginCandidatesInput<'_>,
    ) -> Option<Vec<DiscoverableTool>> {
        let RecommendedPluginsMode::Endpoint { plugins } = self
            .recommended_plugins_mode_for_config(input.plugins_config, input.auth)
            .await
        else {
            return None;
        };
        if plugins.is_empty() {
            return Some(Vec::new());
        }

        let disabled_plugin_ids = input
            .disabled_tools
            .iter()
            .filter(|tool| tool.kind == ToolSuggestDiscoverableType::Plugin)
            .map(|tool| tool.id.as_str())
            .collect::<HashSet<_>>();

        let candidates = plugins
            .into_iter()
            .filter(|plugin| !disabled_plugin_ids.contains(plugin.config_id.as_str()))
            .map(|plugin| {
                DiscoverableTool::from(DiscoverablePluginInfo {
                    id: plugin.config_id,
                    remote_plugin_id: Some(plugin.remote_plugin_id),
                    name: plugin.display_name,
                    description: None,
                    has_skills: false,
                    mcp_server_names: Vec::new(),
                    app_connector_ids: Vec::new(),
                })
            })
            .collect();
        Some(filter_request_plugin_install_discoverable_tools_for_client(
            candidates,
            input.app_server_client_name,
        ))
    }

    pub async fn install_plugin(
        &self,
        config_layer_stack: &ConfigLayerStack,
        request: PluginInstallRequest,
    ) -> Result<PluginInstallOutcome, PluginInstallError> {
        let resolved = self.resolve_installable_plugin(config_layer_stack, &request)?;
        let plugin_id = resolved.plugin_id.clone();
        match self.install_resolved_plugin(resolved).await {
            Ok(outcome) => Ok(outcome),
            Err(err) => {
                self.track_plugin_install_failed(
                    &plugin_id,
                    plugin_install_error_type(&err),
                    err.sub_error_type(),
                    err.to_string(),
                );
                Err(err)
            }
        }
    }

    fn local_marketplace_provider(
        &self,
        path: &AbsolutePathBuf,
    ) -> Result<LocalMarketplaceProvider, MarketplaceError> {
        self.plugin_provider().local_marketplaces().ok_or_else(|| {
            MarketplaceError::MarketplaceNotFound {
                path: path.to_path_buf(),
            }
        })
    }

    fn resolve_installable_plugin(
        &self,
        config_layer_stack: &ConfigLayerStack,
        request: &PluginInstallRequest,
    ) -> Result<ResolvedMarketplacePlugin, PluginInstallError> {
        let provider = self.local_marketplace_provider(&request.marketplace_path)?;
        let resolved = match provider.resolve_installable_plugin(
            &request.marketplace_path,
            &request.plugin_name,
            self.restriction_product,
        ) {
            Ok(resolved) => resolved,
            Err(err) => {
                self.track_plugin_install_resolution_failed(&err);
                return Err(err.into());
            }
        };
        if let Err(message) =
            MarketplacePolicy::from_requirements(config_layer_stack.requirements())
                .validate_install(
                    config_layer_stack,
                    self.codex_home.as_path(),
                    &request.marketplace_path,
                    &resolved.plugin_id.marketplace_name,
                )
        {
            let err = MarketplaceError::InvalidMarketplaceFile {
                path: request.marketplace_path.to_path_buf(),
                message,
            };
            self.track_plugin_install_resolution_failed(&err);
            return Err(err.into());
        }
        Ok(resolved)
    }

    pub async fn install_plugin_with_remote_sync(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
        request: PluginInstallRequest,
    ) -> Result<PluginInstallOutcome, PluginInstallError> {
        let resolved = self.resolve_installable_plugin(&config.config_layer_stack, &request)?;
        let plugin_id = resolved.plugin_id.as_key();
        // This only forwards the backend mutation before the local install flow.
        if let Err(err) = crate::remote_legacy::enable_remote_plugin(
            &self.remote_plugin_service_config(config),
            auth,
            &plugin_id,
        )
        .await
        {
            let err = PluginInstallError::from(err);
            self.track_plugin_install_failed(
                &resolved.plugin_id,
                plugin_install_error_type(&err),
                err.sub_error_type(),
                err.to_string(),
            );
            return Err(err);
        }
        let plugin_id = resolved.plugin_id.clone();
        match self.install_resolved_plugin(resolved).await {
            Ok(outcome) => Ok(outcome),
            Err(err) => {
                self.track_plugin_install_failed(
                    &plugin_id,
                    plugin_install_error_type(&err),
                    err.sub_error_type(),
                    err.to_string(),
                );
                Err(err)
            }
        }
    }

    fn track_plugin_install_resolution_failed(&self, err: &MarketplaceError) {
        let sub_error_type = marketplace_error_sub_error_type(err);
        let plugin_id = match err {
            MarketplaceError::PluginNotFound {
                plugin_name,
                marketplace_name,
            }
            | MarketplaceError::PluginNotAvailable {
                plugin_name,
                marketplace_name,
            } => PluginId::new(plugin_name.clone(), marketplace_name.clone()).ok(),
            MarketplaceError::Io { .. }
            | MarketplaceError::MarketplaceNotFound { .. }
            | MarketplaceError::InvalidMarketplaceFile { .. }
            | MarketplaceError::PluginsDisabled
            | MarketplaceError::InvalidPlugin(_) => None,
        };
        if let Some(plugin_id) = plugin_id {
            self.track_plugin_install_failed(
                &plugin_id,
                marketplace_error_type(err),
                sub_error_type,
                err.to_string(),
            );
        } else {
            tracing::warn!(
                error_type = %marketplace_error_type(err),
                sub_error_type = sub_error_type.as_deref(),
                error = %err,
                "plugin install failed while resolving marketplace plugin"
            );
            self.emit_plugin_install_failed(
                PluginTelemetryMetadata {
                    plugin_id: None,
                    remote_plugin_id: None,
                    capability_summary: None,
                },
                marketplace_error_type(err),
                sub_error_type,
            );
        }
    }

    fn track_plugin_install_failed(
        &self,
        plugin_id: &PluginId,
        error_type: &'static str,
        sub_error_type: Option<String>,
        error_message: String,
    ) {
        tracing::warn!(
            plugin_id = %plugin_id.as_key(),
            error_type = %error_type,
            sub_error_type = sub_error_type.as_deref(),
            error = %error_message,
            "plugin install failed"
        );
        self.emit_plugin_install_failed(
            self.telemetry_metadata_for_plugin_id(plugin_id),
            error_type,
            sub_error_type,
        );
    }

    fn emit_plugin_install_failed(
        &self,
        plugin: PluginTelemetryMetadata,
        error_type: &'static str,
        sub_error_type: Option<String>,
    ) {
        let analytics_events_client = match self.analytics_events_client.read() {
            Ok(client) => client.clone(),
            Err(err) => err.into_inner().clone(),
        };
        if let Some(analytics_events_client) = analytics_events_client {
            analytics_events_client.track_plugin_install_failed(
                plugin.into(),
                self.plugin_install_source,
                error_type.to_string(),
                sub_error_type,
            );
        }
    }

    async fn install_resolved_plugin(
        &self,
        resolved: ResolvedMarketplacePlugin,
    ) -> Result<PluginInstallOutcome, PluginInstallError> {
        let auth_policy = resolved.policy.authentication;
        let plugin_version =
            if is_openai_curated_marketplace_name(&resolved.plugin_id.marketplace_name) {
                let curated_plugin_version = read_curated_plugins_sha(self.codex_home.as_path())
                    .ok_or_else(|| {
                        PluginStoreError::Invalid(
                            "local curated marketplace sha is not available".to_string(),
                        )
                    })?;
                Some(curated_plugin_cache_version(&curated_plugin_version))
            } else {
                None
            };
        let store = self.store.clone();
        let codex_home = self.codex_home.clone();
        let manifest_fallback_contents = resolved
            .manifest_fallback
            .contents_if_has_metadata()
            .map(str::to_string);
        let result: StorePluginInstallResult = tokio::task::spawn_blocking(move || {
            let materialized =
                materialize_marketplace_plugin_source(codex_home.as_path(), &resolved.source)
                    .map_err(PluginStoreError::Invalid)?;
            let source_path = materialized.path;
            match (plugin_version, manifest_fallback_contents.as_deref()) {
                (Some(plugin_version), Some(manifest_contents)) => store
                    .install_with_version_and_fallback_manifest(
                        source_path,
                        resolved.plugin_id,
                        plugin_version,
                        manifest_contents,
                    ),
                (Some(plugin_version), None) => {
                    store.install_with_version(source_path, resolved.plugin_id, plugin_version)
                }
                (None, Some(manifest_contents)) => store.install_with_fallback_manifest(
                    source_path,
                    resolved.plugin_id,
                    manifest_contents,
                ),
                (None, None) => store.install(source_path, resolved.plugin_id),
            }
        })
        .await
        .map_err(PluginInstallError::join)??;

        set_user_plugin_enabled(
            &self.codex_home,
            result.plugin_id.as_key(),
            /*enabled*/ true,
        )
        .await
        .map_err(anyhow::Error::from)?;

        let analytics_events_client = match self.analytics_events_client.read() {
            Ok(client) => client.clone(),
            Err(err) => err.into_inner().clone(),
        };
        if let Some(analytics_events_client) = analytics_events_client {
            analytics_events_client.track_plugin_installed(
                self.telemetry_metadata_for_installed_plugin(&result.plugin_id)
                    .await
                    .into(),
            );
        }

        Ok(PluginInstallOutcome {
            plugin_id: result.plugin_id,
            plugin_version: result.plugin_version,
            installed_path: result.installed_path,
            auth_policy,
        })
    }

    pub async fn uninstall_plugin(&self, plugin_id: String) -> Result<(), PluginUninstallError> {
        let plugin_id = PluginId::parse(&plugin_id)?;
        self.uninstall_plugin_id(plugin_id).await
    }

    pub async fn uninstall_plugin_with_remote_sync(
        &self,
        config: &PluginsConfigInput,
        auth: Option<&CodexAuth>,
        plugin_id: String,
    ) -> Result<(), PluginUninstallError> {
        // TODO: Remove this legacy remote-sync path once remote plugins have
        // their own manager and installed-state API.
        let plugin_id = PluginId::parse(&plugin_id)?;
        let plugin_key = plugin_id.as_key();
        // This only forwards the backend mutation before the local uninstall flow.
        crate::remote_legacy::uninstall_remote_plugin(
            &self.remote_plugin_service_config(config),
            auth,
            &plugin_key,
        )
        .await
        .map_err(PluginUninstallError::from)?;
        self.uninstall_plugin_id(plugin_id).await
    }

    async fn uninstall_plugin_id(&self, plugin_id: PluginId) -> Result<(), PluginUninstallError> {
        let plugin_telemetry = if self.store.active_plugin_root(&plugin_id).is_some() {
            Some(
                self.telemetry_metadata_for_installed_plugin(&plugin_id)
                    .await,
            )
        } else {
            None
        };
        let store = self.store.clone();
        let plugin_id_for_store = plugin_id.clone();
        tokio::task::spawn_blocking(move || store.uninstall(&plugin_id_for_store))
            .await
            .map_err(PluginUninstallError::join)??;

        clear_user_plugin(&self.codex_home, plugin_id.as_key())
            .await
            .map_err(anyhow::Error::from)?;

        let analytics_events_client = match self.analytics_events_client.read() {
            Ok(client) => client.clone(),
            Err(err) => err.into_inner().clone(),
        };
        if let Some(plugin_telemetry) = plugin_telemetry
            && let Some(analytics_events_client) = analytics_events_client
        {
            analytics_events_client.track_plugin_uninstalled(plugin_telemetry);
        }

        Ok(())
    }

    pub fn list_marketplaces_for_context(
        &self,
        context: &PluginMarketplaceContext,
        include_openai_curated: bool,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        if self.plugin_provider().local_marketplaces().is_none() {
            return Ok(ConfiguredMarketplaceListOutcome::default());
        }
        context.list_marketplaces(self, include_openai_curated)
    }

    pub fn list_marketplaces_for_config(
        &self,
        config: &PluginsConfigInput,
        additional_roots: &[AbsolutePathBuf],
        include_openai_curated: bool,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        if !config.plugins_enabled || self.plugin_provider().local_marketplaces().is_none() {
            return Ok(ConfiguredMarketplaceListOutcome::default());
        }

        let plugin_states = self.configured_plugin_states(config);
        self.list_marketplaces_for_config_with_states(
            config,
            additional_roots,
            include_openai_curated,
            &plugin_states,
            /*selection*/ None,
        )
    }

    fn list_marketplaces_for_config_with_states(
        &self,
        config: &PluginsConfigInput,
        additional_roots: &[AbsolutePathBuf],
        include_openai_curated: bool,
        plugin_states: &ConfiguredPluginStates,
        mut selection: Option<&mut MarketplaceSelection>,
    ) -> Result<ConfiguredMarketplaceListOutcome, MarketplaceError> {
        let marketplace_roots =
            self.marketplace_roots(config, additional_roots, include_openai_curated);
        let policy = MarketplacePolicy::from_requirements(config.config_layer_stack.requirements());
        let mut seen_plugin_keys = HashSet::new();
        let (marketplaces, errors) = list_marketplace_manifests(
            &marketplace_roots,
            home_dir().as_deref(),
            |path, manifest| {
                policy
                    .validate_install(
                        &config.config_layer_stack,
                        self.codex_home.as_path(),
                        path,
                        &manifest.name,
                    )
                    .ok()?;
                let (marketplace_name, interface, entries) = manifest.into_entries(path);
                let entries = entries
                    .filter_map(|entry| {
                        // The first valid source claims its ID before product visibility.
                        let key = entry.id.as_key();
                        if !seen_plugin_keys.insert(key.clone())
                            || !self.restriction_product_matches(entry.policy.products.as_deref())
                        {
                            return None;
                        }
                        Some((key, entry))
                    })
                    .collect::<Vec<_>>();
                // A visible entry claims the path even if an earlier project claimed its ID.
                if entries.is_empty()
                    || selection
                        .as_deref_mut()
                        .is_some_and(|s| !s.paths.insert(path.clone()))
                {
                    return None;
                }
                let plugins = entries
                    .into_iter()
                    .filter(|(key, _)| {
                        selection
                            .as_deref_mut()
                            .is_none_or(|s| s.plugin_ids.insert(key.clone()))
                    })
                    .map(|(plugin_key, entry)| {
                        let plugin_id = entry.id.clone();
                        let plugin = MarketplacePlugin::from(
                            entry.load_manifest(&self.store.manifest_cache),
                        );
                        let configured = plugin_states.configured.contains(&plugin_key);
                        let installed_version = configured
                            .then(|| self.store.active_plugin_version(&plugin_id))
                            .flatten();
                        let enabled = plugin_states.enabled.contains(&plugin_key);
                        let mut interface = plugin.interface;
                        let mut local_version = plugin.local_version;
                        let manifest_fallback = plugin.manifest_fallback;
                        if plugin.source.is_install_materialized()
                            && let Some(version) = &installed_version
                            && let Some(manifest) = self
                                .store
                                .manifest_cache
                                .load(self.store.plugin_root(&plugin_id, version).as_path())
                                .map(|loaded| loaded.manifest)
                        {
                            local_version = manifest.version.clone();
                            let marketplace_category = interface
                                .as_ref()
                                .and_then(|interface| interface.category.clone());
                            interface = plugin_interface_with_marketplace_category(
                                manifest.interface,
                                marketplace_category,
                            );
                        }

                        ConfiguredMarketplacePlugin {
                            id: plugin_key,
                            installed: installed_version.is_some(),
                            installed_version,
                            enabled,
                            name: plugin.name,
                            local_version,
                            source: plugin.source,
                            policy: plugin.policy,
                            keywords: plugin.keywords,
                            interface,
                            manifest_fallback,
                        }
                    })
                    .collect::<Vec<_>>();

                (!plugins.is_empty()).then_some(ConfiguredMarketplace {
                    name: marketplace_name,
                    path: path.clone(),
                    interface,
                    plugins,
                })
            },
        );

        Ok(ConfiguredMarketplaceListOutcome {
            marketplaces,
            errors,
        })
    }

    pub fn discover_marketplaces_for_config(
        &self,
        config: &PluginsConfigInput,
        additional_roots: &[AbsolutePathBuf],
    ) -> Result<MarketplaceListOutcome, MarketplaceError> {
        if !config.plugins_enabled || self.plugin_provider().local_marketplaces().is_none() {
            return Ok(MarketplaceListOutcome::default());
        }

        let marketplace_roots = self.marketplace_roots(
            config,
            additional_roots,
            /*include_openai_curated*/ true,
        );
        self.list_marketplaces_with_policy(config, &marketplace_roots)
    }

    pub(crate) async fn tool_suggest_metadata_for_marketplace_plugin(
        &self,
        marketplace_name: &str,
        plugin: &ConfiguredMarketplacePlugin,
        skill_config_rules: &SkillConfigRules,
    ) -> Result<PluginCapabilitySummary, MarketplaceError> {
        let fragment = self
            .tool_suggest_metadata_cache
            .metadata_for_plugin(
                marketplace_name,
                plugin,
                self.restriction_product,
                self.skill_root_loader.as_ref(),
            )
            .await?;
        Ok(fragment.project(skill_config_rules, self.auth_mode()))
    }

    pub async fn read_plugin_for_config(
        &self,
        config: &PluginsConfigInput,
        request: &PluginReadRequest,
    ) -> Result<PluginReadOutcome, MarketplaceError> {
        if !config.plugins_enabled {
            return Err(MarketplaceError::PluginsDisabled);
        }

        let provider = self.local_marketplace_provider(&request.marketplace_path)?;
        let plugin = provider.resolve_plugin(&request.marketplace_path, &request.plugin_name)?;
        MarketplacePolicy::from_requirements(config.config_layer_stack.requirements())
            .validate_install(
                &config.config_layer_stack,
                self.codex_home.as_path(),
                &request.marketplace_path,
                &plugin.plugin_id.marketplace_name,
            )
            .map_err(|message| MarketplaceError::InvalidMarketplaceFile {
                path: request.marketplace_path.to_path_buf(),
                message,
            })?;
        if !self.restriction_product_matches(plugin.policy.products.as_deref()) {
            return Err(MarketplaceError::PluginNotFound {
                plugin_name: plugin.plugin_id.plugin_name,
                marketplace_name: plugin.plugin_id.marketplace_name,
            });
        }

        let marketplace_name = plugin.plugin_id.marketplace_name.clone();
        let plugin_key = plugin.plugin_id.as_key();
        let manifest_fallback = plugin
            .manifest_fallback
            .contents_if_has_metadata()
            .map(|_| plugin.manifest_fallback.clone());
        let plugin_states = self.configured_plugin_states(config);
        let configured = plugin_states.configured.contains(&plugin_key);
        let installed_version = if configured {
            self.store.active_plugin_version(&plugin.plugin_id)
        } else {
            None
        };
        let plugin = self
            .read_plugin_detail(
                config,
                plugin.plugin_id.clone(),
                ConfiguredMarketplacePlugin {
                    id: plugin_key.clone(),
                    name: plugin.plugin_id.plugin_name,
                    local_version: plugin
                        .manifest
                        .as_ref()
                        .and_then(|manifest| manifest.version.clone()),
                    installed: installed_version.is_some(),
                    installed_version,
                    source: plugin.source,
                    policy: plugin.policy,
                    interface: plugin.interface,
                    keywords: plugin
                        .manifest
                        .as_ref()
                        .map(|manifest| manifest.keywords.clone())
                        .unwrap_or_default(),
                    manifest_fallback,
                    enabled: plugin_states.enabled.contains(&plugin_key),
                },
            )
            .await?;

        Ok(PluginReadOutcome {
            marketplace_name,
            marketplace_path: Some(request.marketplace_path.clone()),
            plugin,
        })
    }

    #[instrument(level = "trace", skip_all)]
    pub async fn read_plugin_detail_for_marketplace_plugin(
        &self,
        config: &PluginsConfigInput,
        marketplace_name: &str,
        mut plugin: ConfiguredMarketplacePlugin,
    ) -> Result<PluginDetail, MarketplaceError> {
        if !self.restriction_product_matches(plugin.policy.products.as_deref()) {
            return Err(MarketplaceError::PluginNotFound {
                plugin_name: plugin.name,
                marketplace_name: marketplace_name.to_string(),
            });
        }

        let plugin_id =
            PluginId::new(plugin.name.clone(), marketplace_name.to_string()).map_err(|err| {
                match err {
                    PluginIdError::Invalid(message) => MarketplaceError::InvalidPlugin(message),
                }
            })?;
        // A refresh may have changed the active version since this plugin was listed.
        if plugin.installed_version.is_some() {
            plugin.installed_version = self.store.active_plugin_version(&plugin_id);
        }
        self.read_plugin_detail(config, plugin_id, plugin).await
    }

    async fn read_plugin_detail(
        &self,
        config: &PluginsConfigInput,
        plugin_id: PluginId,
        plugin: ConfiguredMarketplacePlugin,
    ) -> Result<PluginDetail, MarketplaceError> {
        let version = plugin.installed_version;
        let materialized = plugin.source.is_install_materialized();
        if materialized && version.is_none() {
            let description = remote_plugin_install_required_description(&plugin.source);
            return Ok(PluginDetail {
                id: plugin.id,
                name: plugin.name,
                local_version: None,
                description: Some(description),
                source: plugin.source,
                policy: plugin.policy,
                interface: plugin.interface,
                keywords: plugin.keywords,
                installed: false,
                enabled: plugin.enabled,
                skills: Vec::new(),
                disabled_skill_paths: HashSet::new(),
                onboarding_skill: None,
                hooks: Vec::new(),
                apps: Vec::new(),
                app_category_by_id: HashMap::new(),
                mcp_server_names: Vec::new(),
                details_unavailable_reason: Some(
                    PluginDetailsUnavailableReason::InstallRequiredForRemoteSource,
                ),
            });
        }

        let source_path = if materialized && let Some(version) = &version {
            self.store.plugin_root(&plugin_id, version)
        } else {
            let codex_home = self.codex_home.clone();
            let source = plugin.source.clone();
            let materialized = tokio::task::spawn_blocking(move || {
                materialize_marketplace_plugin_source(codex_home.as_path(), &source)
            })
            .await
            .map_err(|err| {
                MarketplaceError::InvalidPlugin(format!(
                    "failed to materialize plugin source: {err}"
                ))
            })?
            .map_err(MarketplaceError::InvalidPlugin)?;
            materialized.path.clone()
        };
        if !source_path.as_path().is_dir() {
            return Err(MarketplaceError::InvalidPlugin(
                "path does not exist or is not a directory".to_string(),
            ));
        }
        let loaded_manifest = load_local_manifest(
            &self.store.manifest_cache,
            source_path.as_path(),
            plugin.manifest_fallback.as_ref(),
        )
        .ok_or_else(|| {
            MarketplaceError::InvalidPlugin("missing or invalid plugin.json".to_string())
        })?;
        let hooks = self.plugin_hook_summaries(&source_path, &plugin_id, &loaded_manifest);
        let manifest_format = loaded_manifest.format;
        let manifest = loaded_manifest.manifest;
        let description = manifest.description.clone();
        let marketplace_category = plugin
            .interface
            .as_ref()
            .and_then(|interface| interface.category.clone());
        let interface = plugin_interface_with_marketplace_category(
            manifest.interface.clone(),
            marketplace_category,
        );
        let plugin_identity = PluginIdentity {
            plugin_id: plugin_id.as_key(),
            remote_plugin_id: self.remote_plugin_id_for(&plugin_id),
        };
        let skill_config_rules = skill_config_rules_from_stack(&config.config_layer_stack);
        let resolved_skills = load_plugin_skill_inventory(
            &source_path,
            &plugin_identity,
            &manifest,
            manifest_format,
            self.restriction_product,
            /*plugin_skill_snapshots*/ None,
            self.skill_root_loader.as_ref(),
        )
        .await
        .resolve(&skill_config_rules);
        let onboarding_skill = manifest.paths.onboarding_skill.as_ref().and_then(|path| {
            let plugin_root = source_path.canonicalize().ok()?;
            let path = path.canonicalize().ok()?;
            if !path.as_path().starts_with(plugin_root.as_path()) {
                return None;
            }
            let path_uri = PathUri::from_abs_path(&path);
            resolved_skills
                .skills
                .iter()
                .any(|skill| skill.path_to_skills_md == path_uri)
                .then_some(path)
        });
        let plugin_data_root = self
            .store
            .plugin_data_root_for_format(&plugin_id, manifest_format);
        let auth_mode = self.auth_mode();
        let mut app_declarations = if plugin_supports_apps(manifest_format, &plugin_id) {
            load_plugin_apps_from_manifest(source_path.as_path(), &manifest.paths).await
        } else {
            Vec::new()
        };
        let mcp_data_root = (manifest_format == PluginManifestFormat::AgentPlugin)
            .then_some(plugin_data_root.as_path());
        let mut mcp_servers = load_plugin_mcp_servers_from_manifest_with_format(
            source_path.as_path(),
            &manifest.paths,
            /*plugin_policy*/ None,
            mcp_data_root,
            manifest_format,
        )
        .await;
        apply_app_mcp_routing_policy(
            &mut app_declarations,
            &mut mcp_servers,
            auth_mode,
            /*plugin_active*/ true,
        );
        let apps = app_connector_ids_from_declarations(&app_declarations);
        let mut seen_app_connector_ids = HashSet::new();
        let mut app_category_by_id = HashMap::new();
        for app in &app_declarations {
            if seen_app_connector_ids.insert(app.connector_id.0.as_str())
                && let Some(category) = &app.category
            {
                app_category_by_id.insert(app.connector_id.0.clone(), category.clone());
            }
        }
        let mut mcp_server_names = mcp_servers.into_keys().collect::<Vec<_>>();
        mcp_server_names.sort_unstable();
        mcp_server_names.dedup();

        Ok(PluginDetail {
            id: plugin.id,
            name: plugin.name,
            installed: version.is_some(),
            local_version: version.or(manifest.version),
            description,
            source: plugin.source,
            policy: plugin.policy,
            interface,
            keywords: manifest.keywords,
            enabled: plugin.enabled,
            skills: resolved_skills.skills,
            disabled_skill_paths: resolved_skills.disabled_skill_paths,
            onboarding_skill,
            hooks,
            apps,
            app_category_by_id,
            mcp_server_names,
            details_unavailable_reason: None,
        })
    }

    /// Starts background tasks and sends marketplace upgrade warnings through the supplied channel.
    pub fn maybe_start_plugin_startup_tasks_for_config(
        self: &Arc<Self>,
        config: &PluginsConfigInput,
        reload_config: ConfigLayerReload,
        on_effective_plugins_changed: Option<EffectivePluginsChangedCallback>,
        upgrade_warnings: mpsc::UnboundedSender<String>,
    ) {
        if config.plugins_enabled {
            self.maybe_start_curated_repo_sync_for_config(
                config,
                on_effective_plugins_changed.clone(),
            );
            let should_spawn_marketplace_auto_upgrade =
                self.plugin_provider().local_marketplaces().is_some() && {
                    let mut state = match self.configured_marketplace_upgrade_state.write() {
                        Ok(state) => state,
                        Err(err) => err.into_inner(),
                    };
                    if state.in_flight {
                        false
                    } else {
                        state.in_flight = true;
                        true
                    }
                };
            if should_spawn_marketplace_auto_upgrade {
                let manager = Arc::clone(self);
                let config = config.clone();
                let on_effective_plugins_changed = on_effective_plugins_changed.clone();
                let runtime = tokio::runtime::Handle::current();
                let task_warnings = upgrade_warnings.clone();
                if let Err(err) = std::thread::Builder::new()
                    .name("plugins-marketplace-auto-upgrade".to_string())
                    .spawn(move || {
                        let outcome = manager.upgrade_configured_marketplaces_for_config_with_mode(
                            &config,
                            /*marketplace_name*/ None,
                            PluginGitMode::Automatic,
                            &reload_config,
                        );
                        match outcome {
                            Ok(outcome) => {
                                if !outcome.upgraded_roots.is_empty()
                                    && let Some(on_effective_plugins_changed) =
                                        on_effective_plugins_changed
                                {
                                    runtime.spawn(async move {
                                        on_effective_plugins_changed(
                                            EffectivePluginsChange::default(),
                                        );
                                    });
                                }
                                for error in outcome.errors {
                                    warn!(
                                        marketplace = error.marketplace_name,
                                        error = %error.message,
                                        "failed to auto-upgrade configured marketplace"
                                    );
                                    let _ = task_warnings.send(format!(
                                        "Codex could not update marketplace `{}`: {}",
                                        error.marketplace_name, error.message
                                    ));
                                }
                            }
                            Err(err) => {
                                warn!("failed to auto-upgrade configured marketplaces: {err}");
                                let _ = task_warnings
                                    .send(format!("Codex could not update marketplaces: {err}"));
                            }
                        }

                        let mut state = match manager.configured_marketplace_upgrade_state.write() {
                            Ok(state) => state,
                            Err(err) => err.into_inner(),
                        };
                        state.in_flight = false;
                    })
                {
                    let mut state = match self.configured_marketplace_upgrade_state.write() {
                        Ok(state) => state,
                        Err(err) => err.into_inner(),
                    };
                    state.in_flight = false;
                    warn!("failed to start configured marketplace auto-upgrade task: {err}");
                    let _ = upgrade_warnings
                        .send(format!("Codex could not start marketplace updates: {err}"));
                }
            }
            let config_for_remote_sync = config.clone();
            let manager = Arc::clone(self);
            tokio::spawn(async move {
                let auth = manager.auth_manager.auth().await;
                manager.maybe_start_remote_installed_plugins_cache_refresh_with_notify(
                    &config_for_remote_sync,
                    auth.clone(),
                    RemoteInstalledPluginsCacheRefreshNotify::IfCacheChanged,
                    on_effective_plugins_changed.clone(),
                    EffectivePluginsChange::default(),
                );
                manager.maybe_start_remote_installed_plugin_bundle_sync(
                    &config_for_remote_sync,
                    auth,
                    on_effective_plugins_changed,
                    InstalledPluginSyncSource::Startup,
                );
            });
        }
    }

    pub fn upgrade_configured_marketplaces_for_config(
        &self,
        config: &PluginsConfigInput,
        marketplace_name: Option<&str>,
        reload_config: &ConfigLayerReload,
    ) -> Result<ConfiguredMarketplaceUpgradeOutcome, String> {
        self.upgrade_configured_marketplaces_for_config_with_mode(
            config,
            marketplace_name,
            PluginGitMode::Manual,
            reload_config,
        )
    }

    /// Carries the initiating Git trust policy through marketplace and plugin refreshes.
    fn upgrade_configured_marketplaces_for_config_with_mode(
        &self,
        config: &PluginsConfigInput,
        marketplace_name: Option<&str>,
        mode: PluginGitMode,
        reload_config: &ConfigLayerReload,
    ) -> Result<ConfiguredMarketplaceUpgradeOutcome, String> {
        let provider = self
            .plugin_provider()
            .local_marketplaces()
            .ok_or_else(|| "local marketplace upgrades are unavailable".to_string())?;
        let mut outcome = upgrade_configured_git_marketplaces_with_mode(
            self.codex_home.as_path(),
            &config.config_layer_stack,
            marketplace_name,
            mode,
            reload_config,
        );
        if let Some(marketplace_name) = marketplace_name
            && outcome.selected_marketplaces.is_empty()
        {
            return Err(format!(
                "marketplace `{marketplace_name}` is not configured as a Git marketplace"
            ));
        }
        if !outcome.upgraded_roots.is_empty() {
            let configured_plugins = configured_plugins_from_stack(
                &config.config_layer_stack,
                self.codex_home.as_path(),
            );
            match refresh_non_curated_plugin_cache_with_mode(
                provider,
                self.codex_home.as_path(),
                &outcome.upgraded_roots,
                configured_plugins.keys().map(String::as_str),
                NonCuratedCacheRefreshMode::ForceReinstall,
                mode,
            ) {
                Ok(refresh_outcome) => {
                    self.clear_caches_after_marketplace_source_refresh(
                        refresh_outcome.cache_refreshed,
                        /*on_effective_plugins_changed*/ None,
                    );
                    outcome
                        .errors
                        .extend(refresh_outcome.errors.into_iter().map(|error| {
                            ConfiguredMarketplaceUpgradeError {
                                marketplace_name: error.marketplace_name,
                                message: error.message,
                            }
                        }));
                }
                Err(err) => {
                    self.clear_cache();
                    outcome.errors.push(ConfiguredMarketplaceUpgradeError {
                        marketplace_name: marketplace_name
                            .unwrap_or("all configured marketplaces")
                            .to_string(),
                        message: format!(
                            "failed to refresh installed plugin cache after marketplace upgrade: {err}"
                        ),
                    });
                }
            }
        }
        Ok(outcome)
    }

    fn maybe_start_non_curated_cache_refresh(
        self: &Arc<Self>,
        context: &PluginMarketplaceContext,
        marketplaces: &[ConfiguredMarketplace],
        notify: Option<EffectivePluginsChangedCallback>,
    ) {
        if let Some(request) = context.non_curated_cache_refresh_request(
            self,
            marketplaces,
            NonCuratedCacheRefreshMode::IfVersionChanged,
            PluginGitMode::Automatic,
        ) {
            self.schedule_non_curated_plugin_cache_refresh(request, notify);
        }
    }

    /// Runs an explicitly requested refresh using the caller's normal Git configuration.
    pub async fn refresh_non_curated_plugin_cache_for_context(
        self: &Arc<Self>,
        context: &PluginMarketplaceContext,
    ) -> bool {
        if self.plugin_provider().local_marketplaces().is_none() {
            return false;
        }
        let Ok(_refresh_permit) = self.non_curated_cache_refresh_lock.acquire().await else {
            return false;
        };
        // Only manual requests subscribe. Register and unregister under the worker's
        // completion lock so exactly one caller takes responsibility for runtime updates.
        let updates = &self.non_curated_cache_refresh_completion;
        let (mut completion, changed_sequence) = {
            let before = updates.borrow();
            (updates.subscribe(), before.changed_sequence)
        };
        let marketplaces =
            match context.list_marketplaces(self, /*include_openai_curated*/ false) {
                Ok(outcome) => outcome.marketplaces,
                Err(err) => {
                    warn!("failed to prepare non-curated plugin cache refresh: {err}");
                    Vec::new()
                }
            };
        if let Some(request) = context.non_curated_cache_refresh_request(
            self,
            &marketplaces,
            NonCuratedCacheRefreshMode::IfVersionChanged,
            PluginGitMode::Manual,
        ) {
            self.schedule_non_curated_plugin_cache_refresh(request, /*notify*/ None);
        }

        loop {
            let in_flight = match self.non_curated_cache_refresh_state.read() {
                Ok(state) => state.in_flight,
                Err(err) => err.into_inner().in_flight,
            };
            if !in_flight {
                let after = updates.borrow();
                drop(completion);
                return after.changed_sequence != changed_sequence;
            }
            if completion.changed().await.is_err() {
                return false;
            }
        }
    }

    fn schedule_remote_installed_plugins_cache_refresh(
        self: &Arc<Self>,
        mut request: RemoteInstalledPluginsCacheRefreshRequest,
    ) {
        if self.remote_installed_plugins_cache_generation_if_current(request.auth.as_ref())
            != Some(request.generation)
        {
            return;
        }
        let should_spawn = {
            let mut state = match self.remote_installed_plugins_cache_refresh_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            if self.remote_installed_plugins_cache_generation_if_current(request.auth.as_ref())
                != Some(request.generation)
            {
                return;
            }
            if let Some(existing_request) = state.requested.as_ref()
                && existing_request.generation == request.generation
            {
                if matches!(
                    existing_request.notify,
                    RemoteInstalledPluginsCacheRefreshNotify::AfterSuccessfulRefresh
                ) {
                    request.notify =
                        RemoteInstalledPluginsCacheRefreshNotify::AfterSuccessfulRefresh;
                }
                if !existing_request
                    .change
                    .materialized_remote_plugins
                    .is_empty()
                    && let Some(existing_callback) =
                        existing_request.on_effective_plugins_changed.as_ref()
                {
                    request.on_effective_plugins_changed = Some(Arc::clone(existing_callback));
                } else if request.on_effective_plugins_changed.is_none() {
                    request.on_effective_plugins_changed =
                        existing_request.on_effective_plugins_changed.clone();
                }
                for materialization in &existing_request.change.materialized_remote_plugins {
                    if !request
                        .change
                        .materialized_remote_plugins
                        .iter()
                        .any(|pending| pending.plugin_id == materialization.plugin_id)
                    {
                        request
                            .change
                            .materialized_remote_plugins
                            .push(materialization.clone());
                    }
                }
                request
                    .change
                    .materialized_remote_plugins
                    .sort_by_key(|materialization| materialization.plugin_id.as_key());
            }
            state.requested = Some(request);
            if state.in_flight {
                false
            } else {
                state.in_flight = true;
                true
            }
        };
        if !should_spawn {
            return;
        }

        let manager = Arc::clone(self);
        tokio::spawn(async move {
            manager
                .run_remote_installed_plugins_cache_refresh_loop()
                .await;
        });
    }

    fn schedule_remote_catalog_cache_refresh(
        self: &Arc<Self>,
        request: RemoteCatalogCacheRefreshRequest,
    ) {
        let should_spawn = {
            let mut state = match self.remote_catalog_cache_refresh_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            if let Some(pending) = state
                .requests
                .iter_mut()
                .find(|pending| pending.has_same_cache_identity(&request))
            {
                pending.scopes.extend(request.scopes);
                pending.auth = request.auth;
            } else {
                state.requests.push_back(request);
            }
            if state.in_flight {
                false
            } else {
                state.in_flight = true;
                true
            }
        };
        if !should_spawn {
            return;
        }

        let manager = Arc::clone(self);
        tokio::spawn(async move {
            manager.run_remote_catalog_cache_refresh_loop().await;
        });
    }

    fn schedule_non_curated_plugin_cache_refresh(
        self: &Arc<Self>,
        mut request: NonCuratedCacheRefreshRequest,
        notify: Option<EffectivePluginsChangedCallback>,
    ) {
        let should_spawn = {
            let mut state = match self.non_curated_cache_refresh_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            if request.mode == NonCuratedCacheRefreshMode::IfVersionChanged
                && state.last_refreshed.as_ref().is_some_and(|last_refreshed| {
                    request.configured_plugin_sources.iter().any(|source| {
                        last_refreshed
                            .configured_plugin_sources
                            .iter()
                            .any(|previous_source| {
                                previous_source.plugin_key == source.plugin_key
                                    && previous_source.local_version == source.local_version
                                    && (previous_source.marketplace_path != source.marketplace_path
                                        || previous_source.source != source.source)
                            })
                    })
                })
            {
                request.mode = NonCuratedCacheRefreshMode::ForceReinstall;
            }
            if request.mode == NonCuratedCacheRefreshMode::IfVersionChanged
                && state
                    .pending_configured_plugins_refresh
                    .as_ref()
                    .is_some_and(|requested| {
                        requested.mode == NonCuratedCacheRefreshMode::ForceReinstall
                            && requested.roots == request.roots
                    })
            {
                request.mode = NonCuratedCacheRefreshMode::ForceReinstall;
            }
            if !state.in_flight
                && request.mode == NonCuratedCacheRefreshMode::IfVersionChanged
                && state
                    .last_refreshed
                    .as_ref()
                    .is_some_and(|last| last.covers_sources_for(&request))
            {
                return;
            }
            if let Some(notify) = notify {
                state.pending_notification = Some(plugin_change_callback_for_worker(notify));
            }
            if state
                .pending_configured_plugins_refresh
                .as_ref()
                .is_some_and(|pending| {
                    pending.mode == request.mode && pending.covers_sources_for(&request)
                })
            {
                return;
            }
            state.pending_configured_plugins_refresh = Some(request);
            if state.in_flight {
                false
            } else {
                state.in_flight = true;
                true
            }
        };
        if !should_spawn {
            return;
        }

        let manager = Arc::clone(self);
        if let Err(err) = std::thread::Builder::new()
            .name("plugins-non-curated-cache-refresh".to_string())
            .spawn(move || manager.run_non_curated_plugin_cache_refresh_loop())
        {
            let mut state = match self.non_curated_cache_refresh_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            state.in_flight = false;
            state.pending_configured_plugins_refresh = None;
            state.pending_notification = None;
            self.non_curated_cache_refresh_completion
                .send_modify(|completion| {
                    completion.sequence = completion.sequence.wrapping_add(1);
                });
            warn!("failed to start non-curated plugin cache refresh task: {err}");
        }
    }

    fn start_curated_repo_sync(
        self: &Arc<Self>,
        http_client_factory: HttpClientFactory,
        on_effective_plugins_changed: Option<EffectivePluginsChangedCallback>,
    ) {
        if CURATED_REPO_SYNC_STARTED.swap(true, Ordering::SeqCst) {
            return;
        }
        let on_effective_plugins_changed =
            on_effective_plugins_changed.map(plugin_change_callback_for_worker);
        let manager = Arc::clone(self);
        let codex_home = self.codex_home.clone();
        if let Err(err) = std::thread::Builder::new()
            .name("plugins-curated-repo-sync".to_string())
            .spawn(move || {
                match sync_openai_plugins_repo(codex_home.as_path(), http_client_factory) {
                    Ok(curated_plugin_version) => {
                        let configured_curated_plugin_ids =
                            configured_curated_plugin_ids_from_codex_home(codex_home.as_path());
                        match refresh_curated_plugin_cache(
                            codex_home.as_path(),
                            &curated_plugin_version,
                            &configured_curated_plugin_ids,
                        ) {
                            Ok(cache_refreshed) => {
                                manager.clear_caches_after_marketplace_source_refresh(
                                    cache_refreshed,
                                    on_effective_plugins_changed.as_ref(),
                                );
                            }
                            Err(err) => {
                                manager.clear_cache();
                                CURATED_REPO_SYNC_STARTED.store(false, Ordering::SeqCst);
                                warn!("failed to refresh curated plugin cache after sync: {err}");
                            }
                        }
                    }
                    Err(err) => {
                        CURATED_REPO_SYNC_STARTED.store(false, Ordering::SeqCst);
                        warn!("failed to sync curated plugins repo: {err}");
                    }
                }
            })
        {
            CURATED_REPO_SYNC_STARTED.store(false, Ordering::SeqCst);
            warn!("failed to start curated plugins repo sync task: {err}");
        }
    }

    async fn run_remote_installed_plugins_cache_refresh_loop(self: Arc<Self>) {
        loop {
            let request = {
                let mut state = match self.remote_installed_plugins_cache_refresh_state.write() {
                    Ok(state) => state,
                    Err(err) => err.into_inner(),
                };
                match state.requested.take() {
                    Some(request) => request,
                    None => {
                        state.in_flight = false;
                        return;
                    }
                }
            };

            let plugins = crate::remote::fetch_remote_installed_plugins(
                &request.service_config,
                request.auth.as_ref(),
            )
            .await;
            match plugins {
                Ok(plugins) => {
                    let Some(_) = self.write_remote_installed_plugins_cache_snapshot(
                        request.generation,
                        plugins,
                        request.auth.as_ref(),
                        Some(&request.service_config.chatgpt_base_url),
                        RemoteInstalledPluginsCachePublication::Refresh(
                            InstalledPluginDisplayAssets::Include,
                        ),
                    ) else {
                        continue;
                    };
                    if let Some(on_effective_plugins_changed) = request.on_effective_plugins_changed
                    {
                        let change_id = self.take_pending_runtime_change();
                        if change_id.is_some()
                            || !request.change.materialized_remote_plugins.is_empty()
                            || matches!(
                                request.notify,
                                RemoteInstalledPluginsCacheRefreshNotify::AfterSuccessfulRefresh
                            )
                        {
                            let mut change = request.change;
                            change.metadata_change_id = change_id;
                            on_effective_plugins_changed(change);
                        }
                    }
                }
                Err(
                    RemotePluginCatalogError::AuthRequired
                    | RemotePluginCatalogError::UnsupportedAuthMode,
                ) => {
                    let Some(changed) =
                        self.clear_remote_installed_plugins_cache_if_current(request.generation)
                    else {
                        continue;
                    };
                    if changed
                        && let Some(on_effective_plugins_changed) =
                            request.on_effective_plugins_changed
                    {
                        on_effective_plugins_changed(EffectivePluginsChange::default());
                    }
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        materialized_remote_plugin_count = request
                            .change
                            .materialized_remote_plugins
                            .len(),
                        "failed to refresh remote installed plugins cache"
                    );
                }
            }
        }
    }

    async fn run_remote_catalog_cache_refresh_loop(self: Arc<Self>) {
        loop {
            let request = {
                let mut state = match self.remote_catalog_cache_refresh_state.write() {
                    Ok(state) => state,
                    Err(err) => err.into_inner(),
                };
                match state.requests.pop_front() {
                    Some(request) => request,
                    None => {
                        state.in_flight = false;
                        return;
                    }
                }
            };

            for scope in request.scopes {
                if crate::remote::has_fresh_cached_remote_plugin_catalog(
                    self.codex_home.as_path(),
                    &request.service_config,
                    request.auth.as_ref(),
                    scope,
                ) {
                    continue;
                }

                match crate::remote::fetch_and_cache_remote_plugin_catalog(
                    self.codex_home.as_path(),
                    &request.service_config,
                    request.auth.as_ref(),
                    scope,
                )
                .await
                {
                    Ok(()) => {}
                    Err(
                        RemotePluginCatalogError::AuthRequired
                        | RemotePluginCatalogError::UnsupportedAuthMode,
                    ) => {}
                    Err(err) => {
                        warn!(
                            error = %err,
                            scope = ?scope,
                            "failed to refresh cached remote plugin catalog"
                        );
                    }
                }
            }
        }
    }

    fn refresh_non_curated_plugin_batch(
        &self,
        request: &NonCuratedCacheRefreshRequest,
    ) -> NonCuratedPluginBatchOutcome {
        match refresh_non_curated_plugin_cache_with_mode(
            request.provider,
            self.codex_home.as_path(),
            &request.roots,
            request
                .configured_plugin_sources
                .iter()
                .map(|plugin| plugin.plugin_key.as_str()),
            request.mode,
            request.git_mode,
        ) {
            Ok(refresh_outcome) => {
                if refresh_outcome.cache_refreshed {
                    self.clear_cache();
                }
                for error in &refresh_outcome.errors {
                    warn!(
                        marketplace = error.marketplace_name,
                        error = %error.message,
                        "failed to refresh configured plugin cache"
                    );
                }
                NonCuratedPluginBatchOutcome {
                    completed_without_errors: refresh_outcome.errors.is_empty(),
                    cache_changed: refresh_outcome.cache_refreshed,
                }
            }
            Err(err) => {
                self.clear_cache();
                warn!("failed to refresh non-curated plugin cache: {err}");
                NonCuratedPluginBatchOutcome {
                    completed_without_errors: false,
                    cache_changed: false,
                }
            }
        }
    }

    fn run_non_curated_plugin_cache_refresh_loop(self: Arc<Self>) {
        loop {
            let request = {
                let state = match self.non_curated_cache_refresh_state.read() {
                    Ok(state) => state,
                    Err(err) => err.into_inner(),
                };
                state.pending_configured_plugins_refresh.clone()
            };

            let Some(request) = request else {
                let mut state = match self.non_curated_cache_refresh_state.write() {
                    Ok(state) => state,
                    Err(err) => err.into_inner(),
                };
                state.in_flight = false;
                self.non_curated_cache_refresh_completion
                    .send_modify(|completion| {
                        completion.sequence = completion.sequence.wrapping_add(1);
                    });
                return;
            };

            let outcome = self.refresh_non_curated_plugin_batch(&request);

            let mut state = match self.non_curated_cache_refresh_state.write() {
                Ok(state) => state,
                Err(err) => err.into_inner(),
            };
            if outcome.completed_without_errors {
                state.last_refreshed = Some(request.clone());
            }
            let complete = state.pending_configured_plugins_refresh.as_ref() == Some(&request);
            let notify = state.pending_notification.clone();
            let mut change = EffectivePluginsChange::default();
            if complete {
                state.pending_configured_plugins_refresh = None;
                state.pending_notification = None;
                state.in_flight = false;
            }
            self.non_curated_cache_refresh_completion
                .send_modify(|completion| {
                    completion.sequence = completion.sequence.wrapping_add(1);
                    if outcome.cache_changed {
                        completion.changed_sequence = completion.changed_sequence.wrapping_add(1);
                        change.manual_refresh_pending =
                            !self.non_curated_cache_refresh_completion.is_closed();
                    }
                });
            drop(state);
            if outcome.cache_changed
                && let Some(notify) = notify
            {
                notify(change);
            }
            if complete {
                return;
            }
        }
    }

    fn configured_plugin_states(&self, config: &PluginsConfigInput) -> ConfiguredPluginStates {
        let configured_plugins =
            configured_plugins_from_stack(&config.config_layer_stack, self.codex_home.as_path());
        let configured = configured_plugins.keys().cloned().collect();
        let enabled = configured_plugins
            .into_iter()
            .filter_map(|(plugin_key, plugin)| {
                (plugin.enabled.unwrap_or(true) && config.plugins.allows_plugin(&plugin_key))
                    .then_some(plugin_key)
            })
            .collect::<HashSet<_>>();
        ConfiguredPluginStates {
            configured,
            enabled,
        }
    }

    pub(crate) fn marketplace_roots(
        &self,
        config: &PluginsConfigInput,
        additional_roots: &[AbsolutePathBuf],
        include_openai_curated: bool,
    ) -> Vec<AbsolutePathBuf> {
        // Treat the curated catalog as an extra marketplace root so plugin listing can surface it
        // without requiring every caller to know where it is stored.
        let mut roots = additional_roots.to_vec();
        roots.extend(installed_marketplace_roots_from_layer_stack(
            &config.config_layer_stack,
            self.codex_home.as_path(),
        ));
        let curated_marketplace_path = if include_openai_curated {
            match target_curated_marketplace(self.auth_mode()) {
                TargetCuratedMarketplace::OpenAi | TargetCuratedMarketplace::OpenAiWithRemote => {
                    let curated_repo_root = curated_plugins_repo_path(self.codex_home.as_path());
                    curated_repo_root.is_dir().then_some(curated_repo_root)
                }
                TargetCuratedMarketplace::OpenAiApi => {
                    let api_marketplace_path =
                        curated_plugins_api_marketplace_path(self.codex_home.as_path());
                    api_marketplace_path
                        .is_file()
                        .then_some(api_marketplace_path)
                }
            }
        } else {
            None
        };
        if let Some(curated_marketplace_path) = curated_marketplace_path
            && let Ok(curated_marketplace_path) =
                AbsolutePathBuf::try_from(curated_marketplace_path)
        {
            roots.push(curated_marketplace_path);
        }
        roots.sort_unstable();
        roots.dedup();
        roots
    }

    fn list_marketplaces_with_policy(
        &self,
        config: &PluginsConfigInput,
        roots: &[AbsolutePathBuf],
    ) -> Result<MarketplaceListOutcome, MarketplaceError> {
        let mut outcome =
            list_marketplaces_with_cache(roots, home_dir().as_deref(), &self.store.manifest_cache)?;
        let policy = MarketplacePolicy::from_requirements(config.config_layer_stack.requirements());
        outcome.marketplaces.retain(|marketplace| {
            policy
                .validate_install(
                    &config.config_layer_stack,
                    self.codex_home.as_path(),
                    &marketplace.path,
                    &marketplace.name,
                )
                .is_ok()
        });
        Ok(outcome)
    }
}

pub(crate) fn remote_plugin_install_required_description(
    source: &MarketplacePluginSource,
) -> String {
    let source_description = match source {
        MarketplacePluginSource::Git {
            url,
            path,
            ref_name,
            sha,
        } => {
            let mut parts = vec![url.clone()];
            if let Some(path) = path {
                parts.push(format!("path `{path}`"));
            }
            if let Some(ref_name) = ref_name {
                parts.push(format!("ref `{ref_name}`"));
            }
            if let Some(sha) = sha {
                parts.push(format!("sha `{sha}`"));
            }
            parts.join(", ")
        }
        MarketplacePluginSource::Local { path } => path.as_path().display().to_string(),
        MarketplacePluginSource::Npm {
            package,
            version,
            registry,
        } => {
            let mut parts = vec![package.clone()];
            if let Some(version) = version {
                parts.push(format!("version `{version}`"));
            }
            if let Some(registry) = registry {
                parts.push(format!("registry `{registry}`"));
            }
            parts.join(", ")
        }
    };

    let source_kind = if matches!(source, MarketplacePluginSource::Npm { .. }) {
        "an npm plugin"
    } else {
        "a cross-repo plugin"
    };
    format!(
        "This is {source_kind}. Install it to view more detailed information. The source of the plugin is {source_description}."
    )
}

#[cfg(test)]
#[path = "manager_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "plugins_config_input_tests.rs"]
mod plugins_config_input_tests;
