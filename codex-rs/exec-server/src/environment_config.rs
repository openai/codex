use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Weak;

use codex_config::CONFIG_TOML_FILE;
use codex_config::ConfigLayerSource;
use codex_config::McpServerConfig;
use codex_config::McpServerDisabledReason;
use codex_config::RequirementSource;
use codex_config::RequirementsLayerEntry;
use codex_config::compose_requirements_for_hostname;
use codex_config::format_config_layer_source;
use codex_config::host_name;
use codex_config::loader::LocalConfigLayers;
use codex_config::loader::LocalTomlLayer;
use codex_config::loader::LocalTomlLayerStack;
use codex_config::loader::load_local_config_layers;
use codex_exec_server_protocol::EnvironmentConfigLayer;
use codex_exec_server_protocol::EnvironmentConfigLayerStack;
use codex_exec_server_protocol::EnvironmentConfigReadParams;
use codex_exec_server_protocol::EnvironmentConfigReadResponse;
use codex_file_system::ExecutorFileSystem;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_home_dir::find_codex_home;
use codex_utils_path_uri::PathUri;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::Environment;
use crate::EnvironmentConnectionState;
use crate::ExecServerError;

pub(crate) const DISCOVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadEnvironmentConfigError {
    #[error("{0}")]
    InvalidParams(String),
    #[error("{0}")]
    Internal(String),
}

pub(crate) async fn read_environment_config(
    file_system: &dyn ExecutorFileSystem,
    params: EnvironmentConfigReadParams,
    prefer_mxc: Option<bool>,
) -> Result<EnvironmentConfigReadResponse, ReadEnvironmentConfigError> {
    validate_paths(&params)?;
    let cwd = params
        .cwd
        .to_abs_path()
        .map_err(|error| ReadEnvironmentConfigError::InvalidParams(error.to_string()))?;
    let codex_home = find_codex_home().map_err(|error| {
        ReadEnvironmentConfigError::Internal(format!("failed to find Codex home: {error}"))
    })?;
    let mut layers = load_local_config_layers(file_system, codex_home.as_path(), &cwd)
        .await
        .map_err(|error| {
            ReadEnvironmentConfigError::Internal(format!(
                "failed to load executor-local config: {error}"
            ))
        })?;
    include_startup_preference(&mut layers, &cwd, prefer_mxc);
    let layers = layers.project(&params.config_paths, &params.requirements_paths);

    Ok(EnvironmentConfigReadResponse {
        user_home_dir: dirs::home_dir()
            .and_then(|home_dir| PathUri::from_host_native_path(home_dir).ok()),
        codex_home_dir: PathUri::from_abs_path(&codex_home),
        hostname: host_name(),
        config: serialize_layer_stack(layers.config, |source| {
            format_config_layer_source(source, CONFIG_TOML_FILE)
        })?,
        requirements: serialize_layer_stack(layers.requirements, ToString::to_string)?,
    })
}

fn include_startup_preference(
    layers: &mut LocalConfigLayers,
    cwd: &AbsolutePathBuf,
    prefer_mxc: Option<bool>,
) {
    if let Some(prefer_mxc) = prefer_mxc {
        // CLI flags follow project layers, but never outrank legacy managed/MDM.
        // Insert before projection, which also adjusts the cloud insertion index.
        let index = layers
            .config
            .layers
            .partition_point(|layer| layer.source <= ConfigLayerSource::SessionFlags);
        layers.config.layers.insert(
            index,
            LocalTomlLayer {
                source: ConfigLayerSource::SessionFlags,
                base_dir: cwd.clone(),
                toml: codex_config::build_cli_overrides_layer(&[(
                    "features.prefer_mxc".to_string(),
                    toml::Value::Boolean(prefer_mxc),
                )]),
            },
        );
    }
}

/// A reconnect can reuse the same registration and end up back in Connected.
pub struct ExecutorConfigConnection {
    registration: Option<String>,
    state: watch::Receiver<EnvironmentConnectionState>,
}

impl ExecutorConfigConnection {
    pub fn capture(environment: &Environment) -> Option<Self> {
        let mut state = environment.subscribe_connection_state()?;
        if *state.borrow_and_update() != EnvironmentConnectionState::Connected {
            return None;
        }
        Some(Self {
            registration: environment.cached_executor_registration_id(),
            state,
        })
    }

