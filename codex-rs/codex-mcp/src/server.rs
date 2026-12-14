use std::collections::HashMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use crate::McpRequestAuthProvider;
use crate::McpServerKey;
use crate::auth::McpAuthProvider;
use crate::auth::McpRequestAuthSession;
use crate::mcp::CODEX_APPS_MCP_SERVER_NAME;
use crate::runtime::McpRuntimeContext;
use codex_config::AppToolApproval;
use codex_config::McpServerAuth;
use codex_config::McpServerConfig;
use codex_config::McpServerOAuthConfig;
use codex_config::McpServerTransportConfig;
use codex_config::types::AuthKeyringBackendKind;
use codex_config::types::OAuthCredentialsStoreMode;
use codex_connectors::ConnectorRuntimeContextKey;
use codex_exec_server::Environment;
use codex_login::CodexAuth;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_rmcp_client::McpOAuthRefreshMode;
use codex_rmcp_client::McpProtocolMode;
use codex_rmcp_client::StoredOAuthCredentialSnapshot;
use codex_rmcp_client::StoredOAuthTokens;
use codex_utils_path_uri::PathUri;
use codex_utils_redacted_string::RedactedString;
use rmcp::model::ElicitationCapability;
use tracing::warn;

/// Authority to resolve environment-variable credentials, retained independently of
/// executor capabilities so a reconnect cannot promote guest configuration to host access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum McpCredentialPolicy {
    /// Host-configured servers retain local and legacy remote credential resolution.
    HostFallbackAllowed,
    /// Executor-discovered names must never be looked up in the host environment.
    ExecutorOnly,
}

/// MCP server after runtime additions have been applied.
#[derive(Debug, Clone)]
pub struct EffectiveMcpServer {
    pub(crate) parent_socket: Option<codex_rmcp_client::ParentSocket>,
    config: McpServerConfig,
    request_auth_provider: Option<McpRequestAuthSession>,
    request_hook: Option<crate::McpRequestHookProvider>,
    credential_policy: McpCredentialPolicy,
    agent_plugin: bool,
    requires_read_only_mcp_tools: bool,
}

impl EffectiveMcpServer {
    /// Constructs an effective server from host-owned configuration.
    pub fn from_host_config(config: McpServerConfig) -> Self {
        Self::from_config_with_policy(config, McpCredentialPolicy::HostFallbackAllowed)
    }

    pub(crate) fn from_config_with_policy(
        config: McpServerConfig,
        credential_policy: McpCredentialPolicy,
    ) -> Self {
        Self {
            config,
            request_auth_provider: None,
            request_hook: None,
            credential_policy,
            parent_socket: None,
            agent_plugin: false,
            requires_read_only_mcp_tools: false,
        }
    }

    pub(crate) fn credential_policy(&self) -> McpCredentialPolicy {
        self.credential_policy
    }

    pub(crate) fn with_request_hook(mut self, hook: Option<crate::McpRequestHookProvider>) -> Self {
        self.request_hook = hook;
        self
    }
    pub(crate) fn with_request_auth_provider(
        mut self,
        request_auth_provider: Option<McpRequestAuthProvider>,
    ) -> Self {
        self.request_auth_provider = request_auth_provider.map(McpRequestAuthProvider::bind);
        self
    }

    pub(crate) fn request_hook(&self) -> Option<&crate::McpRequestHookProvider> {
        self.request_hook.as_ref()
    }
    pub(crate) fn request_auth_provider(&self) -> Option<&McpRequestAuthSession> {
        self.request_auth_provider.as_ref()
    }

    pub fn with_agent_plugin(mut self, agent_plugin: bool) -> Self {
        self.agent_plugin = agent_plugin;
        self
    }

    pub(crate) fn with_read_only_mcp_tools(mut self, requires_read_only_mcp_tools: bool) -> Self {
        self.requires_read_only_mcp_tools = requires_read_only_mcp_tools;
        self
    }

    pub(crate) fn requires_read_only_mcp_tools(&self) -> bool {
        self.requires_read_only_mcp_tools
    }

    pub fn config(&self) -> &McpServerConfig {
        &self.config
    }

    /// Checks whether Core can discover the protocol of a local stdio server.
    ///
    /// The reserved `codex_apps` server has a per-chat catalog. Servers with runtime or
    /// enterprise-managed credentials need that chat's authentication state.
    pub(crate) fn can_discover_local_stdio(
        &self,
        server_name: &str,
        runtime_auth_provider: Option<&McpAuthProvider>,
    ) -> bool {
        server_name != CODEX_APPS_MCP_SERVER_NAME
            && self.config.is_local_environment()
            && runtime_auth_provider.is_none()
            && !matches!(self.config.auth, McpServerAuth::EmaAuth)
            && self
                .stdio_protocol_mode(McpProtocolMode::DiscoverLocalStdio)
                .is_some()
    }

