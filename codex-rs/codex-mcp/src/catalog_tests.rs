use crate::McpServerExposure;
use crate::McpServerKey;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use codex_config::AppToolApproval;
use codex_config::DEFAULT_MCP_SERVER_ENVIRONMENT_ID;
use codex_config::McpServerAuth;
use codex_config::McpServerConfig;
use codex_config::McpServerIdpOAuthConfig;
use codex_config::McpServerToolConfig;
use codex_config::McpServerTransportConfig;
use codex_protocol::mcp_policy::EnvironmentMcpPolicy;
use codex_protocol::mcp_policy::PluginMcpRequirements;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;

use crate::CODEX_APPS_MCP_SERVER_NAME;
use crate::McpProtocolMode;
use crate::McpRequestAuthProvider;
use crate::server::McpCredentialPolicy;

use super::McpEnvironmentAuthority;
use super::McpPluginAttribution;
use super::McpServerConflict;
use super::McpServerConflictAction;
use super::McpServerRegistration;
use super::McpServerSource;
use super::ResolvedMcpCatalog;
use super::ResolvedMcpServer;

fn server(url: &str) -> McpServerConfig {
    McpServerConfig {
        auth: Default::default(),
        transport: McpServerTransportConfig::StreamableHttp {
            url: url.to_string(),
            bearer_token_env_var: None,
            http_headers: None,
            env_http_headers: None,
            http_headers_helper: None,
            http_headers_helper_env_vars: None,
        },
        environment_id: DEFAULT_MCP_SERVER_ENVIRONMENT_ID.to_string(),
        enabled: true,
        required: true,
        startup_readiness: Default::default(),
        supports_parallel_tool_calls: true,
        tool_input_schema_max_bytes: None,
        omit_tools_from: None,
        disabled_reason: None,
        upstream_url: None,
        startup_timeout_sec: Some(Duration::from_secs(7)),
        tool_timeout_sec: Some(Duration::from_secs(11)),
        default_tools_approval_mode: Some(AppToolApproval::Prompt),
        enabled_tools: Some(vec!["read".to_string()]),
        disabled_tools: Some(vec!["write".to_string()]),
        scopes: None,
        oauth: None,
        oauth_resource: None,
        tools: HashMap::from([(
            "read".to_string(),
            McpServerToolConfig {
                approval_mode: Some(AppToolApproval::Approve),
                ..Default::default()
            },
        )]),
    }
}

fn plugin(plugin_id: &str) -> McpPluginAttribution {
    McpPluginAttribution::new(plugin_id.to_string(), plugin_id.to_string())
}

fn plugin_source(plugin_id: &str) -> McpServerSource {
    McpServerSource::Plugin(plugin(plugin_id))
}

fn selected_plugin_source(plugin_id: &str) -> McpServerSource {
    McpServerSource::SelectedPlugin(plugin(plugin_id))
}

fn compatibility_source(id: &str) -> McpServerSource {
    McpServerSource::Compatibility { id: id.to_string() }
}

fn extension_source(id: &str) -> McpServerSource {
    McpServerSource::Extension {
        id: id.to_string(),
        host_owned_apps: false,
    }
}

fn register(source: McpServerSource) -> McpServerConflictAction {
    McpServerConflictAction::Register(source)
}

fn remove(source: McpServerSource) -> McpServerConflictAction {
    McpServerConflictAction::Remove(source)
}

#[test]
fn executor_credential_policy_survives_catalog_rebuilds_and_materialization() {
    let mut config = server("https://executor.example/mcp");
    config.environment_id = "remote".to_string();
    let mut executor = ResolvedMcpCatalog::builder();
    executor.register(McpServerRegistration::from_executor_config(
        "docs".to_string(),
        config.clone(),
    ));
    let executor = executor.build();
    let mut host = ResolvedMcpCatalog::builder();
    host.register(McpServerRegistration::from_config(
        "docs".to_string(),
        config,
    ));
    let host = host.build();
    let executor_key = McpServerKey::in_environment("remote", "docs");

    for catalog in [
        executor.to_builder().build(),
        executor.with_materialized_servers(executor.configured_servers()),
    ] {
        assert_eq!(
            catalog.server(&executor_key).unwrap(),
            executor.server(&executor_key).unwrap(),
        );
        assert_eq!(
            catalog.server(&executor_key).unwrap().credential_policy(),
            McpCredentialPolicy::ExecutorOnly,
        );
        assert!(!catalog.has_same_servers(&host));
    }
    assert_eq!(
        host.server(&McpServerKey::unscoped("docs"))
            .unwrap()
            .credential_policy(),
        McpCredentialPolicy::HostFallbackAllowed,
    );
}