    pub fn is_unchanged(&self, environment: &Environment) -> bool {
        self.check_unchanged(environment).is_ok()
    }

    fn check_unchanged(&self, environment: &Environment) -> Result<(), &'static str> {
        if self.registration != environment.cached_executor_registration_id() {
            return Err("registration_changed");
        }
        let state = self.state.borrow();
        if *state != EnvironmentConnectionState::Connected
            || !matches!(self.state.has_changed(), Ok(false))
        {
            return Err("connection_changed");
        }
        Ok(())
    }
}

pub(crate) fn log_config_cache_miss(cache: &'static str, reason: &'static str) {
    tracing::event!(
        name: "codex.exec_server.config_cache_miss",
        target: "codex_otel.trace_safe",
        tracing::Level::INFO,
        event.name = "codex.exec_server.config_cache_miss",
        cache,
        reason,
    );
}

/// The executor and directory observed before an attachment reads capabilities or config.
pub(crate) struct ExecutorConfigRead {
    pub(crate) started_at: Instant,
    environment: Weak<Environment>,
    cwd: PathUri,
    connection: Option<ExecutorConfigConnection>,
}

impl ExecutorConfigRead {
    pub(crate) fn check_executor(
        &self,
        environment: &Environment,
        cwd: &PathUri,
    ) -> Result<(), &'static str> {
        if !std::ptr::eq(self.environment.as_ptr(), environment) {
            return Err("connection_changed");
        }
        if self.cwd != *cwd {
            return Err("cwd_changed");
        }
        self.connection
            .as_ref()
            .ok_or("connection_changed")?
            .check_unchanged(environment)
    }
}

impl Environment {
    pub(crate) fn begin_config_read(self: &Arc<Self>, cwd: &PathUri) -> Arc<ExecutorConfigRead> {
        Arc::new(ExecutorConfigRead {
            started_at: Instant::now(),
            environment: Arc::downgrade(self),
            cwd: cwd.clone(),
            connection: ExecutorConfigConnection::capture(self),
        })
    }

    /// On a cache miss, bound connection setup immediately. A queued config RPC keeps its
    /// full timeout after host discovery finishes.
    pub async fn discover_http_mcp_servers(
        &self,
        cwd: PathUri,
        reuse_cached_inputs: bool,
        timeout_start: impl Future<Output = ()>,
    ) -> Result<Vec<(String, McpServerConfig)>, ExecServerError> {
        // An unusable combined response must not prevent an MCP-only read.
        if reuse_cached_inputs
            && let Ok(inputs) = self
                .cached_mcp_inputs(&cwd)
                .inspect_err(|reason| log_config_cache_miss("mcp", reason))
            && let Ok(servers) = Self::resolve_http_mcp_servers(
                &inputs.config,
                inputs.info.capabilities.http_header_env_vars,
            )
        {
            return Ok(servers);
        }

        let request = async {
            let capabilities = self.info_for_discovery().await?.capabilities;
            if !capabilities.environment_config_read {
                return Ok((None, false));
            }
            self.read_environment_config(EnvironmentConfigReadParams {
                cwd,
                config_paths: vec![vec!["mcp_servers".to_string()]],
                requirements_paths: vec![vec!["mcp_servers".to_string()]],
            })
            .await
            .map(|response| (Some(response), capabilities.http_header_env_vars))
        };
        let (response, http_header_env_vars) =
            mcp_discovery_with_timeout(request, timeout_start).await?;
        let Some(response) = response else {
            return Ok(Vec::new());
        };
        Self::resolve_http_mcp_servers(&response, http_header_env_vars)
    }

