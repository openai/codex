//! Use the base loaders for settings resolved without a layer stack.
//! Use `ConfigFixture` for real files, trust and managed requirements.
//! Keep the temporary directories alive while the config needs their paths.
//! The MCP fixtures construct typed servers independently of TOML parsing.

#![cfg(test)]

use super::Config;
use super::ConfigBuilder;
use super::ConfigOverrides;
use super::McpServerConfig;
use super::McpServerTransportConfig;
use codex_config::CONFIG_TOML_FILE;
use codex_config::LoaderOverrides;
use codex_config::config_toml::ConfigToml;
use codex_config::permissions_toml::FilesystemPermissionToml;
use codex_config::permissions_toml::FilesystemPermissionsToml;
use codex_config::permissions_toml::NetworkToml;
use codex_config::permissions_toml::PermissionProfileToml;
use codex_config::permissions_toml::PermissionsToml;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use tempfile::TempDir;

pub(super) fn load_base_config(
    codex_home: AbsolutePathBuf,
    config: ConfigToml,
) -> impl Future<Output = io::Result<Config>> {
    Config::load_from_base_config_with_overrides(config, ConfigOverrides::default(), codex_home)
}

pub(super) fn load_base_config_in_cwd(
    codex_home: AbsolutePathBuf,
    cwd: impl Into<PathBuf>,
    config: ConfigToml,
) -> impl Future<Output = io::Result<Config>> {
    Config::load_from_base_config_with_overrides(
        config,
        ConfigOverrides {
            cwd: Some(cwd.into()),
            ..Default::default()
        },
        codex_home,
    )
}

/// The input must parse so tests expecting a load error cannot pass on a TOML error.
#[track_caller]
pub(super) fn load_base_toml(
    codex_home: AbsolutePathBuf,
    toml: &str,
) -> impl Future<Output = io::Result<Config>> {
    let config = toml::from_str(toml).expect("test config should deserialize");
    load_base_config(codex_home, config)
}

pub(super) fn config_with_default_profile(
    name: &str,
    profile: PermissionProfileToml,
) -> ConfigToml {
    ConfigToml {
        default_permissions: Some(name.to_string()),
        permissions: Some(PermissionsToml {
            entries: BTreeMap::from([(name.to_string(), profile)]),
        }),
        ..Default::default()
    }
}

/// Select the dev profile with `:minimal` read access and the supplied network settings.
pub(super) fn config_with_profile_network(network: NetworkToml) -> ConfigToml {
    config_with_default_profile(
        "dev",
        PermissionProfileToml {
            filesystem: Some(FilesystemPermissionsToml {
                glob_scan_max_depth: None,
                entries: BTreeMap::from([(
                    ":minimal".to_string(),
                    FilesystemPermissionToml::Access(FileSystemAccessMode::Read),
                )]),
            }),
            network: Some(network),
            ..Default::default()
        },
    )
}

pub(super) struct ConfigFixture {
    pub(super) cwd: TempDir,
    pub(super) codex_home: PathBuf,
    requirements_path: PathBuf,
}

impl ConfigFixture {
    pub(super) fn new() -> io::Result<Self> {
        let cwd = tempfile::tempdir()?;
        let codex_home = cwd.path().join("home");
        fs::create_dir(&codex_home)?;
        let requirements_path = cwd.path().join("requirements.toml");
        Ok(Self {
            cwd,
            codex_home,
            requirements_path,
        })
    }

    pub(super) fn write_user_config(&self, contents: &str) -> io::Result<()> {
        fs::write(self.codex_home.join(CONFIG_TOML_FILE), contents)
    }

    pub(super) fn write_requirements(&self, contents: &str) -> io::Result<()> {
        fs::write(&self.requirements_path, contents)
    }

    pub(super) async fn load(&self) -> io::Result<Config> {
        self.builder().build().await
    }

    pub(super) fn builder(&self) -> ConfigBuilder {
        let cwd = self.cwd.path();
        ConfigBuilder::default()
            .codex_home(self.codex_home.clone())
            .fallback_cwd(Some(cwd.to_path_buf()))
            .loader_overrides(LoaderOverrides {
                system_config_path: Some(cwd.join("system.toml")),
                managed_config_path: Some(cwd.join("managed_config.toml")),
                system_requirements_path: Some(self.requirements_path.clone()),
                ..LoaderOverrides::without_managed_config_for_tests()
            })
    }
}

pub(super) fn mcp_server(transport: McpServerTransportConfig) -> McpServerConfig {
    McpServerConfig {
        auth: Default::default(),
        transport,
        environment_id: codex_config::DEFAULT_MCP_SERVER_ENVIRONMENT_ID.to_string(),
        enabled: true,
        required: false,
        startup_readiness: Default::default(),
        supports_parallel_tool_calls: false,
        tool_input_schema_max_bytes: None,
        omit_tools_from: None,
        disabled_reason: None,
        upstream_url: None,
        startup_timeout_sec: None,
        tool_timeout_sec: None,
        default_tools_approval_mode: None,
        enabled_tools: None,
        disabled_tools: None,
        scopes: None,
        oauth: None,
        oauth_resource: None,
        tools: Default::default(),
    }
}

pub(super) fn stdio_mcp(command: &str) -> McpServerConfig {
    stdio_mcp_with_args(command, &[])
}

pub(super) fn stdio_mcp_with_args(command: &str, args: &[&str]) -> McpServerConfig {
    mcp_server(McpServerTransportConfig::Stdio {
        command: command.to_string(),
        args: args.iter().map(ToString::to_string).collect(),
        env: None,
        env_vars: Vec::new(),
        cwd: None,
    })
}

pub(super) fn http_mcp(url: &str) -> McpServerConfig {
    mcp_server(McpServerTransportConfig::StreamableHttp {
        url: url.to_string(),
        bearer_token_env_var: None,
        http_headers: None,
        env_http_headers: None,
        http_headers_helper: None,
        http_headers_helper_env_vars: None,
    })
}