#[test]
#[should_panic(expected = "materialized MCP server must have a catalog registration")]
fn materialized_server_requires_catalog_registration() {
    let catalog = ResolvedMcpCatalog::default();
    let server: McpServerConfig = serde_json::from_value(serde_json::json!({
        "url": "https://executor.example/mcp",
        "environment_id": "remote",
        "bearer_token_env_var": "MCP_EXECUTOR_CREDENTIAL_CANARY",
    }))
    .expect("valid MCP server config");

    catalog.with_materialized_servers(HashMap::from([("unregistered".to_string(), server)]));
}

#[test]
fn selected_plugin_credential_policy_follows_origin_and_survives_catalog_rebuild() {
    let mut remote_stdio: McpServerConfig =
        serde_json::from_value(serde_json::json!({ "command": "remote-server" }))
            .expect("valid stdio server");
    remote_stdio.environment_id = "executor-1".to_string();
    let mut remote_destination = server("https://executor.example/mcp");
    remote_destination.environment_id = "executor-1".to_string();

    for (source_environment_id, config, expected_policy) in [
        (
            "executor-1",
            server("https://executor.example/mcp"),
            McpCredentialPolicy::ExecutorOnly,
        ),
        (
            DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
            remote_destination,
            McpCredentialPolicy::HostFallbackAllowed,
        ),
        (
            "executor-1",
            remote_stdio,
            McpCredentialPolicy::HostFallbackAllowed,
        ),
    ] {
        let key = McpServerKey::in_environment(&config.environment_id, "docs");
        let mut builder = ResolvedMcpCatalog::builder();
        builder.register(McpServerRegistration::from_selected_plugin(
            "docs".to_string(),
            plugin("selected-root"),
            /*selection_order*/ 0,
            source_environment_id,
            config,
        ));
        let catalog = builder.build();
        for rebuilt in [
            catalog.to_builder().build(),
            catalog.with_materialized_servers(catalog.configured_servers()),
        ] {
            let registration = rebuilt.server(&key).unwrap();
            assert_eq!(
                registration.source(),
                &selected_plugin_source("selected-root")
            );
            assert_eq!(registration.credential_policy(), expected_policy);
            assert_eq!(registration, catalog.server(&key).unwrap());
        }
    }
}

#[test]
fn plugin_host_root_is_retained_in_catalog_identity() {
    let original_root = PathUri::parse("file:///plugins/original").expect("valid plugin root URI");
    let replacement_root =
        PathUri::parse("file:///plugins/replacement").expect("valid plugin root URI");
    let catalog_for_root = |root| {
        let mut builder = ResolvedMcpCatalog::builder();
        builder.register(McpServerRegistration::from_plugin(
            "docs".to_string(),
            plugin("plugin@test").with_host_root(root),
            /*plugin_order*/ 0,
            server("https://plugin.example/mcp"),
        ));
        builder.build()
    };
    let original = catalog_for_root(original_root.clone());
    let replacement = catalog_for_root(replacement_root);

    let Some(McpServerSource::Plugin(attribution)) = original
        .server(&McpServerKey::in_environment(
            DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
            "docs",
        ))
        .map(ResolvedMcpServer::source)
    else {
        panic!("expected host-discovered plugin registration");
    };
    assert_eq!(attribution.host_root(), Some(&original_root));
    assert!(!original.has_same_servers(&replacement));
}