    fn resolve_http_mcp_servers(
        response: &EnvironmentConfigReadResponse,
        http_header_env_vars: bool,
    ) -> Result<Vec<(String, McpServerConfig)>, ExecServerError> {
        // Combined reads also contain policy fields. Compose only the MCP requirements,
        // preserving an explicitly empty allowlist.
        let mut requirements = Vec::new();
        for layer in &response.requirements.layers {
            let mut table = toml::from_str::<toml::Table>(&layer.toml).map_err(|error| {
                ExecServerError::Protocol(format!(
                    "invalid executor-local MCP requirements: {error}"
                ))
            })?;
            table.retain(|key, _| key == "mcp_servers");
            if !table.is_empty() {
                requirements.push(RequirementsLayerEntry::from_toml_value(
                    RequirementSource::Unknown,
                    toml::Value::Table(table),
                ));
            }
        }
        let requirements =
            compose_requirements_for_hostname(requirements, response.hostname.as_deref())
                .map_err(|error| {
                    ExecServerError::Protocol(format!(
                        "invalid executor-local MCP requirements: {error}"
                    ))
                })?
                .and_then(|requirements| requirements.mcp_servers);
        let mut merged = toml::Value::Table(toml::map::Map::new());
        for layer in &response.config.layers {
            let mut config = toml::from_str::<toml::Table>(&layer.toml).map_err(|error| {
                ExecServerError::Protocol(format!("invalid executor-local MCP config: {error}"))
            })?;
            config.retain(|key, _| key == "mcp_servers");
            codex_config::merge_toml_values(&mut merged, &toml::Value::Table(config));
        }
        let mut servers = merged
            .get("mcp_servers")
            .cloned()
            .unwrap_or_else(|| toml::Value::Table(toml::map::Map::new()));
        if let Some(servers) = servers.as_table_mut() {
            servers.retain(|_, server| {
                server.get("url").is_some()
                    && (http_header_env_vars || server.get("bearer_token_env_var").is_none())
            });
        }
        let servers = servers
            .try_into::<HashMap<String, McpServerConfig>>()
            .map_err(|error| {
                ExecServerError::Protocol(format!("invalid executor-local MCP servers: {error}"))
            })?;

        Ok(servers
            .into_iter()
            .map(|(name, mut server)| {
                if let Some(requirements) = requirements.as_ref()
                    && !requirements
                        .value
                        .get(&name)
                        .is_some_and(|requirement| server.matches_requirement(requirement))
                {
                    server.enabled = false;
                    server.disabled_reason = Some(McpServerDisabledReason::Requirements {
                        source: requirements.source.clone(),
                    });
                }
                (name, server)
            })
            .collect())
    }
}

async fn mcp_discovery_with_timeout<T>(
    request: impl Future<Output = Result<T, ExecServerError>>,
    timeout_start: impl Future<Output = ()>,
) -> Result<T, ExecServerError> {
    let deadline = async {
        timeout_start.await;
        tokio::time::sleep(DISCOVERY_TIMEOUT).await;
    };
    tokio::select! {
        biased;
        result = request => result,
        () = deadline => Err(ExecServerError::Protocol("executor MCP discovery timed out".to_string())),
    }
}

fn validate_paths(params: &EnvironmentConfigReadParams) -> Result<(), ReadEnvironmentConfigError> {
    if params.config_paths.is_empty() && params.requirements_paths.is_empty() {
        return Err(ReadEnvironmentConfigError::InvalidParams(
            "at least one config or requirements path is required".to_string(),
        ));
    }
    if params
        .config_paths
        .iter()
        .chain(&params.requirements_paths)
        .any(Vec::is_empty)
    {
        return Err(ReadEnvironmentConfigError::InvalidParams(
            "TOML paths must contain at least one key segment".to_string(),
        ));
    }
    Ok(())
}

fn serialize_layer_stack<S>(
    stack: LocalTomlLayerStack<S>,
    source_name: impl Fn(&S) -> String,
) -> Result<EnvironmentConfigLayerStack, ReadEnvironmentConfigError> {
    let layers = stack
        .layers
        .into_iter()
        .map(|layer| {
            let toml = toml::to_string(&layer.toml).map_err(|error| {
                ReadEnvironmentConfigError::Internal(format!(
                    "failed to serialize executor-local config: {error}"
                ))
            })?;
            Ok(EnvironmentConfigLayer {
                source: source_name(&layer.source),
                base_dir: PathUri::from_abs_path(&layer.base_dir),
                toml,
            })
        })
        .collect::<Result<Vec<_>, ReadEnvironmentConfigError>>()?;
    Ok(EnvironmentConfigLayerStack {
        layers,
        cloud_insertion_index: stack.cloud_insertion_index,
    })
}

#[cfg(test)]
#[path = "environment_config_tests.rs"]
mod tests;
