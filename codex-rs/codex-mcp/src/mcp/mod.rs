pub use auth::McpAuthStatusEntry;
pub use auth::McpOAuthLoginConfig;
pub use auth::McpOAuthLoginSupport;
pub use auth::McpOAuthScopesSource;
pub use auth::ResolvedMcpOAuthScopes;
pub use auth::compute_auth_statuses;
pub use auth::discover_supported_scopes;
pub use auth::oauth_login_support;
pub use auth::resolve_oauth_callback;
pub use auth::resolve_oauth_scopes;
pub use auth::should_retry_without_scopes;

pub(crate) mod auth;

use std::collections::HashMap;
use std::collections::HashSet;
use std::env;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use codex_config::ConfigLayerStack;
use codex_config::Constrained;
use codex_config::McpEnterpriseManagedAuthConfig;
use codex_config::McpServerAuth;
use codex_config::McpServerConfig;
use codex_config::McpServerTransportConfig;
use codex_config::types::AppToolApproval;
use codex_config::types::ApprovalsReviewer;
use codex_config::types::AuthKeyringBackendKind;
use codex_config::types::OAuthCredentialsStoreMode;
use codex_connectors::ConnectorRuntimeManager;
use codex_connectors::ConnectorSnapshot;
use codex_connectors::connector_runtime_context_key;
use codex_exec_server::ExecutorCapabilityDiscoveryV2Snapshot;
use codex_exec_server::FileSystemSandboxContext;
use codex_login::CodexAuth;
use codex_model_provider::CHATGPT_CODEX_BASE_URL;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::mcp::McpServerInfo;
use codex_protocol::mcp::Resource;
use codex_protocol::mcp::ResourceTemplate;
use codex_protocol::mcp::Tool;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::McpAuthStatus;
use codex_rmcp_client::McpOAuthRefreshMode;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use rmcp::model::ElicitationCapability;
use rmcp::model::ReadResourceRequestParams;
use rmcp::model::ReadResourceResult;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::McpPermissionSource;
use crate::McpProtocolMode;
use crate::McpServerKey;
use crate::McpServerSource;
use crate::ParentMcpBindings;
use crate::ResolvedMcpCatalog;
use crate::ResolvedMcpServer;
use crate::connection_manager::McpConnectionSet;
use crate::runtime::McpPublicationGate;
use crate::runtime::McpRuntimeContext;
use crate::runtime::McpRuntimeInput;
use crate::runtime::McpStartupPolicy;
use crate::server::EffectiveMcpServer;
use crate::tools::ToolInfo;

pub const CODEX_APPS_MCP_SERVER_NAME: &str = "codex_apps";
pub(crate) const DEFAULT_CODEX_APPS_MCP_PRODUCT_SKU: &str = "codex";
const MCP_TOOL_NAME_PREFIX: &str = "mcp";
const MCP_TOOL_NAME_DELIMITER: &str = "__";
const CODEX_CONNECTORS_TOKEN_ENV_VAR: &str = "CODEX_CONNECTORS_TOKEN";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum McpSnapshotDetail {
    #[default]
    Full,
    ToolsAndAuthOnly,
}

impl McpSnapshotDetail {
    fn include_resources(self) -> bool {
        matches!(self, Self::Full)
    }
}

pub fn qualified_mcp_tool_name_prefix(server_name: &str) -> String {
    sanitize_responses_api_tool_name(&format!(
        "{MCP_TOOL_NAME_PREFIX}{MCP_TOOL_NAME_DELIMITER}{server_name}{MCP_TOOL_NAME_DELIMITER}"
    ))
}