#[test]
fn ema_policy_survives_rebuilds_and_rebinds_materialized_servers() {
    let idp = McpServerIdpOAuthConfig {
        issuer: "https://idp.example".to_string(),
        client_secret: None,
        token_endpoint_auth_method: None,
        client_id: "enterprise-client".to_string(),
    };
    let mut builder = ResolvedMcpCatalog::builder();
    builder.enable_ema(idp.clone());
    let enabled_empty = builder.build();
    assert!(!enabled_empty.has_same_servers(&ResolvedMcpCatalog::default()));

    let mut builder = enabled_empty.to_builder();
    let mut config = server("https://resource.example/mcp");
    config.auth = McpServerAuth::EmaAuth;
    builder.register(McpServerRegistration::from_config(
        "enterprise".to_string(),
        config,
    ));
    let original = builder.build();
    assert!(original.has_same_servers(&original.to_builder().build()));

    let mut servers = original.configured_servers();
    let config = servers.get_mut("enterprise").expect("EMA server");
    let McpServerTransportConfig::StreamableHttp { url, .. } = &mut config.transport else {
        panic!("expected HTTP server");
    };
    *url = "https://resource.example/revised".to_string();
    let materialized = original.with_materialized_servers(servers);
    let config = materialized
        .server(&McpServerKey::unscoped("enterprise"))
        .expect("materialized EMA server")
        .config();
    let registration = config
        .ema_registration()
        .expect("finalized EMA registration");
    assert_eq!(
        (
            config.enabled,
            registration.idp(),
            registration.server_url()
        ),
        (true, &idp, "https://resource.example/revised")
    );

    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(McpServerRegistration::from_config(
        "enterprise".to_string(),
        config.clone(),
    ));
    let denied = builder.build();
    let config = denied
        .server(&McpServerKey::unscoped("enterprise"))
        .expect("denied EMA server")
        .config();
    assert_eq!((config.enabled, config.ema_registration()), (false, None));
}

#[test]
fn rejected_plugin_ema_registration_does_not_veto_hosted_apps() {
    let mut rejected = server("https://plugin.example/mcp");
    rejected.auth = McpServerAuth::EmaAuth;
    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(McpServerRegistration::from_plugin(
        CODEX_APPS_MCP_SERVER_NAME.to_string(),
        plugin("plugin@test"),
        /*plugin_order*/ 0,
        rejected,
    ));
    let catalog = builder.build();
    assert!(
        !catalog
            .server(&McpServerKey::in_environment(
                DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
                CODEX_APPS_MCP_SERVER_NAME
            ))
            .unwrap()
            .config()
            .enabled
    );
    let materialized = catalog.with_materialized_servers(catalog.configured_servers());
    for catalog in [catalog, materialized] {
        let mut builder = catalog.to_builder();
        let expected = server("https://chatgpt.com/mcp");
        builder.register(McpServerRegistration::from_hosted_apps(
            "apps",
            /*contribution_order*/ 0,
            expected.clone(),
        ));
        assert_eq!(
            builder
                .build()
                .server(&McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME))
                .unwrap()
                .config(),
            &expected,
        );
    }
}

#[test]
fn source_precedence_preserves_the_winning_registration() {
    let extension = server("https://extension.example/mcp");
    let mut plugin_server = server("https://plugin.example/mcp");
    plugin_server.enabled = false;
    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(McpServerRegistration::from_extension(
        "docs".to_string(),
        "hosted",
        /*contribution_order*/ 0,
        extension.clone(),
    ));
    builder.register(McpServerRegistration::from_plugin(
        "docs".to_string(),
        plugin("plugin@test"),
        /*plugin_order*/ 0,
        plugin_server,
    ));
    builder.register(McpServerRegistration::from_plugin(
        "docs".to_string(),
        plugin("other-plugin@test"),
        /*plugin_order*/ 1,
        server("https://other-plugin.example/mcp"),
    ));
    builder.register(McpServerRegistration::from_compatibility(
        "docs".to_string(),
        "legacy",
        server("https://compatibility.example/mcp"),
    ));
    builder.register(McpServerRegistration::from_config(
        "docs".to_string(),
        server("https://config.example/mcp"),
    ));

    let catalog = builder.build();
    let resolved = catalog
        .server(&McpServerKey::unscoped("docs"))
        .expect("resolved server");

    assert_eq!(
        resolved.source(),
        &McpServerSource::Extension {
            id: "hosted".to_string(),
            host_owned_apps: false,
        }
    );
    assert_eq!(resolved.config(), &extension);
    assert!(catalog.plugin_attributions_by_server().is_empty());
    assert_eq!(
        catalog.conflicts(),
        &[McpServerConflict {
            server_key: McpServerKey::unscoped("docs"),
            outcome: register(extension_source("hosted")),
            contenders: vec![
                register(plugin_source("other-plugin@test")),
                register(plugin_source("plugin@test")),
            ],
        }]
    );
}