    /// Returns the handshake a stdio launch would use, or `None` for HTTP or an invalid version.
    pub(crate) fn stdio_protocol_mode(&self, mode: McpProtocolMode) -> Option<McpProtocolMode> {
        let McpServerTransportConfig::Stdio { env, .. } = &self.config.transport else {
            return None;
        };
        let version = env
            .as_ref()
            .and_then(|env| env.get("CODEX_MCP_PROTOCOL_VERSION"));
        mode.stdio_mode(version.map(OsStr::new)).ok()
    }

    pub(crate) fn with_parent_socket(
        mut self,
        socket: Option<codex_rmcp_client::ParentSocket>,
    ) -> Self {
        self.parent_socket = socket;
        self
    }

    pub fn enabled(&self) -> bool {
        self.config.enabled
    }

    pub fn required(&self) -> bool {
        self.config.required
    }

    pub fn is_agent_plugin(&self) -> bool {
        self.agent_plugin
    }
}

pub(crate) fn has_explicit_http_authorization(config: &McpServerConfig) -> bool {
    let McpServerTransportConfig::StreamableHttp {
        bearer_token_env_var,
        http_headers,
        env_http_headers,
        ..
    } = &config.transport
    else {
        return false;
    };

    if bearer_token_env_var.is_some()
        || env_http_headers
            .as_ref()
            .is_some_and(|headers| !headers.is_empty())
    {
        return false;
    }

    http_headers.as_ref().is_some_and(|headers| {
        headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("authorization")
                && !value.trim().is_empty()
                && value
                    .bytes()
                    .all(|byte| byte == b'\t' || (byte >= b' ' && byte != 0x7f))
        })
    })
}

/// Inputs that determine the identity of a live MCP connection.
///
/// Tool policy and presentation metadata intentionally do not appear here:
/// those belong to a publication and can change without reconnecting.
#[derive(Clone)]
pub(crate) struct McpServerConnectionIdentity {
    auth: McpServerAuth,
    pub(crate) credential_policy: McpCredentialPolicy,
    transport: McpServerTransportConfig,
    upstream_url: Option<RedactedString>,
    environment_id: String,
    host_plugin_root: Option<PathUri>,
    parent_socket: Option<codex_rmcp_client::ParentSocket>,
    oauth_store: Option<(OAuthCredentialsStoreMode, AuthKeyringBackendKind)>,
    oauth_refresh_mode: Option<McpOAuthRefreshMode>,
    oauth_config: Option<McpServerOAuthConfig>,
    oauth_credentials: Result<Option<StoredOAuthCredentialSnapshot>, String>,
    pub(crate) oauth_store_was_contended: bool,
    resolved_environment: Result<Option<Arc<Environment>>, String>,
    local_stdio_fallback_cwd: Option<PathBuf>,
    referenced_environment_variables: Vec<(String, Option<OsString>)>,
    runtime_auth: Option<CodexAuth>,
    runtime_auth_token: Option<String>,
    request_auth_provider: Option<McpRequestAuthSession>,
    request_hook: Option<crate::McpRequestHookProvider>,
    runtime_auth_mode: Option<codex_features::RuntimeAuthMode>,
    codex_apps_cache_identity: Option<(PathBuf, ConnectorRuntimeContextKey)>,
    client_elicitation_capability: ElicitationCapability,
    client_mcp_extensions: ClientMcpExtensions,
    agent_plugin: bool,
    requires_read_only_mcp_tools: bool,
}