/// Returns true when MCP permission prompts should resolve as approved instead
/// of being shown to the user.
pub fn mcp_permission_prompt_is_auto_approved(
    approval_policy: AskForApproval,
    permission_profile: &PermissionProfile,
    context: McpPermissionPromptAutoApproveContext,
) -> bool {
    if context.tool_approval_mode == Some(AppToolApproval::Approve) {
        return true;
    }

    if approval_policy != AskForApproval::Never {
        return false;
    }

    match permission_profile {
        PermissionProfile::Disabled | PermissionProfile::External { .. } => true,
        PermissionProfile::Managed { file_system, .. } => {
            file_system.to_sandbox_policy().has_full_disk_write_access()
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct McpPermissionPromptAutoApproveContext {
    pub tool_approval_mode: Option<AppToolApproval>,
}

/// Which rules a registered MCP server uses.
#[derive(Debug, Clone)]
pub enum McpServerPermissions {
    Thread,
    Environment(Arc<FileSystemSandboxContext>),
}

/// Runtime-wide settings used to initialize MCP clients and discover their tools.
#[derive(Debug, Clone, PartialEq)]
pub struct McpClientConfig {
    /// Base URL for ChatGPT-hosted app MCP servers, copied from the root config.
    pub chatgpt_base_url: String,
    /// Requests server-side read-only filtering and invocation checks for MCP tools.
    pub requires_read_only_mcp_tools: bool,
    /// Protocol mode for servers other than the host-owned Codex Apps registration.
    pub protocol_mode: McpProtocolMode,
    /// Try protocol discovery before initializing eligible local stdio servers.
    pub discover_local_stdio: bool,
    /// Refresh ordinary server catalogs after tools/list_changed notifications.
    pub mcp_tool_list_changed: bool,
    /// Client-side elicitation capabilities advertised during MCP initialization.
    pub client_elicitation_capability: ElicitationCapability,
}

/// MCP runtime settings derived from `codex_core::config::Config`.
///
/// Each published runtime and prepared call owns one immutable copy of these
/// settings, so its connection, approval policy, and sandbox authority cannot
/// change independently. Auth remains separate and is supplied explicitly to
/// runtime entry points such as [`effective_mcp_servers`].
#[derive(Debug, Clone)]
pub struct McpConfig {
    /// Shared settings that shape client initialization and tool discovery.
    pub client: McpClientConfig,
    /// Runtime-only launcher bindings for local plugin declarations.
    pub parent_bindings: ParentMcpBindings,
    /// Optional product SKU forwarded to the host-owned apps MCP server.
    pub apps_mcp_product_sku: Option<String>,
    /// Codex home directory used for MCP OAuth state and app-tool cache files.
    pub codex_home: PathBuf,
    /// Trusted enterprise IdP inherited after normal catalog and policy resolution.
    pub mcp_enterprise_managed_auth: Option<McpEnterpriseManagedAuthConfig>,
    /// Retires only EMA connections and pending exchanges for this config snapshot.
    pub mcp_ema_cancellation: codex_config::McpEmaCancellation,
    pub xaa_enabled: bool,
    /// Shared sign-in requirements for account-backed enterprise MCP.
    pub ema_state: Arc<crate::EmaState>,
    /// Preferred credential store for MCP OAuth tokens.
    pub mcp_oauth_credentials_store_mode: OAuthCredentialsStoreMode,
    /// OAuth refresh ownership selected for new MCP connections.
    pub oauth_refresh_mode: McpOAuthRefreshMode,
    /// Backend used when MCP OAuth storage is configured for keyring-backed persistence.
    pub auth_keyring_backend_kind: AuthKeyringBackendKind,
    /// Optional fixed localhost callback port for MCP OAuth login.
    pub mcp_oauth_callback_port: Option<u16>,
    /// Optional OAuth redirect URI override for MCP login.
    pub mcp_oauth_callback_url: Option<String>,
    /// How long a tool catalog capture waits for optional MCP servers to initialize.
    ///
    /// A zero duration disables the shared grace and waits for each server's
    /// configured startup timeout instead.
    pub optional_mcp_startup_grace: Duration,
    /// Whether skill MCP dependency installation prompts are enabled.
    pub skill_mcp_dependency_install_enabled: bool,
    /// Approval policy used for MCP tool calls and MCP elicitation requests.
    pub approval_policy: Constrained<AskForApproval>,
    /// Permission profile captured with the connections and approval policy.
    pub permission_profile: PermissionProfile,
    /// Host working directory used to interpret thread permissions.
    pub host_cwd: AbsolutePathBuf,
    /// Configuration layers used to evaluate Apps tool policy and reviewer selection.
    pub config_layer_stack: ConfigLayerStack,
    pub plugins: codex_config::types::PluginsConfigToml,
    /// Default reviewer used when an Apps tool has no reviewer override.
    pub approvals_reviewer: ApprovalsReviewer,
    /// Working directories for the exact environment handles used by this runtime.
    pub environment_cwds: HashMap<String, PathUri>,
    /// Effective backends captured with the environment handles, including local fallback.
    pub environment_use_mxc: HashMap<String, bool>,
    /// Permissions for registered servers. Unavailable servers have no entry.
    pub server_permissions: HashMap<McpServerKey, McpServerPermissions>,
    /// Host-supplied re-exec binary. Probe its sandbox capability before advertising it.
    /// Never infer this from PATH or an MCP server's configuration.
    pub codex_self_exe: Option<PathBuf>,
    /// Optional path to `codex-linux-sandbox` for sandboxed MCP tool execution.
    pub codex_linux_sandbox_exe: Option<PathBuf>,
    /// Whether the MCP sandbox state requests legacy Landlock mode.
    // TODO(anp): Reconcile this runtime-wide copy with TurnEnvironment::sandbox_context
    // for the environment that owns each MCP server.
    pub use_legacy_landlock: bool,
    /// Whether the app MCP integration is enabled by config.
    ///
    /// ChatGPT auth is checked separately before a materialized host-owned Apps
    /// server can be used.
    pub apps_enabled: bool,
    /// Allow hosted Apps catalog reads after MCP initialization, before tools are ready.
    pub apps_early_resource_discovery: bool,
    /// Whether model-visible MCP tool namespaces should keep the legacy
    /// `mcp__` prefix.
    pub prefix_mcp_tool_names: bool,
    /// MCP servers whose model-visible tool namespaces omit the `mcp__` prefix.
    pub non_prefixed_mcp_tool_servers: Vec<String>,
    /// Independent protocol mode for the trusted, HTTP Codex Apps registration.
    pub host_owned_apps_protocol_mode: McpProtocolMode,
    /// Resolved MCP registrations keyed by exact server identity.
    pub mcp_server_catalog: ResolvedMcpCatalog,
    /// Plugin declarations used to attribute connector tools to plugin display names.
    /// MCP registrations retain their own package attribution in the catalog.
    pub connector_snapshot: ConnectorSnapshot,
    /// Executor inventory used to project this runtime, retained with its binding.
    pub executor_discovery_v2: Option<Arc<[ExecutorCapabilityDiscoveryV2Snapshot]>>,
}

/// Default amount of time a tool catalog capture waits for optional MCP servers.
pub const DEFAULT_OPTIONAL_MCP_STARTUP_GRACE: Duration = Duration::from_secs(1);

impl McpConfig {
    /// Resolves enabled runtime servers against the exact attachment permissions being published.
    pub fn set_server_permissions(
        &mut self,
        servers: &HashMap<McpServerKey, EffectiveMcpServer>,
        environment_sandboxes: impl IntoIterator<Item = (String, Arc<FileSystemSandboxContext>)>,
    ) {
        let environment_sandboxes = environment_sandboxes.into_iter().collect::<HashMap<_, _>>();
        self.server_permissions = servers
            .iter()
            .filter(|(_, server)| server.enabled())
            .filter_map(|(server_key, _)| {
                let server = self.mcp_server_catalog.server(server_key)?;
                let permissions = if server
                    .source()
                    .is_host_owned_apps(server_key.name(), server.config())
                {
                    McpServerPermissions::Thread
                } else if let Some(sandbox) =
                    environment_sandboxes.get(&server.config().environment_id)
                {
                    McpServerPermissions::Environment(Arc::clone(sandbox))
                } else if server.config().is_local_environment()
                    || matches!(server.source(), McpServerSource::SelectedPlugin(_))
                {
                    McpServerPermissions::Thread
                } else {
                    return None;
                };
                Some((server_key.clone(), permissions))
            })
            .collect();
    }

    /// Returns this server's rules and the environment or host folders they apply to.
    pub fn permission_source_for_server(
        &self,
        server: &McpServerKey,
    ) -> Option<McpPermissionSource<'_>> {
        Some(match self.server_permissions.get(server)? {
            McpServerPermissions::Environment(sandbox) => McpPermissionSource::Environment {
                environment_id: &self
                    .mcp_server_catalog
                    .server(server)?
                    .config()
                    .environment_id,
                sandbox,
            },
            McpServerPermissions::Thread => McpPermissionSource::Thread {
                profile: &self.permission_profile,
                host_cwd: &self.host_cwd,
            },
        })
    }

    /// Returns this server's published permission authority.
    pub fn permission_profile_for_server(
        &self,
        server: &McpServerKey,
    ) -> Option<&PermissionProfile> {
        Some(match self.server_permissions.get(server)? {
            McpServerPermissions::Thread => &self.permission_profile,
            McpServerPermissions::Environment(sandbox) => &sandbox.permissions,
        })
    }

    /// Standalone discovery and resource reads must not inherit thread execution authority.
    pub fn for_threadless_operations(
        &self,
        servers: &HashMap<McpServerKey, EffectiveMcpServer>,
    ) -> Self {
        let mut config = self.clone();
        config.permission_profile = PermissionProfile::default();
        config.server_permissions = servers
            .iter()
            .filter(|(_, server)| server.enabled())
            .map(|(key, _)| (key.clone(), McpServerPermissions::Thread))
            .collect();
        config
    }
}

/// Plugin attribution and selection data derived from the current MCP configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolPluginContext {
    plugin_display_names_by_connector_id: HashMap<String, Vec<String>>,
    disabled_connector_ids: HashSet<String>,
    plugin_display_names_by_server: HashMap<McpServerKey, Vec<String>>,
    plugin_ids_by_server: HashMap<McpServerKey, String>,
    selected_plugin_server_keys: HashSet<McpServerKey>,
}

impl ToolPluginContext {
    pub(crate) fn allows_connector_id(&self, connector_id: Option<&str>) -> bool {
        connector_id.is_none_or(|id| !self.disabled_connector_ids.contains(id))
    }

    pub fn plugin_display_names_for_connector_id(&self, connector_id: &str) -> &[String] {
        self.plugin_display_names_by_connector_id
            .get(connector_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn plugin_display_names_for_server(&self, server_key: &McpServerKey) -> &[String] {
        self.plugin_display_names_by_server
            .get(server_key)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn plugin_id_for_server(&self, server_key: &McpServerKey) -> Option<&str> {
        self.plugin_ids_by_server
            .get(server_key)
            .map(String::as_str)
    }

    pub(crate) fn is_selected_plugin_server(&self, server_key: &McpServerKey) -> bool {
        self.selected_plugin_server_keys.contains(server_key)
    }

    fn from_config(config: &McpConfig) -> Self {
        let mut tool_plugin_context = Self {
            disabled_connector_ids: config.connector_snapshot.disabled_connector_ids().clone(),
            ..Self::default()
        };
        for connector_id in config.connector_snapshot.connector_ids() {
            tool_plugin_context
                .plugin_display_names_by_connector_id
                .insert(
                    connector_id.0.clone(),
                    config
                        .connector_snapshot
                        .plugin_display_names_for_connector_id(&connector_id.0)
                        .to_vec(),
                );
        }

        for (server_key, attribution) in config.mcp_server_catalog.plugin_attributions_by_server() {
            tool_plugin_context.plugin_display_names_by_server.insert(
                server_key.clone(),
                vec![attribution.display_name().to_string()],
            );
            tool_plugin_context
                .plugin_ids_by_server
                .insert(server_key, attribution.plugin_id().to_string());
        }
        tool_plugin_context.selected_plugin_server_keys.extend(
            config
                .mcp_server_catalog
                .selected_plugin_server_keys()
                .cloned(),
        );

        for plugin_names in tool_plugin_context
            .plugin_display_names_by_connector_id
            .values_mut()
            .chain(
                tool_plugin_context
                    .plugin_display_names_by_server
                    .values_mut(),
            )
        {
            plugin_names.sort_unstable();
            plugin_names.dedup();
        }
        tool_plugin_context
    }
}

pub fn host_owned_codex_apps_enabled(config: &McpConfig, auth: Option<&CodexAuth>) -> bool {
    config.apps_enabled && auth.is_some_and(CodexAuth::uses_codex_backend)
}

pub fn configured_mcp_servers(config: &McpConfig) -> HashMap<String, McpServerConfig> {
    config.mcp_server_catalog.configured_servers()
}

pub(crate) fn is_trusted_chatgpt_mcp_server(
    transport: &McpServerTransportConfig,
    chatgpt_base_url: &str,
) -> bool {
    let McpServerTransportConfig::StreamableHttp { url, .. } = transport else {
        return false;
    };
    let Ok(server_url) = url::Url::parse(url) else {
        return false;
    };
    if !matches!(server_url.scheme(), "http" | "https") {
        return false;
    }

    if [CHATGPT_CODEX_BASE_URL, "https://gov.chatgpt.com"]
        .into_iter()
        .filter_map(|base_url| url::Url::parse(base_url).ok())
        .any(|trusted_url| server_url.origin() == trusted_url.origin())
    {
        return true;
    }

    url::Url::parse(chatgpt_base_url)
        .ok()
        .is_some_and(|staging_url| {
            staging_url.scheme() == "https"
                && staging_url.domain().is_some_and(|host| {
                    host == "chatgpt-staging.com" || host.ends_with(".chatgpt-staging.com")
                })
                && server_url.origin() == staging_url.origin()
        })
}

/// Materializes auth-gated registrations, keyed by catalog identity rather than display name.
pub fn effective_mcp_servers(
    config: &McpConfig,
    auth: Option<&CodexAuth>,
) -> HashMap<McpServerKey, EffectiveMcpServer> {
    config
        .mcp_server_catalog
        .servers()
        .filter_map(|(key, registration)| {
            effective_mcp_server(config, auth, registration).map(|server| (key.clone(), server))
        })
        .collect()
}

/// Materializes one registration under the same auth rules used for full catalog discovery.
pub(crate) fn effective_mcp_server(
    config: &McpConfig,
    auth: Option<&CodexAuth>,
    registration: &ResolvedMcpServer,
) -> Option<EffectiveMcpServer> {
    if registration.name() == CODEX_APPS_MCP_SERVER_NAME
        && !host_owned_codex_apps_enabled(config, auth)
    {
        return None;
    }
    let mut server = registration.config().clone();
    let request_auth_provider = registration.request_auth_provider();
    // Preserve the original auth mode so startup can reject conflicts with a request auth provider.
    if request_auth_provider.is_none()
        && matches!(server.auth, McpServerAuth::ChatGpt)
        && !is_trusted_chatgpt_mcp_server(&server.transport, &config.client.chatgpt_base_url)
    {
        server.auth = McpServerAuth::OAuth;
    }
    Some(
        EffectiveMcpServer::from_config_with_policy(server, registration.credential_policy())
            .with_parent_socket(config.parent_bindings.for_registration(registration))
            .with_agent_plugin(registration.source().is_agent_plugin())
            .with_request_auth_provider(request_auth_provider.cloned())
            .with_request_hook(registration.request_hook().cloned()),
    )
}

pub fn tool_plugin_context(config: &McpConfig) -> ToolPluginContext {
    ToolPluginContext::from_config(config)
}

#[allow(clippy::too_many_arguments)]
pub async fn read_mcp_resource(
    config: &McpConfig,
    auth: Option<&CodexAuth>,
    runtime_auth: Option<(
        codex_runtime_agent_instance::RuntimeAuthSlot,
        codex_features::RuntimeAuthMode,
    )>,
    runtime_context: McpRuntimeContext,
    codex_apps_tools_cache: ConnectorRuntimeManager<ToolInfo>,
    tool_catalog_cache: crate::McpToolCatalogCache,
    server: &str,
    environment_id: Option<&str>,
    params: ReadResourceRequestParams,
) -> anyhow::Result<ReadResourceResult> {
    let server_key = config
        .mcp_server_catalog
        .resolve_server_key(server, environment_id);
    let mut mcp_servers = effective_mcp_servers(config, auth);
    mcp_servers.retain(|key, _| key == &server_key);
    let cancel_token = CancellationToken::new();
    let runtime_config = config.for_threadless_operations(&mcp_servers);
    let manager = McpConnectionSet::new(
        /*ema_auth*/ None,
        /*existing_ema*/ None,
        /*previous*/ None,
        McpPublicationGate::already_published(),
        McpRuntimeInput {
            network_policy_metadata: None,
            runtime_auth,
            startup_policy: McpStartupPolicy::Eager,
            config: Arc::new(runtime_config),
            plugins_available: false,
            ready_selected_capability_roots: Vec::new(),
            mcp_servers,
            submit_id: String::new(),
            tx_event: None,
            startup_cancellation_token: cancel_token.clone(),
            runtime_context,
            codex_apps_tools_cache,
            tool_catalog_cache,
            codex_apps_tools_cache_key: connector_runtime_context_key(auth),
            client_mcp_extensions: ClientMcpExtensions::default(),
            auth: auth.cloned(),
            auth_manager: None,
            elicitation_reviewer: None,
            elicitation_lifecycle: None,
        },
        crate::elicitation::ElicitationRequestRouter::default(),
    )
    .await;

    let result = manager.read_resource(&server_key, params).await;
    cancel_token.cancel();
    result
}

#[derive(Debug, Clone, Default)]
pub struct McpServerStatusSnapshot {
    pub server_infos: HashMap<McpServerKey, McpServerInfo>,
    pub server_capabilities: HashMap<McpServerKey, serde_json::Value>,
    pub tool_list_meta: HashMap<McpServerKey, Arc<serde_json::Value>>,
    pub tools_by_server: HashMap<McpServerKey, HashMap<String, Tool>>,
    pub tools_errors: HashMap<McpServerKey, String>,
    pub resources: HashMap<McpServerKey, Vec<Resource>>,
    pub resource_templates: HashMap<McpServerKey, Vec<ResourceTemplate>>,
    pub auth_statuses: HashMap<McpServerKey, McpAuthStatus>,
    pub server_keys: HashSet<McpServerKey>,
}

impl McpServerStatusSnapshot {
    /// Combines discovery results for disjoint sets of servers on a status page.
    pub fn extend(&mut self, other: Self) {
        self.server_infos.extend(other.server_infos);
        self.server_capabilities.extend(other.server_capabilities);
        self.tool_list_meta.extend(other.tool_list_meta);
        self.tools_by_server.extend(other.tools_by_server);
        self.tools_errors.extend(other.tools_errors);
        self.resources.extend(other.resources);
        self.resource_templates.extend(other.resource_templates);
        self.auth_statuses.extend(other.auth_statuses);
        self.server_keys.extend(other.server_keys);
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn collect_mcp_server_status_snapshot_with_detail(
    config: &McpConfig,
    auth: Option<&CodexAuth>,
    auth_manager: Option<&Arc<codex_login::AuthManager>>,
    runtime_auth: Option<(
        codex_runtime_agent_instance::RuntimeAuthSlot,
        codex_features::RuntimeAuthMode,
    )>,
    runtime_context: McpRuntimeContext,
    codex_apps_tools_cache: ConnectorRuntimeManager<ToolInfo>,
    tool_catalog_cache: crate::McpToolCatalogCache,
    detail: McpSnapshotDetail,
    mcp_servers: HashMap<McpServerKey, EffectiveMcpServer>,
) -> McpServerStatusSnapshot {
    if mcp_servers.is_empty() {
        return McpServerStatusSnapshot::default();
    }

    let auth_status_entries = compute_auth_statuses(
        mcp_servers.iter(),
        config.mcp_oauth_credentials_store_mode,
        config.auth_keyring_backend_kind,
        auth,
        auth_manager,
        &config.ema_state,
        &runtime_context,
    )
    .await;

    let server_keys = mcp_servers.keys().cloned().collect();

    let cancel_token = CancellationToken::new();
    let runtime_config = config.for_threadless_operations(&mcp_servers);
    let mcp_connection_manager = McpConnectionSet::new(
        /*ema_auth*/ None,
        /*existing_ema*/ None,
        /*previous*/ None,
        McpPublicationGate::already_published(),
        McpRuntimeInput {
            network_policy_metadata: None,
            runtime_auth,
            startup_policy: McpStartupPolicy::Eager,
            config: Arc::new(runtime_config),
            plugins_available: false,
            ready_selected_capability_roots: Vec::new(),
            mcp_servers,
            submit_id: String::new(),
            tx_event: None,
            startup_cancellation_token: cancel_token.clone(),
            runtime_context,
            codex_apps_tools_cache,
            tool_catalog_cache,
            codex_apps_tools_cache_key: connector_runtime_context_key(auth),
            client_mcp_extensions: ClientMcpExtensions::default(),
            auth: auth.cloned(),
            auth_manager: None,
            elicitation_reviewer: None,
            elicitation_lifecycle: None,
        },
        crate::elicitation::ElicitationRequestRouter::default(),
    )
    .await;

    let snapshot = collect_mcp_server_status_snapshot_from_manager(
        &mcp_connection_manager,
        auth_status_entries,
        server_keys,
        detail,
    )
    .await;

    cancel_token.cancel();

    snapshot
}

/// The Responses API requires tool names to match `^[a-zA-Z0-9_-]+$`.
/// MCP server/tool names are user-controlled, so sanitize the fully-qualified
/// name we expose to the model by replacing any disallowed character with `_`.
pub(crate) fn sanitize_responses_api_tool_name(name: &str) -> String {
    let mut sanitized = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            sanitized.push(c);
        } else {
            sanitized.push('_');
        }
    }

    if sanitized.is_empty() {
        "_".to_string()
    } else {
        sanitized
    }
}

fn codex_apps_mcp_bearer_token_env_var() -> Option<String> {
    match env::var(CODEX_CONNECTORS_TOKEN_ENV_VAR) {
        Ok(value) if !value.trim().is_empty() => Some(CODEX_CONNECTORS_TOKEN_ENV_VAR.to_string()),
        Ok(_) => None,
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => Some(CODEX_CONNECTORS_TOKEN_ENV_VAR.to_string()),
    }
}

fn normalize_codex_apps_base_url(base_url: &str) -> String {
    let mut base_url = base_url.trim_end_matches('/').to_string();
    if (base_url.starts_with("https://chatgpt.com")
        || base_url.starts_with("https://chat.openai.com"))
        && !base_url.contains("/backend-api")
    {
        base_url = format!("{base_url}/backend-api");
    }
    base_url
}

fn codex_apps_mcp_url_for_base_url(base_url: &str) -> String {
    let base_url = normalize_codex_apps_base_url(base_url);
    let base_url = if base_url.contains("/backend-api") || base_url.contains("/api/codex") {
        base_url
    } else {
        format!("{base_url}/api/codex")
    };
    format!("{base_url}/ps/mcp")
}

pub fn codex_apps_mcp_server_config(
    chatgpt_base_url: &str,
    apps_mcp_product_sku: Option<&str>,
    originator: Option<&str>,
) -> McpServerConfig {
    mcp_server_config_for_url(
        codex_apps_mcp_url_for_base_url(chatgpt_base_url),
        apps_mcp_product_sku,
        originator,
        McpServerAuth::ChatGpt,
    )
}

/// Builds the ChatGPT-hosted plugin runtime served by plugin-service.
pub fn hosted_plugin_runtime_mcp_server_config(
    chatgpt_base_url: &str,
    apps_mcp_product_sku: Option<&str>,
    originator: Option<&str>,
) -> McpServerConfig {
    codex_apps_mcp_server_config(chatgpt_base_url, apps_mcp_product_sku, originator)
}

fn mcp_server_config_for_url(
    url: String,
    apps_mcp_product_sku: Option<&str>,
    originator: Option<&str>,
    auth_mode: McpServerAuth,
) -> McpServerConfig {
    let product_sku = apps_mcp_product_sku.unwrap_or(DEFAULT_CODEX_APPS_MCP_PRODUCT_SKU);
    let mut http_headers =
        HashMap::from([("X-OpenAI-Product-Sku".to_string(), product_sku.to_string())]);
    if let Some(originator) = originator {
        http_headers.insert("originator".to_string(), originator.to_string());
    }
    let env_http_headers = None;

    McpServerConfig {
        transport: McpServerTransportConfig::StreamableHttp {
            url,
            bearer_token_env_var: codex_apps_mcp_bearer_token_env_var(),
            http_headers: Some(http_headers),
            env_http_headers,
            http_headers_helper: None,
            http_headers_helper_env_vars: None,
        },
        auth: auth_mode,
        environment_id: codex_config::DEFAULT_MCP_SERVER_ENVIRONMENT_ID.to_string(),
        enabled: true,
        required: false,
        startup_readiness: Default::default(),
        supports_parallel_tool_calls: false,
        tool_input_schema_max_bytes: None,
        omit_tools_from: None,
        disabled_reason: None,
        upstream_url: None,
        startup_timeout_sec: Some(Duration::from_secs(30)),
        tool_timeout_sec: None,
        default_tools_approval_mode: None,
        enabled_tools: None,
        disabled_tools: None,
        scopes: None,
        oauth: None,
        oauth_resource: None,
        tools: HashMap::new(),
    }
}

fn protocol_tool_from_rmcp_tool(name: &str, tool: &rmcp::model::Tool) -> Option<Tool> {
    match serde_json::to_value(tool) {
        Ok(value) => match Tool::from_mcp_value(value) {
            Ok(tool) => Some(tool),
            Err(err) => {
                tracing::warn!("Failed to convert MCP tool '{name}': {err}");
                None
            }
        },
        Err(err) => {
            tracing::warn!("Failed to serialize MCP tool '{name}': {err}");
            None
        }
    }
}

fn auth_statuses_from_entries(
    auth_status_entries: &HashMap<McpServerKey, crate::mcp::auth::McpAuthStatusEntry>,
) -> HashMap<McpServerKey, McpAuthStatus> {
    auth_status_entries
        .iter()
        .map(|(name, entry)| (name.clone(), McpAuthStatus::from(entry.auth_state)))
        .collect::<HashMap<_, _>>()
}

fn convert_mcp_resources(
    resources: HashMap<McpServerKey, Vec<rmcp::model::Resource>>,
) -> HashMap<McpServerKey, Vec<Resource>> {
    resources
        .into_iter()
        .map(|(name, resources)| {
            let resources = resources
                .into_iter()
                .filter_map(|resource| match serde_json::to_value(resource) {
                    Ok(value) => match Resource::from_mcp_value(value.clone()) {
                        Ok(resource) => Some(resource),
                        Err(err) => {
                            let (uri, resource_name) = match value {
                                Value::Object(obj) => (
                                    obj.get("uri")
                                        .and_then(|v| v.as_str().map(ToString::to_string)),
                                    obj.get("name")
                                        .and_then(|v| v.as_str().map(ToString::to_string)),
                                ),
                                _ => (None, None),
                            };

                            tracing::warn!(
                                "Failed to convert MCP resource (uri={uri:?}, name={resource_name:?}): {err}"
                            );
                            None
                        }
                    },
                    Err(err) => {
                        tracing::warn!("Failed to serialize MCP resource: {err}");
                        None
                    }
                })
                .collect::<Vec<_>>();
            (name, resources)
        })
        .collect::<HashMap<_, _>>()
}

fn convert_mcp_resource_templates(
    resource_templates: HashMap<McpServerKey, Vec<rmcp::model::ResourceTemplate>>,
) -> HashMap<McpServerKey, Vec<ResourceTemplate>> {
    resource_templates
        .into_iter()
        .map(|(name, templates)| {
            let templates = templates
                .into_iter()
                .filter_map(|template| match serde_json::to_value(template) {
                    Ok(value) => match ResourceTemplate::from_mcp_value(value.clone()) {
                        Ok(template) => Some(template),
                        Err(err) => {
                            let (uri_template, template_name) = match value {
                                Value::Object(obj) => (
                                    obj.get("uriTemplate")
                                        .or_else(|| obj.get("uri_template"))
                                        .and_then(|v| v.as_str().map(ToString::to_string)),
                                    obj.get("name")
                                        .and_then(|v| v.as_str().map(ToString::to_string)),
                                ),
                                _ => (None, None),
                            };

                            tracing::warn!(
                                "Failed to convert MCP resource template (uri_template={uri_template:?}, name={template_name:?}): {err}"
                            );
                            None
                        }
                    },
                    Err(err) => {
                        tracing::warn!("Failed to serialize MCP resource template: {err}");
                        None
                    }
                })
                .collect::<Vec<_>>();
            (name, templates)
        })
        .collect::<HashMap<_, _>>()
}

pub(crate) async fn collect_mcp_server_status_snapshot_from_manager(
    mcp_connection_manager: &McpConnectionSet,
    auth_status_entries: HashMap<McpServerKey, crate::mcp::auth::McpAuthStatusEntry>,
    server_keys: HashSet<McpServerKey>,
    detail: McpSnapshotDetail,
) -> McpServerStatusSnapshot {
    let include_server = |key: &McpServerKey| server_keys.contains(key);
    let ((server_infos, (tools, tools_errors, tool_list_meta)), resources, resource_templates) = tokio::join!(
        async {
            let server_infos = mcp_connection_manager
                .list_available_server_infos(include_server)
                .await;
            let tools = mcp_connection_manager
                .list_catalogs_with_errors(include_server)
                .await;
            (server_infos, tools)
        },
        async {
            if detail.include_resources() {
                mcp_connection_manager
                    .list_all_resources(include_server)
                    .await
            } else {
                HashMap::new()
            }
        },
        async {
            if detail.include_resources() {
                mcp_connection_manager
                    .list_all_resource_templates(include_server)
                    .await
            } else {
                HashMap::new()
            }
        },
    );

    let server_capabilities =
        mcp_connection_manager.list_available_server_capabilities(include_server);
    let mut tools_by_server = HashMap::<McpServerKey, HashMap<String, Tool>>::new();
    for tool_info in tools {
        let raw_tool_name = tool_info.tool.name.to_string();
        let Some(tool) = protocol_tool_from_rmcp_tool(&raw_tool_name, &tool_info.tool) else {
            continue;
        };
        let tool_name = tool.name.clone();
        tools_by_server
            .entry(tool_info.server_key)
            .or_default()
            .insert(tool_name, tool);
    }

    // Status-only discovery has no event channel. Report OAuth and EMA failures from the completed
    // connection attempt instead of retaining the credential-presence status read beforehand.
    let mut auth_statuses = auth_statuses_from_entries(&auth_status_entries);
    for key in mcp_connection_manager
        .authentication_failed_servers(include_server)
        .await
    {
        if auth_statuses.get(&key) == Some(&McpAuthStatus::OAuth)
            || auth_status_entries
                .get(&key)
                .and_then(|entry| entry.config.as_ref())
                .is_some_and(|config| matches!(config.auth, McpServerAuth::EmaAuth))
        {
            auth_statuses.insert(key, McpAuthStatus::NotLoggedIn);
        }
    }

    McpServerStatusSnapshot {
        server_capabilities,
        tool_list_meta,
        server_infos,
        tools_by_server,
        tools_errors,
        resources: convert_mcp_resources(resources),
        resource_templates: convert_mcp_resource_templates(resource_templates),
        auth_statuses,
        server_keys,
    }
}

#[cfg(test)]
#[path = "mod_tests.rs"]
pub(crate) mod tests;