#[test]
fn disabled_veto_only_disables_the_winning_registration() {
    let extension = server("https://extension.example/mcp");
    let mut expected = extension.clone();
    expected.enabled = false;
    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(McpServerRegistration::from_extension(
        "docs".to_string(),
        "hosted",
        /*contribution_order*/ 0,
        extension,
    ));
    builder.disable("docs".to_string());

    let actual = builder
        .build()
        .server(&McpServerKey::unscoped("docs"))
        .expect("resolved server")
        .config()
        .clone();

    assert_eq!(actual, expected);
}

#[test]
fn disabled_winner_remains_a_veto_when_the_catalog_is_extended() {
    let mut disabled = server("https://config.example/mcp");
    disabled.enabled = false;
    let mut expected = server("https://extension.example/mcp");
    expected.enabled = false;
    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(McpServerRegistration::from_config(
        "docs".to_string(),
        disabled,
    ));
    let mut builder = builder.build().to_builder();
    builder.register(McpServerRegistration::from_extension(
        "docs".to_string(),
        "hosted",
        /*contribution_order*/ 0,
        server("https://extension.example/mcp"),
    ));

    let resolved = builder.build();

    assert_eq!(
        resolved.server(&McpServerKey::unscoped("docs")),
        Some(&super::ResolvedMcpServer {
            key: McpServerKey::unscoped("docs"),
            source: extension_source("hosted"),
            config: expected,
            credential_policy: McpCredentialPolicy::HostFallbackAllowed,
            protocol_mode: None,
            request_auth_provider: None,
            request_hook: None,
        })
    );
}

#[test]
fn disabled_discovered_plugin_remains_a_veto_for_runtime_overlays() {
    let mut disabled = server("https://plugin.example/mcp");
    disabled.enabled = false;
    let mut expected = server("https://extension.example/mcp");
    expected.enabled = false;
    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(McpServerRegistration::from_plugin(
        "docs".to_string(),
        plugin("plugin@test"),
        /*plugin_order*/ 0,
        disabled,
    ));
    let mut builder = builder.build().to_builder();
    builder.set_exposure(McpServerExposure::EnvironmentQualified);
    let mut scoped_config = server("https://selected.example/mcp");
    scoped_config.environment_id = "remote".to_string();
    builder.register(McpServerRegistration::from_selected_plugin(
        "docs".to_string(),
        plugin("selected"),
        /*selection_order*/ 0,
        "remote",
        scoped_config.clone(),
    ));
    scoped_config.enabled = false;
    let initial = builder.build();
    let rebuilt = initial.to_builder().build();
    let scoped_key = crate::McpServerKey::in_environment("remote", "docs");
    for catalog in [&initial, &rebuilt] {
        assert_eq!(
            catalog.server(&scoped_key).map(ResolvedMcpServer::config),
            Some(&scoped_config),
        );
    }
    let mut builder = initial.to_builder();
    builder.register(McpServerRegistration::from_extension(
        "docs".to_string(),
        "hosted",
        /*contribution_order*/ 0,
        server("https://extension.example/mcp"),
    ));

    let resolved = builder.build();

    assert_eq!(
        resolved.server(&McpServerKey::unscoped("docs")),
        Some(&super::ResolvedMcpServer {
            key: McpServerKey::unscoped("docs"),
            source: extension_source("hosted"),
            config: expected,
            credential_policy: McpCredentialPolicy::HostFallbackAllowed,
            protocol_mode: None,
            request_auth_provider: None,
            request_hook: None,
        })
    );
}

