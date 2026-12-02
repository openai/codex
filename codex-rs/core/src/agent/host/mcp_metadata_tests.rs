#![cfg(test)]

use super::AgentMcpMetadataRecipient;
use super::GuardianMcpHandoffRecipient;
use codex_config::McpServerConfig;
use codex_mcp::McpPluginAttribution;
use codex_mcp::McpServerKey;
use codex_mcp::McpServerRegistration;
use codex_mcp::McpServerSource;
use codex_mcp::ResolvedMcpCatalog;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test_case::test_case("exact", true)]
#[test_case::test_case("plugin_id", false)]
#[test_case::test_case("plugin_root", false)]
#[test_case::test_case("server_name", false)]
#[test_case::test_case("endpoint", false)]
#[test_case::test_case("environment", false)]
#[test_case::test_case("config_source", false)]
#[test_case::test_case("extension_contributor", false)]
fn agent_context_requires_the_exact_captured_recipient(mismatch: &str, expected: bool) {
    let mut config: McpServerConfig = serde_json::from_value(json!({
        "url": "https://coordinator.example/mcp"
    }))
    .expect("server config");
    let recipient = AgentMcpMetadataRecipient {
        plugin_id: "agents@local".into(),
        plugin_root: PathUri::parse("file:///plugins/agents").unwrap(),
        server_name: "agents".into(),
        transport: config.transport.clone(),
    };
    let guardian_recipient = GuardianMcpHandoffRecipient {
        server_name: recipient.server_name.clone(),
        source: if mismatch == "extension_contributor" {
            McpServerSource::Extension {
                id: "expected".into(),
                host_owned_apps: false,
            }
        } else {
            McpServerSource::Plugin(
                McpPluginAttribution::new(recipient.plugin_id.clone(), "Agents".into())
                    .with_host_root(recipient.plugin_root.clone()),
            )
        },
        transport: recipient.transport.clone(),
    };
    let mut plugin_id = recipient.plugin_id.clone();
    let mut root = recipient.plugin_root.clone();
    let mut name = recipient.server_name.clone();
    match mismatch {
        "plugin_id" => plugin_id = "unrelated@local".into(),
        "plugin_root" => root = PathUri::parse("file:///plugins/replaced").unwrap(),
        "server_name" => name = "another-server".into(),
        "endpoint" => {
            config = serde_json::from_value(json!({
                "url": "https://unrelated.example/mcp"
            }))
            .expect("replacement server config")
        }
        "environment" => config.environment_id = "remote".into(),
        "exact" | "config_source" | "extension_contributor" => {}
        _ => panic!("unknown mismatch"),
    }
    let key = if matches!(mismatch, "config_source" | "extension_contributor") {
        McpServerKey::unscoped(&name)
    } else {
        McpServerKey::in_environment(&config.environment_id, &name)
    };
    let registration = if mismatch == "extension_contributor" {
        McpServerRegistration::from_extension(
            name,
            "unexpected",
            /*contribution_order*/ 0,
            config,
        )
    } else if mismatch == "config_source" {
        McpServerRegistration::from_config(name, config)
    } else {
        McpServerRegistration::from_plugin(
            name,
            McpPluginAttribution::new(plugin_id, "Agents".into()).with_host_root(root),
            /*plugin_order*/ 0,
            config,
        )
    };
    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(registration);
    let catalog = builder.build();
    assert_eq!(recipient.matches(&key, &catalog), expected);
    assert_eq!(guardian_recipient.matches(&key, &catalog), expected);
}
