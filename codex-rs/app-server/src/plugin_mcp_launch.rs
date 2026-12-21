//! Parses the host's process-local launch settings for stdio MCP servers.
//! Validates server names, plugin IDs, and absolute paths before passing the
//! settings to Core. These overrides are never written to shared config.

use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
use std::path::Path;

use clap::Args;
use codex_core::config::McpLaunchSettings;
use codex_core::config::PluginMcpLaunch;
use codex_plugin::PluginId;
use codex_utils_absolute_path::AbsolutePathBuf;

/// Launch options for stdio servers in this app-server process.
#[derive(Args, Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginMcpLaunchArgs {
    #[arg(long = "plugin-mcp-launch-cwd", hide = true, num_args = 3, value_names = ["PLUGIN_ID", "SERVER", "DIRECTORY"])]
    plugin_cwds: Vec<OsString>,
    #[arg(long = "plugin-mcp-launch-command", hide = true, num_args = 3, value_names = ["PLUGIN_ID", "SERVER", "EXECUTABLE"])]
    plugin_commands: Vec<OsString>,
    /// Only pass non-secret metadata such as paths and build identifiers here.
    /// Process arguments are visible to other processes. Use the server's
    /// authentication or inherited env_vars for credentials.
    #[arg(long = "plugin-mcp-launch-env", hide = true, num_args = 3, value_names = ["PLUGIN_ID", "SERVER", "NON_SECRET_ENV_JSON"])]
    plugin_envs: Vec<OsString>,
    #[arg(long = "mcp-launch-cwd", hide = true, num_args = 3, value_names = ["SERVER", "EXECUTABLE", "DIRECTORY"])]
    configured_entries: Vec<OsString>,
}

impl PluginMcpLaunchArgs {
    pub(crate) fn into_settings(self) -> io::Result<McpLaunchSettings> {
        let mut settings = McpLaunchSettings::default();
        for [plugin_id, server, directory] in self.plugin_cwds.as_chunks::<3>().0 {
            let launch = plugin_launch_mut(&mut settings, plugin_id, server)?;
            launch.cwd = Some(AbsolutePathBuf::from_absolute_path_checked(Path::new(
                directory,
            ))?);
        }
        for [plugin_id, server, executable] in self.plugin_commands.as_chunks::<3>().0 {
            let launch = plugin_launch_mut(&mut settings, plugin_id, server)?;
            if launch.executable.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "duplicate --plugin-mcp-launch-command for {plugin_id:?} and {server:?}"
                    ),
                ));
            }
            launch.executable = Some(parse_executable(executable)?.to_owned());
        }
        for [plugin_id, server, env] in self.plugin_envs.as_chunks::<3>().0 {
            let launch = plugin_launch_mut(&mut settings, plugin_id, server)?;
            if launch.env.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("duplicate --plugin-mcp-launch-env for {plugin_id:?} and {server:?}"),
                ));
            }
            launch.env = Some(parse_launch_env(env)?);
        }
        for [server, executable, directory] in self.configured_entries.as_chunks::<3>().0 {
            let server = server_name(server)?;
            let executable = parse_executable(executable)?;
            let cwd = AbsolutePathBuf::from_absolute_path_checked(Path::new(directory))?;
            settings
                .configured
                .insert(server.to_owned(), (executable.to_owned(), cwd));
        }
        Ok(settings)
    }
}

fn server_name(value: &OsString) -> io::Result<&str> {
    value
        .to_str()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "server name must be nonempty UTF-8",
            )
        })
}

fn plugin_launch_mut<'a>(
    settings: &'a mut McpLaunchSettings,
    plugin_id: &OsString,
    server: &OsString,
) -> io::Result<&'a mut PluginMcpLaunch> {
    let plugin_id = plugin_id
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "plugin ID must be UTF-8"))?;
    PluginId::parse(plugin_id).map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    let server = server_name(server)?;
    Ok(settings
        .plugins
        .entry(plugin_id.to_owned())
        .or_default()
        .entry(server.to_owned())
        .or_default())
}

fn parse_launch_env(value: &OsString) -> io::Result<HashMap<String, String>> {
    let json = value.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "launch environment must be UTF-8",
        )
    })?;
    let env = serde_json::from_str::<HashMap<String, String>>(json)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    let mut windows_keys = HashSet::new();
    if env.iter().any(|(key, value)| {
        key.is_empty()
            || key.contains(['=', '\0'])
            || value.contains('\0')
            || (cfg!(windows) && !windows_keys.insert(key.to_uppercase()))
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid launch environment",
        ));
    }
    Ok(env)
}

fn parse_executable(value: &OsString) -> io::Result<&str> {
    let executable = value
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "executable must be UTF-8"))?;
    AbsolutePathBuf::from_absolute_path_checked(Path::new(executable))?;
    Ok(executable)
}

#[cfg(test)]
#[path = "plugin_mcp_launch_tests.rs"]
mod tests;