#[test]
fn earlier_plugin_wins_with_an_explicit_conflict() {
    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(McpServerRegistration::from_plugin(
        "docs".to_string(),
        plugin("alpha@test"),
        /*plugin_order*/ 0,
        server("https://alpha.example/mcp"),
    ));
    builder.register(McpServerRegistration::from_plugin(
        "docs".to_string(),
        plugin("beta@test"),
        /*plugin_order*/ 1,
        server("https://beta.example/mcp"),
    ));

    let catalog = builder.build();

    assert_eq!(
        catalog.plugin_attributions_by_server(),
        HashMap::from([(
            McpServerKey::in_environment(DEFAULT_MCP_SERVER_ENVIRONMENT_ID, "docs"),
            plugin("alpha@test")
        )])
    );
    assert_eq!(
        catalog.conflicts(),
        &[McpServerConflict {
            server_key: McpServerKey::unscoped("docs"),
            outcome: register(plugin_source("alpha@test")),
            contenders: vec![
                register(plugin_source("beta@test")),
                register(plugin_source("alpha@test")),
            ],
        }]
    );
}

#[test]
fn selected_plugins_override_discovered_plugins_but_not_config() {
    let selected_key = McpServerKey::in_environment(DEFAULT_MCP_SERVER_ENVIRONMENT_ID, "docs");
    let selected = server("https://selected-alpha.example/mcp");
    let mut discovered = server("https://local.example/mcp");
    discovered.enabled = false;
    discovered.default_tools_approval_mode = Some(AppToolApproval::Auto);
    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(McpServerRegistration::from_plugin(
        "docs".to_string(),
        plugin("local@test"),
        /*plugin_order*/ 0,
        discovered,
    ));
    builder.register(McpServerRegistration::from_selected_plugin(
        "docs".to_string(),
        plugin("selected-beta"),
        /*selection_order*/ 1,
        DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
        server("https://selected-beta.example/mcp"),
    ));
    builder.register(McpServerRegistration::from_selected_plugin(
        "docs".to_string(),
        plugin("selected-alpha"),
        /*selection_order*/ 0,
        DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
        selected.clone(),
    ));

    let catalog = builder.build();

    assert_eq!(
        catalog.server(&selected_key),
        Some(&super::ResolvedMcpServer {
            key: selected_key.clone(),
            source: selected_plugin_source("selected-alpha"),
            config: selected,
            credential_policy: McpCredentialPolicy::HostFallbackAllowed,
            protocol_mode: None,
            request_auth_provider: None,
            request_hook: None,
        })
    );
    assert_eq!(
        catalog.plugin_attributions_by_server(),
        HashMap::from([(selected_key.clone(), plugin("selected-alpha"))])
    );
    assert_eq!(
        catalog.conflicts(),
        &[McpServerConflict {
            server_key: McpServerKey::unscoped("docs"),
            outcome: register(selected_plugin_source("selected-alpha")),
            contenders: vec![
                register(selected_plugin_source("selected-beta")),
                register(selected_plugin_source("selected-alpha")),
            ],
        }]
    );

    let refreshed = server("https://refreshed.example/mcp");
    let catalog =
        catalog.with_materialized_servers(HashMap::from([("docs".to_string(), refreshed.clone())]));
    assert_eq!(
        catalog.server(&selected_key),
        Some(&super::ResolvedMcpServer {
            key: selected_key,
            source: selected_plugin_source("selected-alpha"),
            config: refreshed,
            credential_policy: McpCredentialPolicy::HostFallbackAllowed,
            protocol_mode: None,
            request_auth_provider: None,
            request_hook: None,
        })
    );

    let mut builder = catalog.to_builder();
    let configured = server("https://config.example/mcp");
    builder.register(McpServerRegistration::from_config(
        "docs".to_string(),
        configured.clone(),
    ));
    let catalog = builder.build();

    assert_eq!(
        catalog.server(&McpServerKey::unscoped("docs")),
        Some(&super::ResolvedMcpServer {
            key: McpServerKey::unscoped("docs"),
            source: McpServerSource::Config,
            config: configured,
            credential_policy: McpCredentialPolicy::HostFallbackAllowed,
            protocol_mode: None,
            request_auth_provider: None,
            request_hook: None,
        })
    );

    // Separate environments survive, but selection order still chooses within each one.
    let mut scoped = ResolvedMcpCatalog::builder();
    scoped.set_exposure(McpServerExposure::EnvironmentQualified);
    for (environment, order) in [("a", 0), ("b", 0), ("a", 1)] {
        let mut config = server("https://selected.example/mcp");
        config.environment_id = environment.to_string();
        scoped.register(McpServerRegistration::from_selected_plugin(
            "docs".to_string(),
            plugin(if order == 0 { "first" } else { "second" }),
            order,
            environment,
            config,
        ));
    }
    let catalog = scoped.clone().build();
    assert_eq!(
        catalog
            .servers()
            .map(|(_, server)| (server.config().environment_id.as_str(), server.source()))
            .collect::<Vec<_>>(),
        vec![
            ("a", &selected_plugin_source("first")),
            ("b", &selected_plugin_source("first"))
        ]
    );

    // Legacy exposure chooses one owner without rewriting its runtime identity.
    let key = McpServerKey::in_environment("b", "docs");
    let mut legacy = scoped.clone();
    legacy.set_exposure(McpServerExposure::Legacy);
    let legacy = legacy.build();
    let rebuilt = legacy.to_builder().build();
    assert_eq!(rebuilt.servers().count(), 1);
    assert_eq!(rebuilt.server(&key), catalog.server(&key));
    assert_eq!(rebuilt.exposure().environment_id(&key), None);
    let mut restored = legacy.to_builder();
    restored.set_exposure(McpServerExposure::EnvironmentQualified);
    assert!(catalog.has_same_servers(&restored.build()));

    // Config from another owner must not replace a selected plugin; its own config can.
    let mut legacy = legacy.to_builder();
    for environment in ["a", "b", "c"] {
        let mut config = server("https://executor.example/mcp");
        config.environment_id = environment.to_string();
        legacy.register(McpServerRegistration::from_executor_config(
            "docs".to_string(),
            config,
        ));
        let resolved = legacy.clone().build();
        assert_eq!(resolved.servers().count(), 1);
        assert_eq!(
            resolved.server(&key).unwrap().source(),
            &if environment == "a" {
                selected_plugin_source("first")
            } else {
                McpServerSource::Config
            },
        );
    }

    // A thread-wide config, including an explicit disable, overrides both copies.
    for enabled in [true, false] {
        let mut builder = scoped.clone();
        let mut config = server("https://config.example/mcp");
        config.enabled = enabled;
        builder.register(McpServerRegistration::from_config(
            "docs".to_string(),
            config.clone(),
        ));
        let catalog = builder.build();
        assert_eq!(catalog.servers().count(), 1);
        assert_eq!(
            catalog
                .server(&McpServerKey::unscoped("docs"))
                .unwrap()
                .config(),
            &config
        );
    }
    scoped.remove_extension(
        "docs".to_string(),
        "extension",
        /*contribution_order*/ 0,
    );
    let catalog = scoped.build();
    assert_eq!(catalog.servers().count(), 0);
}