impl McpServerConnectionIdentity {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        server_name: &str,
        server: &EffectiveMcpServer,
        host_plugin_root: Option<&PathUri>,
        store_mode: OAuthCredentialsStoreMode,
        keyring_backend_kind: AuthKeyringBackendKind,
        oauth_refresh_mode: McpOAuthRefreshMode,
        resolved_environment: &Result<Option<Arc<Environment>>, String>,
        runtime_context: &McpRuntimeContext,
        runtime_auth_provider: Option<&McpAuthProvider>,
        runtime_auth_mode: Option<codex_features::RuntimeAuthMode>,
        auth: Option<&CodexAuth>,
        codex_apps_cache_identity: Option<(PathBuf, ConnectorRuntimeContextKey)>,
        client_elicitation_capability: ElicitationCapability,
        client_mcp_extensions: ClientMcpExtensions,
        previous_identity: Option<&Self>,
    ) -> Self {
        let config = server.config();
        let valid_http_header_value = |value: &str| {
            value
                .bytes()
                .all(|byte| byte == b'\t' || (byte >= b' ' && byte != 0x7f))
        };
        let stored_oauth_url = if runtime_auth_provider.is_none()
            && !matches!(config.auth, McpServerAuth::EmaAuth)
            && (!matches!(config.auth, McpServerAuth::ChatGpt) || config.is_local_environment())
        {
            match &config.transport {
                McpServerTransportConfig::StreamableHttp {
                    url,
                    bearer_token_env_var: None,
                    http_headers,
                    env_http_headers,
                    ..
                } if !http_headers.as_ref().is_some_and(|headers| {
                    headers.iter().any(|(name, value)| {
                        name.eq_ignore_ascii_case("authorization") && valid_http_header_value(value)
                    })
                }) && !env_http_headers.as_ref().is_some_and(|headers| {
                    server.credential_policy() == McpCredentialPolicy::HostFallbackAllowed
                        && headers.iter().any(|(name, env_var)| {
                            name.eq_ignore_ascii_case("authorization")
                                && std::env::var(env_var).is_ok_and(|value| {
                                    !value.trim().is_empty() && valid_http_header_value(&value)
                                })
                        })
                }) =>
                {
                    Some(url)
                }
                McpServerTransportConfig::StreamableHttp { .. }
                | McpServerTransportConfig::Stdio { .. } => None,
            }
        } else {
            None
        };
        let oauth_credentials = stored_oauth_url.map_or(Ok(None), |url| {
            let credential_name = config.oauth_credential_name(server_name);
            StoredOAuthCredentialSnapshot::for_runtime_refresh(
                previous_identity.and_then(|previous_identity| {
                    previous_identity
                        .oauth_credentials
                        .as_ref()
                        .ok()
                        .and_then(Option::as_ref)
                        .filter(|_| {
                            previous_identity.oauth_store
                                == Some((store_mode, keyring_backend_kind))
                        })
                }),
                credential_name.as_ref(),
                url,
                store_mode,
                keyring_backend_kind,
            )
            .map_err(|error| {
                warn!(server_name, %error, "failed to read stored MCP OAuth credentials");
                error.to_string()
            })
        });
        let local_stdio_fallback_cwd = (config.is_local_environment()
            && matches!(
                config.transport,
                McpServerTransportConfig::Stdio { cwd: None, .. }
                    | McpServerTransportConfig::StreamableHttp {
                        http_headers_helper: Some(_),
                        ..
                    }
            ))
        .then(|| runtime_context.local_process_cwd());
        let referenced_environment_variables = match server.credential_policy() {
            McpCredentialPolicy::HostFallbackAllowed => referenced_environment_variables(config),
            McpCredentialPolicy::ExecutorOnly => Vec::new(),
        };
        let runtime_auth = if server.request_auth_provider().is_none() {
            runtime_auth_provider.and(auth).cloned()
        } else {
            // The in-process provider owns refresh and is part of the connection identity.
            None
        };
        let runtime_auth_token = runtime_auth.as_ref().and_then(|auth| auth.get_token().ok());
        let oauth_store_was_contended = oauth_credentials
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .is_some_and(StoredOAuthCredentialSnapshot::store_was_contended);

        Self {
            auth: config.auth.clone(),
            credential_policy: server.credential_policy(),
            transport: config.transport.clone(),
            upstream_url: config.upstream_url.clone(),
            environment_id: config.environment_id.clone(),
            host_plugin_root: host_plugin_root.cloned(),
            parent_socket: server.parent_socket.clone(),
            oauth_store: stored_oauth_url
                .is_some()
                .then_some((store_mode, keyring_backend_kind)),
            oauth_refresh_mode: stored_oauth_url.is_some().then_some(oauth_refresh_mode),
            oauth_config: stored_oauth_url.and(config.oauth.clone()),
            oauth_credentials,
            oauth_store_was_contended,
            resolved_environment: resolved_environment.clone(),
            local_stdio_fallback_cwd,
            referenced_environment_variables,
            runtime_auth,
            runtime_auth_token,
            request_auth_provider: server.request_auth_provider().cloned(),
            request_hook: server.request_hook().cloned(),
            runtime_auth_mode,
            codex_apps_cache_identity,
            client_elicitation_capability,
            client_mcp_extensions,
            agent_plugin: server.is_agent_plugin(),
            requires_read_only_mcp_tools: server.requires_read_only_mcp_tools(),
        }
    }

    pub(crate) fn needs_request_auth_refresh(&self) -> bool {
        self.request_auth_provider
            .as_ref()
            .is_some_and(McpRequestAuthSession::needs_owner_refresh)
    }

    pub(crate) fn has_same_connection_config(&self, other: &Self) -> bool {
        let same_runtime_auth = match (&self.runtime_auth, &other.runtime_auth) {
            (Some(CodexAuth::AgentIdentity(left)), Some(CodexAuth::AgentIdentity(right))) => {
                left.record() == right.record()
            }
            (Some(left), Some(right)) => {
                left == right
                    && left.get_account_id() == right.get_account_id()
                    && left.get_chatgpt_user_id() == right.get_chatgpt_user_id()
                    && left.is_fedramp_account() == right.is_fedramp_account()
            }
            (None, None) => true,
            (Some(_), None) | (None, Some(_)) => false,
        };
        self.auth == other.auth
            && self.credential_policy == other.credential_policy
            && self.transport == other.transport
            && self.upstream_url == other.upstream_url
            && self.environment_id == other.environment_id
            && self.host_plugin_root == other.host_plugin_root
            && self.parent_socket == other.parent_socket
            && self.oauth_store == other.oauth_store
            && self.oauth_refresh_mode == other.oauth_refresh_mode
            // Callback settings only affect a future login, not the live connection.
            && self.oauth_config.as_ref().and_then(|oauth| oauth.client_id.as_ref())
                == other.oauth_config.as_ref().and_then(|oauth| oauth.client_id.as_ref())
            && self.oauth_config.as_ref().and_then(|oauth| oauth.client_secret.as_ref())
                == other.oauth_config.as_ref().and_then(|oauth| oauth.client_secret.as_ref())
            && same_resolved_environment(&self.resolved_environment, &other.resolved_environment)
            && self.local_stdio_fallback_cwd == other.local_stdio_fallback_cwd
            && self.referenced_environment_variables == other.referenced_environment_variables
            && same_runtime_auth
            && self.runtime_auth_token == other.runtime_auth_token
            && self.request_auth_provider == other.request_auth_provider
 && self.request_hook == other.request_hook
            && self.runtime_auth_mode == other.runtime_auth_mode
            && self.codex_apps_cache_identity == other.codex_apps_cache_identity
            && self.client_elicitation_capability == other.client_elicitation_capability
            && self.client_mcp_extensions == other.client_mcp_extensions
            && self.agent_plugin == other.agent_plugin
            && self.requires_read_only_mcp_tools == other.requires_read_only_mcp_tools
    }

    /// A status request can select a different OAuth store than the live connection.
    pub(crate) fn has_fixed_status_credentials(
        &self,
        requested_store: OAuthCredentialsStoreMode,
    ) -> bool {
        self.oauth_store
            .is_none_or(|(mode, _)| mode == requested_store)
            && self.has_fixed_credentials_for_config()
    }

    /// A retry uses the same configuration, so disabled OAuth storage stays disabled.
    pub(crate) fn has_fixed_credentials_for_config(&self) -> bool {
        if self.request_hook.is_some()
            || self.request_auth_provider.is_some()
            || self.runtime_auth.is_some()
            || self
                .oauth_store
                .is_some_and(|(mode, _)| mode != OAuthCredentialsStoreMode::Disabled)
            || matches!(self.auth, McpServerAuth::EmaAuth)
        {
            return false;
        }
        match &self.transport {
            McpServerTransportConfig::Stdio { env_vars, .. } => env_vars.is_empty(),
            McpServerTransportConfig::StreamableHttp {
                bearer_token_env_var,
                env_http_headers,
                http_headers_helper,
                ..
            } => {
                bearer_token_env_var.is_none()
                    && env_http_headers.as_ref().is_none_or(HashMap::is_empty)
                    && http_headers_helper.is_none()
            }
        }
    }

    pub(crate) fn oauth_credentials(&self) -> Result<Option<&StoredOAuthTokens>, &String> {
        self.oauth_credentials.as_ref().map(|credentials| {
            credentials
                .as_ref()
                .map(StoredOAuthCredentialSnapshot::credentials)
        })
    }

    pub(crate) fn oauth_credentials_changed(
        &self,
        server_name: &str,
        config: &McpServerConfig,
    ) -> bool {
        let Some((store_mode, keyring_backend_kind)) = self.oauth_store else {
            return false;
        };
        let McpServerTransportConfig::StreamableHttp { url, .. } = &self.transport else {
            return false;
        };

        let credential_name = config.oauth_credential_name(server_name);
        let current_credentials = match self.oauth_credentials.as_ref() {
            Ok(Some(credentials)) => credentials.reload(
                credential_name.as_ref(),
                url,
                store_mode,
                keyring_backend_kind,
            ),
            Ok(None) | Err(_) => StoredOAuthCredentialSnapshot::for_runtime_refresh(
                /*previous*/ None,
                credential_name.as_ref(),
                url,
                store_mode,
                keyring_backend_kind,
            )
            .map(|snapshot| snapshot.map(|snapshot| snapshot.credentials().clone())),
        };

        match current_credentials {
            Ok(Some(current_credentials)) => {
                self.oauth_credentials() != Ok(Some(&current_credentials))
            }
            Ok(None) => false,
            Err(error) => {
                warn!(server_name, %error, "failed to read stored MCP OAuth credentials");
                false
            }
        }
    }
}

