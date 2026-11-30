//! Checks which host environment variables a local MCP HTTP header helper may receive.

use std::path::Path;
use toml::Value as TomlValue;

use crate::CONFIG_TOML_FILE;
use crate::ConfigLayerEntry;
use crate::ConfigLayerSource;
use crate::ConfigLayerStack;
use crate::McpServerConfig;
use crate::McpServerTransportConfig;
use crate::format_config_layer_source;

/// The entry defining the helper selects direct execution by declaring a variable list,
/// even if the list is empty or a higher layer revokes the grant.
///
/// For the server named `name`, the highest-priority entry that sets the URL,
/// helper path, or a variable list decides which names the helper gets.
/// That entry must come from user or administrator config and specify all three.
/// For example, if project config repeats the administrator's URL, the helper
/// receives no extra variables. An empty list clears any inherited grant.
pub fn resolve_http_headers_helper_env(
    stack: &ConfigLayerStack,
    name: &str,
    server: &mut McpServerConfig,
) {
    let McpServerTransportConfig::StreamableHttp {
        url,
        http_headers_helper: Some(helper),
        ..
    } = &mut server.transport
    else {
        return;
    };
    helper.env_vars = None;
    let mut grant_displaced = false;
    for layer in stack.layers_high_to_low() {
        let Some(entry) = layer
            .config
            .get("mcp_servers")
            .and_then(|servers| servers.get(name))
        else {
            continue;
        };
        let names = entry.get("http_headers_helper_env_vars");
        let Some(command) = entry.get("http_headers_helper") else {
            // A URL or grant override changes access but leaves the helper's syntax intact.
            grant_displaced |= entry.get("url").is_some() || names.is_some();
            continue;
        };
        if command.as_str() == Some(helper.command.as_str())
            && let Some(names) = names.and_then(TomlValue::as_array)
        {
            let granted = !grant_displaced
                && accepts_helper_grants(&layer.name)
                && entry.get("url").and_then(TomlValue::as_str) == Some(url.as_str());
            helper.env_vars = Some(if granted {
                names
                    .iter()
                    .filter_map(TomlValue::as_str)
                    .map(Into::into)
                    .collect()
            } else {
                Vec::new()
            });
        }
        return;
    }
}

fn helper_env_vars(entry: &TomlValue) -> Option<&TomlValue> {
    entry
        .get("http_headers_helper_env_vars")
        .filter(|value| !value.as_array().is_some_and(Vec::is_empty))
}

fn accepts_helper_grants(source: &ConfigLayerSource) -> bool {
    matches!(
        source,
        ConfigLayerSource::User { .. }
            | ConfigLayerSource::System { .. }
            | ConfigLayerSource::EnterpriseManaged { .. }
            | ConfigLayerSource::Mdm { .. }
            | ConfigLayerSource::LegacyManagedConfigTomlFromFile { .. }
            | ConfigLayerSource::LegacyManagedConfigTomlFromMdm
    )
}

/// Checks requests for extra helper environment variables before config layers are merged.
/// A user or administrator must specify the server URL, absolute helper path, and valid
/// variable names together in one server entry. An empty list needs no such authorization.
pub(crate) fn validate_http_headers_helper_grants(layer: &ConfigLayerEntry) -> std::io::Result<()> {
    let Some(servers) = layer
        .config
        .get("mcp_servers")
        .and_then(TomlValue::as_table)
    else {
        return Ok(());
    };
    for (name, entry) in servers {
        let Some(names) = helper_env_vars(entry) else {
            continue;
        };
        let error = |reason| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "mcp_servers.{name}.http_headers_helper_env_vars {reason} in {}",
                    format_config_layer_source(&layer.name, CONFIG_TOML_FILE)
                ),
            )
        };
        if !accepts_helper_grants(&layer.name) {
            return Err(error("requires user or administrator config"));
        }
        if entry.get("url").and_then(TomlValue::as_str).is_none()
            || !entry
                .get("http_headers_helper")
                .and_then(TomlValue::as_str)
                .is_some_and(|path| Path::new(path).is_absolute())
        {
            return Err(error(
                "requires a URL and an absolute helper path in the same entry",
            ));
        }
        if !names.as_array().is_some_and(|names| {
            names.iter().all(|name| {
                name.as_str()
                    .is_some_and(|name| !name.is_empty() && !name.contains(['=', '\0']))
            })
        }) {
            return Err(error("must be a list of valid environment variable names"));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "mcp_header_helper_tests.rs"]
mod tests;