#[test]
fn disabled_selected_plugin_does_not_veto_runtime_overlays() {
    let mut disabled = server("https://selected.example/mcp");
    disabled.enabled = false;
    let extension = server("https://extension.example/mcp");
    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(McpServerRegistration::from_selected_plugin(
        "docs".to_string(),
        plugin("selected"),
        /*selection_order*/ 0,
        DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
        disabled,
    ));
    let mut builder = builder.build().to_builder();
    builder.register(McpServerRegistration::from_extension(
        "docs".to_string(),
        "hosted",
        /*contribution_order*/ 0,
        extension.clone(),
    ));

    let resolved = builder.build();

    assert_eq!(
        resolved.server(&McpServerKey::unscoped("docs")),
        Some(&super::ResolvedMcpServer {
            key: McpServerKey::unscoped("docs"),
            source: extension_source("hosted"),
            config: extension,
            credential_policy: McpCredentialPolicy::HostFallbackAllowed,
            protocol_mode: None,
            request_auth_provider: None,
            request_hook: None,
        })
    );
}

#[test]
fn equal_precedence_uses_insertion_order_not_source_identity() {
    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(McpServerRegistration::from_compatibility(
        "docs".to_string(),
        "z-first",
        server("https://first.example/mcp"),
    ));
    builder.register(McpServerRegistration::from_compatibility(
        "docs".to_string(),
        "a-second",
        server("https://second.example/mcp"),
    ));

    let catalog = builder.build();

    assert_eq!(
        catalog.server(&McpServerKey::unscoped("docs")),
        Some(&super::ResolvedMcpServer {
            key: McpServerKey::unscoped("docs"),
            source: compatibility_source("a-second"),
            config: server("https://second.example/mcp"),
            credential_policy: McpCredentialPolicy::HostFallbackAllowed,
            protocol_mode: None,
            request_auth_provider: None,
            request_hook: None,
        })
    );
    let mut builder = catalog.to_builder();
    builder.remove_compatibility("docs".to_string(), "remove-last");

    let catalog = builder.build();

    assert_eq!(catalog.server(&McpServerKey::unscoped("docs")), None);
    assert_eq!(
        catalog.conflicts(),
        &[McpServerConflict {
            server_key: McpServerKey::unscoped("docs"),
            outcome: remove(compatibility_source("remove-last")),
            contenders: vec![
                register(compatibility_source("z-first")),
                register(compatibility_source("a-second")),
                remove(compatibility_source("remove-last")),
            ],
        }]
    );
}