impl PartialEq for McpServerConnectionIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.has_same_connection_config(other) && self.oauth_credentials == other.oauth_credentials
    }
}

fn same_resolved_environment(
    left: &Result<Option<Arc<Environment>>, String>,
    right: &Result<Option<Arc<Environment>>, String>,
) -> bool {
    match (left, right) {
        (Ok(Some(left)), Ok(Some(right))) => Arc::ptr_eq(left, right),
        (Ok(None), Ok(None)) => true,
        (Err(left), Err(right)) => left == right,
        (Ok(_), Ok(_)) | (Ok(_), Err(_)) | (Err(_), Ok(_)) => false,
    }
}

fn referenced_environment_variables(config: &McpServerConfig) -> Vec<(String, Option<OsString>)> {
    let mut names = match &config.transport {
        McpServerTransportConfig::Stdio { env_vars, .. } => env_vars
            .iter()
            .filter(|env_var| !env_var.is_remote_source())
            .map(|env_var| env_var.name().to_string())
            .collect::<Vec<_>>(),
        McpServerTransportConfig::StreamableHttp {
            bearer_token_env_var,
            env_http_headers,
            ..
        } => bearer_token_env_var
            .iter()
            .filter(|name| config.is_local_environment() || std::env::var_os(name).is_some())
            .chain(env_http_headers.iter().flat_map(|headers| headers.values()))
            .cloned()
            .collect(),
    };
    names.sort();
    names.dedup();
    names
        .into_iter()
        .map(|name| {
            let value = std::env::var_os(&name);
            (name, value)
        })
        .collect()
}