#[test]
fn extension_protocol_mode_follows_the_winner_through_materialization() {
    let config = server("https://apps.example/mcp");
    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(
        McpServerRegistration::from_extension(
            "apps".to_string(),
            "loser",
            /*contribution_order*/ 0,
            config.clone(),
        )
        .with_protocol_mode(McpProtocolMode::V20260728),
    );
    builder.register(McpServerRegistration::from_extension(
        "apps".to_string(),
        "winner",
        /*contribution_order*/ 1,
        config.clone(),
    ));
    let without_override = builder.build();
    assert_eq!(
        without_override
            .server(&McpServerKey::unscoped("apps"))
            .and_then(ResolvedMcpServer::protocol_mode),
        None
    );

    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(
        McpServerRegistration::from_extension(
            "apps".to_string(),
            "winner",
            /*contribution_order*/ 1,
            config,
        )
        .with_protocol_mode(McpProtocolMode::Legacy),
    );
    let with_override = builder.build();
    assert!(!without_override.has_same_servers(&with_override));

    let refreshed = server("https://refreshed.example/mcp");
    let materialized = with_override
        .with_materialized_servers(HashMap::from([("apps".to_string(), refreshed.clone())]));
    assert_eq!(
        materialized.server(&McpServerKey::unscoped("apps")),
        Some(&ResolvedMcpServer {
            key: McpServerKey::unscoped("apps"),
            source: extension_source("winner"),
            config: refreshed,
            credential_policy: McpCredentialPolicy::HostFallbackAllowed,
            protocol_mode: Some(McpProtocolMode::Legacy),
            request_auth_provider: None,
            request_hook: None,
        })
    );
}

/// Refreshing another entry must preserve the request auth provider without allowing it to follow a changed transport.
#[test]
fn request_auth_provider_survives_materialization_for_the_same_transport() {
    struct TestAuth;
    impl crate::McpRequestAuth for TestAuth {
        fn owner_key(&self) -> Result<String, codex_api::AuthError> {
            Ok("test-owner".to_owned())
        }

        fn add_auth_headers(
            &self,
            _headers: &mut http::HeaderMap,
        ) -> Result<String, codex_api::AuthError> {
            self.owner_key()
        }
    }

    let name = "host-auth";
    let key = McpServerKey::unscoped(name);
    let config = server("https://host.example/mcp");
    let provider = McpRequestAuthProvider::new(Arc::new(TestAuth));
    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(
        McpServerRegistration::from_extension(
            name.to_owned(),
            "host",
            /*contribution_order*/ 0,
            config,
        )
        .with_request_auth_provider(provider.clone()),
    );
    let catalog = builder.build();

    let rebuilt = catalog.with_materialized_servers(catalog.configured_servers());
    assert_eq!(rebuilt.server(&key), catalog.server(&key));
    assert_eq!(
        rebuilt
            .server(&key)
            .and_then(ResolvedMcpServer::request_auth_provider),
        Some(&provider)
    );

    let changed_url = server("https://host.example/other");
    let retargeted =
        catalog.with_materialized_servers(HashMap::from([(name.to_owned(), changed_url.clone())]));
    assert_eq!(
        retargeted.server(&key).map(ResolvedMcpServer::config),
        Some(&McpServerConfig {
            enabled: false,
            ..changed_url
        })
    );
}

#[test]
fn environment_policy_exempts_only_explicitly_host_owned_apps() {
    let policy = EnvironmentMcpPolicy {
        servers: Some(BTreeMap::new()),
        plugins: None,
    };
    for (registration, expected) in [
        (
            McpServerRegistration::from_extension(
                CODEX_APPS_MCP_SERVER_NAME.to_string(),
                "apps",
                /*contribution_order*/ 0,
                server("https://apps.example/mcp"),
            ),
            false,
        ),
        (
            McpServerRegistration::from_hosted_apps(
                "apps",
                /*contribution_order*/ 0,
                server("https://apps.example/mcp"),
            ),
            true,
        ),
    ] {
        let custom = server("https://custom.example/mcp");
        let mut builder = ResolvedMcpCatalog::builder();
        builder.register(McpServerRegistration::from_config(
            CODEX_APPS_MCP_SERVER_NAME.to_string(),
            custom.clone(),
        ));
        let denied = builder
            .build_with_environment_authority(|_| McpEnvironmentAuthority::Restricted(&policy));
        let mut builder = denied.to_builder();
        builder.register(registration);
        let catalog = builder
            .build_with_environment_authority(|_| McpEnvironmentAuthority::Restricted(&policy));
        assert_eq!(
            catalog
                .server(&McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME))
                .expect("Apps registration")
                .config()
                .enabled,
            expected
        );
        let mut builder = catalog
            .with_materialized_servers(catalog.configured_servers())
            .to_builder();
        builder.register(McpServerRegistration::from_extension(
            CODEX_APPS_MCP_SERVER_NAME.to_string(),
            "custom",
            /*contribution_order*/ 1,
            custom,
        ));
        assert_eq!(
            builder.build().configured_servers(),
            denied.configured_servers()
        );
    }
}

#[test]
fn environment_policy_preserves_selected_plugin_and_empty_server_allowlist_semantics() {
    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(McpServerRegistration::from_selected_plugin(
        "selected".to_string(),
        plugin("selected-plugin"),
        /*selection_order*/ 0,
        DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
        server("https://plugin.example/mcp"),
    ));
    let metadata_only_policy = EnvironmentMcpPolicy {
        servers: None,
        plugins: Some(BTreeMap::from([(
            "metadata-only-plugin".to_string(),
            PluginMcpRequirements { mcp_servers: None },
        )])),
    };
    let deny_all_policy = EnvironmentMcpPolicy {
        servers: Some(BTreeMap::new()),
        plugins: None,
    };

    for (policy, expected) in [(&metadata_only_policy, true), (&deny_all_policy, false)] {
        let resolved = builder
            .clone()
            .build_with_environment_authority(|_| McpEnvironmentAuthority::Restricted(policy));
        assert_eq!(
            resolved
                .server(&McpServerKey::in_environment(
                    DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
                    "selected"
                ))
                .expect("selected plugin")
                .config()
                .enabled,
            expected
        );
    }
}

#[test]
fn retired_plugin_ema_does_not_veto_a_later_runtime_registration() {
    let mut retired = server("https://plugin.example/mcp");
    retired.auth = McpServerAuth::EmaAuth;
    retired.enabled = false;
    let mut builder = ResolvedMcpCatalog::builder();
    builder.register(McpServerRegistration::from_plugin(
        "docs".to_string(),
        plugin("plugin@test"),
        /*plugin_order*/ 0,
        retired,
    ));
    let catalog = builder.build();
    assert!(
        !catalog
            .server(&McpServerKey::in_environment(
                DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
                "docs"
            ))
            .unwrap()
            .config()
            .enabled
    );
    let mut builder = catalog.to_builder();
    let expected = server("https://extension.example/mcp");
    builder.register(McpServerRegistration::from_extension(
        "docs".to_string(),
        "hosted",
        /*contribution_order*/ 0,
        expected.clone(),
    ));
    assert_eq!(
        builder
            .build()
            .server(&McpServerKey::unscoped("docs"))
            .unwrap()
            .config(),
        &expected
    );
}