/// Transport origin retained for metrics and diagnostics after server launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum McpServerOrigin {
    Stdio,
    StreamableHttp(String),
}

impl McpServerOrigin {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Stdio => "stdio",
            Self::StreamableHttp(origin) => origin,
        }
    }

    fn from_transport(transport: &McpServerTransportConfig) -> Option<Self> {
        match transport {
            McpServerTransportConfig::StreamableHttp { url, .. } => {
                let parsed = url::Url::parse(url).ok()?;
                Some(Self::StreamableHttp(parsed.origin().ascii_serialization()))
            }
            McpServerTransportConfig::Stdio { .. } => Some(Self::Stdio),
        }
    }
}

/// Semantic metadata that must survive after the server is launched.
#[derive(Debug, Clone)]
pub(crate) struct McpServerMetadata {
    pub(crate) server_key: McpServerKey,
    pub environment_id: String,
    pub pollutes_memory: bool,
    pub origin: Option<McpServerOrigin>,
    pub supports_parallel_tool_calls: bool,
    pub default_tools_approval_mode: Option<AppToolApproval>,
    pub tool_approval_modes: HashMap<String, AppToolApproval>,
}

impl McpServerMetadata {
    pub fn tool_approval_mode(&self, tool_name: &str) -> AppToolApproval {
        self.tool_approval_modes
            .get(tool_name)
            .copied()
            .or(self.default_tools_approval_mode)
            .unwrap_or_default()
    }

    pub(crate) fn new(server_key: McpServerKey, server: &EffectiveMcpServer) -> Self {
        let config = server.config();
        Self {
            server_key,
            environment_id: config.environment_id.clone(),
            pollutes_memory: true,
            origin: McpServerOrigin::from_transport(&config.transport),
            supports_parallel_tool_calls: config.supports_parallel_tool_calls,
            default_tools_approval_mode: config.default_tools_approval_mode,
            tool_approval_modes: config
                .tools
                .iter()
                .filter_map(|(name, config)| {
                    config
                        .approval_mode
                        .map(|approval_mode| (name.clone(), approval_mode))
                })
                .collect(),
        }
    }
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
