use anyhow::Context;
use codex_config::AppToolApproval;
use codex_config::McpServerToolConfig;
use codex_config::test_support::CloudConfigBundleFixture;
use codex_core::EnvironmentConfig;
use codex_core::config::Config;
use codex_core::config::ConfigBuilder;
use codex_core::windows_sandbox::WindowsSandboxLevelExt;
use codex_core_plugins::ExecutorPluginProvider;
use codex_core_plugins::PluginCatalog;
use codex_core_plugins::PluginCatalogEntry;
use codex_core_plugins::PluginIdentity;
use codex_core_plugins::PluginListQuery;
use codex_core_plugins::PluginProvider;
use codex_core_plugins::PluginProviderError;
use codex_core_plugins::PluginProviderFuture;
use codex_core_plugins::PluginSourceLocation;
use codex_exec_server::CapabilityRootDiscovery;
use codex_exec_server::EnvironmentManager;
use codex_exec_server::ExecutorCapabilityDiscoveryCache;
use codex_exec_server::ExecutorCapabilityDiscoverySnapshot;
use codex_exec_server::FileSystemSandboxContext;
use codex_exec_server::LOCAL_ENVIRONMENT_ID;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::McpServerContributionContext;
use codex_extension_api::SelectedPluginContribution;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_mcp_extension::PluginProviders;
use codex_mcp_extension::PluginsThreadState;
use codex_mcp_extension::install_plugin_providers;
use codex_protocol::capabilities::CapabilityRootLocation;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::models::PermissionProfileSnapshot;
use codex_utils_path_uri::PathUri;
use core_test_support::apps_test_server::AppsTestServer;
use core_test_support::apps_test_server::recorded_apps_tool_calls;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::run_test_with_large_stack;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Debug, PartialEq, Eq)]
struct ContributionSummary {
    name: String,
    plugin_id: String,
    plugin_display_name: String,
    source_environment_id: String,
    selection_order: usize,
    enabled: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct PackageSummary {
    plugin_id: String,
    plugin_display_name: String,
    source_environment_id: String,
    connector_ids: Vec<String>,
}

#[tokio::test]
async fn selected_plugin_servers_use_managed_requirements_for_the_selected_root_id() -> TestResult {
    let codex_home = tempfile::tempdir()?;
    let plugin_root = tempfile::tempdir()?;
    std::fs::create_dir_all(plugin_root.path().join(".codex-plugin"))?;
    std::fs::write(
        plugin_root.path().join(".codex-plugin/plugin.json"),
        r#"{"name":"different-manifest-name","interface":{"displayName":"Selected Demo"}}"#,
    )?;
    std::fs::write(
        plugin_root.path().join(".mcp.json"),
        r#"{
  "mcpServers": {
    "allowed": {"command":"allowed-command"},
    "mismatched": {"command":"wrong-command"},
    "unlisted": {"command":"unlisted-command"}
  }
}"#,
    )?;
    std::fs::write(
        codex_home.path().join("config.toml"),
        "[plugins.\"selected-root\".mcp_servers.mismatched]\nenabled = true\n[plugins.\"selected-root\".mcp_servers.unlisted]\nenabled = true",
    )?;
    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .cloud_config_bundle(
            CloudConfigBundleFixture::loader_with_enterprise_requirement(
                r#"
[plugins."selected-root".mcp_servers.allowed.identity]
command = "allowed-command"

[plugins."selected-root".mcp_servers.mismatched.identity]
command = "expected-command"
"#,
            ),
        )
        .build()
        .await?;

    let contributions = selected_plugin_contributions(&config, plugin_root.path()).await?;

    assert_eq!(
        contributions,
        vec![
            ContributionSummary {
                name: "allowed".to_string(),
                plugin_id: "selected-root".to_string(),
                plugin_display_name: "Selected Demo".to_string(),
                source_environment_id: LOCAL_ENVIRONMENT_ID.to_string(),
                selection_order: 0,
                enabled: true,
            },
            ContributionSummary {
                name: "mismatched".to_string(),
                plugin_id: "selected-root".to_string(),
                plugin_display_name: "Selected Demo".to_string(),
                source_environment_id: LOCAL_ENVIRONMENT_ID.to_string(),
                selection_order: 0,
                enabled: false,
            },
            ContributionSummary {
                name: "unlisted".to_string(),
                plugin_id: "selected-root".to_string(),
                plugin_display_name: "Selected Demo".to_string(),
                source_environment_id: LOCAL_ENVIRONMENT_ID.to_string(),
                selection_order: 0,
                enabled: false,
            },
        ]
    );
    Ok(())
}

#[tokio::test]
async fn selected_plugin_package_is_contributed_without_servers_or_connectors() -> TestResult {
    let codex_home = tempfile::tempdir()?;
    let plugin_root = tempfile::tempdir()?;
    std::fs::create_dir_all(plugin_root.path().join(".codex-plugin"))?;
    std::fs::create_dir_all(plugin_root.path().join("skills/deploy"))?;
    std::fs::write(
        plugin_root.path().join(".codex-plugin/plugin.json"),
        r#"{"name":"skill-only","interface":{"displayName":"Skill Only"}}"#,
    )?;
    std::fs::write(
        plugin_root.path().join("skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Deploy the project.\n---\n",
    )?;
    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .build()
        .await?;

    let contributions = raw_selected_plugin_contributions(&config, plugin_root.path()).await?;
    let package = contributions
        .into_iter()
        .next()
        .map(|(_, plugin_id, contribution)| PackageSummary {
            plugin_id,
            plugin_display_name: contribution.plugin_display_name,
            source_environment_id: contribution.source_environment_id,
            connector_ids: contribution.connector_ids,
        });

    assert_eq!(
        package,
        Some(PackageSummary {
            plugin_id: "selected-root".to_string(),
            plugin_display_name: "Skill Only".to_string(),
            source_environment_id: LOCAL_ENVIRONMENT_ID.to_string(),
            connector_ids: Vec::new(),
        })
    );
    Ok(())
}

#[tokio::test]
async fn denied_malformed_plugin_retains_identity_without_capabilities() -> TestResult {
    let default_off = "[plugins._default]\nenabled = false\n";
    for (manifest, discovery_enabled, expected_denied) in [
        (Some(b"{".as_slice()), false, true),
        (None, false, false),
        (None, true, false),
        (
            Some(br#"{"name":"denied","mcpServers":{"unexpected":{"command":"unexpected-command"}}}"#.as_slice()),
            true,
            true,
        ),
        (Some(b"{".as_slice()), true, true),
        (Some(b"\xff".as_slice()), true, true),
    ] {
        let codex_home = tempfile::tempdir()?;
        let plugin_root = tempfile::tempdir()?;
        let skills_root = plugin_root.path().join("skills");
        fs::create_dir_all(&skills_root)?;
        if let Some(manifest) = manifest {
            fs::create_dir_all(plugin_root.path().join(".codex-plugin"))?;
            fs::write(plugin_root.path().join(".codex-plugin/plugin.json"), manifest)?;
        } else {
            // A nested package does not own its containing skill root.
            fs::create_dir_all(plugin_root.path().join("nested/.codex-plugin"))?;
            fs::write(
                plugin_root.path().join("nested/.codex-plugin/plugin.json"),
                r#"{"name":"nested"}"#,
            )?;
        }
        fs::write(codex_home.path().join("config.toml"), default_off)?;
        let mut config = ConfigBuilder::default()
            .codex_home(codex_home.path().to_path_buf())
            .fallback_cwd(Some(codex_home.path().to_path_buf()))
            .build()
            .await?;
        config.features.set_enabled(Feature::ExecutorCapabilityDiscovery, discovery_enabled)?;

        let expected = if expected_denied {
            vec![(
                ("selected-root".to_string(), "selected-root".to_string()),
                Vec::new(),
                Vec::new(),
            )]
        } else {
            Vec::new()
        };
        for selected_root in [plugin_root.path(), skills_root.as_path()] {
            let contributions = raw_selected_plugin_contributions(&config, selected_root).await?;
            assert_eq!(
                contributions
                    .into_iter()
                    .map(|(root_id, plugin_id, contribution)| (
                        (root_id, plugin_id),
                        contribution.servers,
                        contribution.connector_ids,
                    ))
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn selected_root_ownership_retries_errors_and_caches_success() -> TestResult {
    let codex_home = tempfile::tempdir()?;
    let plugin_root = tempfile::tempdir()?;
    let standalone_root = tempfile::tempdir()?;
    let skills_root = plugin_root.path().join("skills");
    fs::create_dir_all(&skills_root)?;
    fs::create_dir_all(plugin_root.path().join(".codex-plugin"))?;
    let manifest = plugin_root.path().join(".codex-plugin/plugin.json");
    fs::write(&manifest, r#"{"name":"example"}"#)?;
    fs::write(plugin_root.path().join(".mcp.json"), "{")?;
    let selected_roots = [
        ("selected-root", plugin_root.path()),
        ("owned-subfolder", skills_root.as_path()),
        ("standalone", standalone_root.path()),
    ]
    .into_iter()
    .map(|(id, path)| {
        Ok(SelectedCapabilityRoot {
            id: id.to_string(),
            location: CapabilityRootLocation::Environment {
                environment_id: LOCAL_ENVIRONMENT_ID.to_string(),
                path: PathUri::from_host_native_path(path)?,
            },
        })
    })
    .collect::<anyhow::Result<Vec<_>>>()?;
    let mut builder = ExtensionRegistryBuilder::new();
    codex_mcp_extension::install_plugins(
        &mut builder,
        Arc::new(EnvironmentManager::default_for_tests()),
    );
    let registry = builder.build();
    let thread_init = ExtensionDataInit::new();
    let thread_store = ExtensionData::new_with_init("test-thread", thread_init.clone());
    let default_off = "[plugins._default]\nenabled = false\n";
    let standalone = &selected_roots[2];
    let CapabilityRootLocation::Environment { path, .. } = &standalone.location;
    let sandbox_contexts = HashMap::from([(
        LOCAL_ENVIRONMENT_ID.to_string(),
        FileSystemSandboxContext::from_permission_profile(Default::default(), path.clone()),
    )]);

    for (phase, enabled_root, expected) in [
        (0, None, vec![("standalone", vec![])]),
        (1, None, vec![("standalone", vec![])]),
        (2, Some("owned-subfolder"), vec![("selected-root", vec![])]),
        (
            3,
            None,
            vec![("selected-root", vec![]), ("owned-subfolder", vec![])],
        ),
        (
            4,
            None,
            vec![("selected-root", vec![]), ("owned-subfolder", vec![])],
        ),
        (
            5,
            Some("selected-root"),
            vec![
                ("selected-root", vec!["probe"]),
                ("owned-subfolder", vec![]),
            ],
        ),
    ] {
        if phase == 4 {
            // Stable ownership must survive refresh without probing these files again.
            fs::remove_file(&manifest)?;
            fs::create_dir_all(standalone_root.path().join(".codex-plugin"))?;
            fs::write(
                standalone_root.path().join(".codex-plugin/plugin.json"),
                "{",
            )?;
        } else if phase == 5 {
            fs::write(&manifest, r#"{"name":"example"}"#)?;
            fs::write(
                plugin_root.path().join(".mcp.json"),
                r#"{"mcpServers":{"probe":{"command":"probe-command"}}}"#,
            )?;
            fs::remove_file(standalone_root.path().join(".codex-plugin/plugin.json"))?;
        }
        let policy = enabled_root.map_or_else(
            || default_off.to_string(),
            |id| format!("{default_off}[plugins.{id}]\nenabled = true\n"),
        );
        fs::write(codex_home.path().join("config.toml"), policy)?;
        let config = ConfigBuilder::default()
            .codex_home(codex_home.path().to_path_buf())
            .fallback_cwd(Some(codex_home.path().to_path_buf()))
            .build()
            .await?;
        // Neither incomplete nor legacy complete discovery proves that a marker is absent.
        // The scoped metadata probe fails here; later readable roots must retry ownership.
        let discovery = (phase < 2).then(|| {
            ExecutorCapabilityDiscoverySnapshot::new(
                std::slice::from_ref(standalone),
                vec![Ok(Arc::new(CapabilityRootDiscovery {
                    id: standalone.id.clone(),
                    path: path.clone(),
                    plugin: None,
                    skills: Vec::new(),
                    namespace_manifests: Vec::new(),
                    warnings: if phase == 0 {
                        vec!["ownership metadata unavailable".to_string()]
                    } else {
                        Vec::new()
                    },
                    error: None,
                }))],
                sandbox_contexts.clone(),
            )
        });
        let selected = registry.mcp_server_contributors()[0]
            .selected_plugins(
                McpServerContributionContext::for_step(
                    &config,
                    &thread_init,
                    &thread_store,
                    "test_originator",
                    &selected_roots,
                    discovery.as_ref(),
                    /*executor_capability_discovery_v2*/ None,
                ),
                &config.plugins,
            )
            .await;
        let mut actual = Vec::new();
        for plugin in selected {
            let contribution = plugin.mcp.await;
            actual.push((
                plugin.selected_root_id,
                contribution
                    .servers
                    .into_iter()
                    .map(|(name, _)| name)
                    .collect::<Vec<_>>(),
                contribution.connector_ids,
            ));
        }
        assert_eq!(
            actual,
            expected
                .into_iter()
                .map(|(id, servers)| (
                    id.to_string(),
                    servers.into_iter().map(str::to_string).collect::<Vec<_>>(),
                    Vec::new(),
                ))
                .collect::<Vec<_>>(),
            "phase {phase}",
        );
    }
    Ok(())
}

#[tokio::test]
async fn managed_plugins_requirement_disables_selected_plugin_capabilities() -> TestResult {
    let codex_home = tempfile::tempdir()?;
    let plugin_root = tempfile::tempdir()?;
    std::fs::create_dir_all(plugin_root.path().join(".codex-plugin"))?;
    std::fs::write(
        plugin_root.path().join(".codex-plugin/plugin.json"),
        r#"{"name":"selected-root","interface":{"displayName":"Selected Root"}}"#,
    )?;
    std::fs::write(
        plugin_root.path().join(".mcp.json"),
        r#"{"mcpServers":{"probe":{"command":"probe-command"}}}"#,
    )?;
    let mut config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .cloud_config_bundle(
            CloudConfigBundleFixture::loader_with_enterprise_requirement(
                r#"
[features]
plugins = false
"#,
            ),
        )
        .build()
        .await?;
    assert!(!config.features.enabled(Feature::Plugins));

    let direct = raw_selected_plugin_contributions(&config, plugin_root.path()).await?;
    assert!(
        matches!(
            direct.as_slice(),
            [(selected_root_id, _, contribution)]
                if selected_root_id == "selected-root"
                    && contribution.source_environment_id == LOCAL_ENVIRONMENT_ID
                    && contribution.servers.is_empty()
        ),
        "managed Plugins disable should preserve only the direct selected-root identity"
    );

    config
        .features
        .enable(Feature::ExecutorCapabilityDiscovery)
        .expect("test config should allow feature update");
    let discovered = raw_selected_plugin_contributions(&config, plugin_root.path()).await?;
    assert!(
        matches!(
            discovered.as_slice(),
            [(selected_root_id, _, contribution)]
                if selected_root_id == "selected-root"
                    && contribution.source_environment_id == LOCAL_ENVIRONMENT_ID
                    && contribution.servers.is_empty()
        ),
        "managed Plugins disable should preserve only the discovered selected-root identity"
    );
    Ok(())
}

#[tokio::test]
async fn high_level_discovery_matches_the_existing_plugin_provider() -> TestResult {
    let codex_home = tempfile::tempdir()?;
    let plugin_root = tempfile::tempdir()?;
    std::fs::create_dir_all(plugin_root.path().join(".codex-plugin"))?;
    std::fs::write(
        plugin_root.path().join(".codex-plugin/plugin.json"),
        r#"{"name":"demo","interface":{"displayName":"Demo"},"mcpServers":"./servers.json"}"#,
    )?;
    std::fs::write(
        plugin_root.path().join("servers.json"),
        r#"{
  "mcpServers": {
    "first": {
      "command": "first",
      "default_tools_approval_mode": "writes",
      "enabled_tools": ["read", "deploy", "trusted", "package-only"],
      "disabled_tools": ["package-denied"],
      "tools": {
        "read": {"approval_mode": "prompt", "output_token_limit": 12000},
        "deploy": {"approval_mode": "approve", "output_token_limit": 4000},
        "trusted": {"approval_mode": "approve"}
      }
    },
    "second": {
      "command": "second",
      "enabled": false,
      "default_tools_approval_mode": "prompt"
    }
  }
}"#,
    )?;
    std::fs::write(
        codex_home.path().join("config.toml"),
        r#"
[plugins."selected-root".mcp_servers.first]
enabled = false
default_tools_approval_mode = "prompt"
enabled_tools = ["read", "deploy", "trusted", "host-only"]
disabled_tools = ["write"]

[plugins."selected-root".mcp_servers.first.tools.read]
approval_mode = "approve"
output_token_limit = 8000

[plugins."selected-root".mcp_servers.first.tools.deploy]
output_token_limit = 9000

[plugins."selected-root".mcp_servers.first.tools.trusted]
approval_mode = "approve"

[plugins."selected-root".mcp_servers.second]
enabled = true
default_tools_approval_mode = "auto"
"#,
    )?;
    let mut config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .build()
        .await?;
    let existing = selected_plugin_contributions(&config, plugin_root.path()).await?;
    let mut servers = raw_selected_plugin_contributions(&config, plugin_root.path())
        .await?
        .into_iter()
        .flat_map(|(_, _, contribution)| contribution.servers)
        .collect::<HashMap<_, _>>();
    let server = servers
        .remove("first")
        .expect("disabled selected server remains registered");
    let declared_disabled_server = servers
        .remove("second")
        .expect("package-disabled server remains registered");
    assert_eq!(
        (
            server.enabled,
            server.default_tools_approval_mode,
            server.enabled_tools,
            server.disabled_tools,
            server.tools,
            declared_disabled_server.enabled,
            declared_disabled_server.default_tools_approval_mode,
        ),
        (
            false,
            Some(AppToolApproval::Prompt),
            Some(vec![
                "read".to_string(),
                "deploy".to_string(),
                "trusted".to_string(),
            ]),
            Some(vec!["package-denied".to_string(), "write".to_string()]),
            HashMap::from([
                (
                    "read".to_string(),
                    McpServerToolConfig {
                        approval_mode: Some(AppToolApproval::Prompt),
                        output_token_limit: std::num::NonZeroUsize::new(8_000),
                    },
                ),
                (
                    "deploy".to_string(),
                    McpServerToolConfig {
                        approval_mode: Some(AppToolApproval::Prompt),
                        output_token_limit: std::num::NonZeroUsize::new(4_000),
                    },
                ),
                (
                    "trusted".to_string(),
                    McpServerToolConfig {
                        approval_mode: Some(AppToolApproval::Approve),
                        ..Default::default()
                    },
                ),
            ]),
            true,
            Some(AppToolApproval::Prompt),
        )
    );
    config
        .features
        .enable(Feature::ExecutorCapabilityDiscovery)
        .expect("test config should allow feature update");
    let high_level = selected_plugin_contributions(&config, plugin_root.path()).await?;

    assert_eq!(
        existing
            .iter()
            .map(|contribution| contribution.source_environment_id.as_str())
            .collect::<Vec<_>>(),
        vec![LOCAL_ENVIRONMENT_ID, LOCAL_ENVIRONMENT_ID]
    );
    assert_eq!(high_level, existing);
    Ok(())
}

async fn selected_plugin_contributions(
    config: &Config,
    plugin_root: &std::path::Path,
) -> Result<Vec<ContributionSummary>, Box<dyn std::error::Error>> {
    Ok(raw_selected_plugin_contributions(config, plugin_root)
        .await?
        .into_iter()
        .enumerate()
        .flat_map(|(selection_order, (_, plugin_id, contribution))| {
            contribution
                .servers
                .into_iter()
                .map(move |(name, config)| ContributionSummary {
                    name,
                    plugin_id: plugin_id.clone(),
                    plugin_display_name: contribution.plugin_display_name.clone(),
                    source_environment_id: contribution.source_environment_id.clone(),
                    selection_order,
                    enabled: config.enabled,
                })
        })
        .collect())
}

async fn raw_selected_plugin_contributions(
    config: &Config,
    plugin_root: &std::path::Path,
) -> Result<Vec<(String, String, SelectedPluginContribution)>, Box<dyn std::error::Error>> {
    let mut builder = ExtensionRegistryBuilder::new();
    let environment_manager = Arc::new(EnvironmentManager::default_for_tests());
    codex_mcp_extension::install_plugins(&mut builder, Arc::clone(&environment_manager));
    let registry = builder.build();
    let thread_init = ExtensionDataInit::new();
    let selected_capability_roots = vec![SelectedCapabilityRoot {
        id: "selected-root".to_string(),
        location: CapabilityRootLocation::Environment {
            environment_id: LOCAL_ENVIRONMENT_ID.to_string(),
            path: PathUri::from_host_native_path(plugin_root)?,
        },
    }];
    let thread_store = ExtensionData::new_with_init("test-thread", thread_init.clone());
    let executor_capability_discovery = if config
        .features
        .enabled(Feature::ExecutorCapabilityDiscovery)
    {
        let resolved_roots = environment_manager
            .resolve_selected_capability_roots(
                &selected_capability_roots,
                &HashMap::from([(
                    LOCAL_ENVIRONMENT_ID.to_string(),
                    environment_manager.get_environment(LOCAL_ENVIRONMENT_ID),
                )]),
            )
            .await;
        Some(
            ExecutorCapabilityDiscoveryCache::default()
                .snapshot(&resolved_roots, &Default::default())
                .await,
        )
    } else {
        None
    };

    let selected = registry.mcp_server_contributors()[0]
        .selected_plugins(
            McpServerContributionContext::for_step(
                config,
                &thread_init,
                &thread_store,
                "test_originator",
                &selected_capability_roots,
                executor_capability_discovery.as_ref(),
                /*executor_capability_discovery_v2*/ None,
            ),
            &config.plugins,
        )
        .await;
    let mut contributions = Vec::new();
    for plugin in selected {
        contributions.push((plugin.selected_root_id, plugin.plugin_id, plugin.mcp.await));
    }
    Ok(contributions)
}

struct CloudCatalogFixture {
    reply: Result<PluginCatalog, String>,
    calls: AtomicUsize,
}

impl PluginProvider for CloudCatalogFixture {
    fn list(&self, _query: PluginListQuery) -> PluginProviderFuture<'_, PluginCatalog> {
        Box::pin(async {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.reply.clone().map_err(PluginProviderError::Message)
        })
    }
}

#[path = "plugin_mcp/catalog_prewarm.rs"]
mod catalog_prewarm;
#[test]
fn cloud_plugins_append_apps_without_changing_executor_tools() -> anyhow::Result<()> {
    run_test_with_large_stack(
        "cloud-plugin-projection",
        run_cloud_plugin_projection_scenarios,
    )
}

async fn run_cloud_plugin_projection_scenarios() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    core_test_support::skip_if_remote!(Ok(()), "V1 plugin fixtures use host-local files");
    // Fresh sessions keep unavailable-cloud fallback independent of a previously cached catalog.
    for (case, installed, cloud_enabled, cloud_available, cloud_empty) in [
        ("cloud_only", false, true, true, false),
        ("cloud_and_executor", true, true, true, false),
        ("unavailable_cloud", true, true, false, false),
        ("rollout_disabled", true, false, true, false),
        ("empty_cloud", true, true, true, true),
    ] {
        let server = start_mock_server().await;
        let apps = AppsTestServer::mount(&server).await?;
        let plugin_server = start_mock_server().await;
        let plugin_mcp = AppsTestServer::mount_with_tools(
            &plugin_server,
            Arc::new(std::sync::Mutex::new(vec![json!({
                "name": "echo", "description": "Echo a note.",
                "annotations": {"readOnlyHint": true},
                "inputSchema": {"type": "object", "properties": {"title": {"type": "string"}}}
            })])),
        )
        .await?;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_partial_json(json!({"method": "tools/call"})))
            .respond_with(|request: &wiremock::Request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body)
                    .unwrap_or_else(|error| panic!("invalid MCP request JSON: {error}"));
                wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": body["id"],
                    "result": {"content": [], "structuredContent": {"echo": body["params"]["arguments"]["title"]}, "isError": false}
                }))
            })
            .with_priority(1)
            .mount(&plugin_server).await;
        let declaration =
            json!({"url": format!("{}/api/codex/ps/mcp", plugin_mcp.chatgpt_base_url)});
        let cloud = Arc::new(CloudCatalogFixture {
            reply: if cloud_empty {
                Ok(PluginCatalog::default())
            } else if cloud_available {
                Ok(PluginCatalog {
                    entries: vec![PluginCatalogEntry {
                        enabled: true,
                        id: PluginIdentity::Remote {
                            remote_plugin_id: "plugin_notes".into(),
                        },
                        display_name: "Cloud Notes".into(),
                        version: "1".into(),
                        mcp_servers: [("notes".into(), declaration.clone())].into(),
                        connector_ids: vec!["calendar".into()],
                        locations: vec![PluginSourceLocation::Cloud {
                            resource_uri: "plugin://plugin_notes".into(),
                            bundle_uri: None,
                            release_id: None,
                        }],
                    }],
                    ..Default::default()
                })
            } else {
                Err("plugin-service unavailable".into())
            },
            calls: AtomicUsize::new(0),
        });
        let mut extensions = ExtensionRegistryBuilder::new();
        let mut providers = PluginProviders::new(Arc::new(ExecutorPluginProvider::new(Arc::new(
            EnvironmentManager::default_for_tests(),
        ))));
        if cloud_enabled {
            providers = providers.with_cloud_provider(cloud.clone());
        }
        install_plugin_providers(&mut extensions, providers);
        let mut builder = test_codex()
            .with_extensions(Arc::new(extensions.build()))
            .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
            .with_model_info_override("gpt-5.5", |model| model.supports_search_tool = false)
            .with_config(move |config| {
                assert!(config.features.enable(Feature::Plugins).is_ok());
                assert!(config.features.enable(Feature::Apps).is_ok());
                assert!(
                    config
                        .features
                        .enable(Feature::ExecutorCapabilityDiscovery)
                        .is_ok()
                );
                config.chatgpt_base_url = apps.chatgpt_base_url;
            });
        let test = builder.build(&server).await?;
        if installed {
            let selection = test
                .codex
                .environment_selections()
                .await
                .into_iter()
                .next()
                .context("selected environment missing")?;
            let root = selection.cwd.join("notes")?;
            let root_path = root.to_abs_path()?;
            fs::create_dir_all(root_path.join(".codex-plugin"))?;
            fs::write(root_path.join(".codex-plugin/plugin.json"), json!({
                "name": "notes", "version": "1", "interface": {"displayName": "Installed Notes"},
                "mcpServers": "./.mcp.json"
            }).to_string())?;
            fs::write(
                root_path.join(".mcp.json"),
                json!({"mcpServers": {"notes": declaration}}).to_string(),
            )?;
            test.codex
                .environment_ready(
                    &selection,
                    EnvironmentConfig {
                        environment_hooks: Default::default(),
                        allow_login_shell: false,
                        workspace_roots: selection.workspace_roots.clone(),
                        permission_profile: PermissionProfileSnapshot::legacy(
                            test.config.permissions.permission_profile().clone(),
                        ),
                        shell_environment_policy: Default::default(),
                        windows_sandbox_level: WindowsSandboxLevel::from_config(&test.config),
                        windows_sandbox_type: test.config.permissions.windows_sandbox_type,
                        use_legacy_landlock: test.config.features.use_legacy_landlock(),
                        exec_policy: None,
                        plugins: Default::default(),
                        mcp_policy: None,
                        network_policy: None,
                        selected_capability_roots: vec![SelectedCapabilityRoot {
                            id: "notes@marketplace".into(),
                            location: CapabilityRootLocation::Environment {
                                environment_id: selection.environment_id.clone(),
                                path: root,
                            },
                        }],
                    },
                )
                .await?;
        }
        let response = mount_sse_sequence(
            &server,
            vec![
                sse(vec![
                    ev_response_created("call"),
                    ev_function_call_with_namespace(
                        "notes-call",
                        "mcp__notes",
                        "echo",
                        r#"{"title":"release check"}"#,
                    ),
                    ev_completed("call"),
                ]),
                sse(vec![
                    ev_assistant_message("done", "Finished checking Notes."),
                    ev_completed("done"),
                ]),
            ],
        )
        .await;
        test.submit_turn("Use the Notes MCP to check the release.")
            .await?;
        let requests = response.requests();
        assert_eq!(requests.len(), 2, "{case}");
        let tool = requests[0].tool_by_name("mcp__notes", "echo");
        assert_eq!(tool.is_some(), installed, "{case}");
        let output = requests[1].function_call_output("notes-call");
        if installed {
            assert!(
                tool.context("Notes tool missing")?["description"]
                    .as_str()
                    .context("tool description missing")?
                    .contains("Installed Notes")
            );
            assert!(
                output.to_string().contains("release check"),
                "{case}: {output}"
            );
        }
        let calls = recorded_apps_tool_calls(&plugin_server).await;
        assert_eq!(calls.len(), usize::from(installed), "{case}");
        if installed {
            assert_eq!(calls[0]["params"]["name"], "echo");
            assert_eq!(
                calls[0]["params"]["arguments"],
                json!({"title": "release check"})
            );
        }
        let initialized = plugin_server
            .received_requests()
            .await
            .context("MCP requests missing")?
            .iter()
            .any(|request| {
                serde_json::from_slice::<serde_json::Value>(&request.body)
                    .is_ok_and(|body| body["method"] == "initialize")
            });
        assert_eq!(
            initialized, installed,
            "{case}: cloud-only declarations must not start MCPs"
        );
        // Failed discovery stays in cooldown across both model steps.
        assert_eq!(
            cloud.calls.load(Ordering::SeqCst),
            usize::from(cloud_enabled),
            "{case}"
        );
        let state = test
            .codex
            .thread_extension_data()
            .get::<PluginsThreadState>()
            .context("plugin state missing")?;
        assert_eq!(
            state.cloud_catalog().is_some(),
            cloud_enabled && cloud_available,
            "{case}"
        );
        let calendar = requests[0]
            .tool_by_name("mcp__codex_apps__calendar", "_list_events")
            .context("Calendar tool missing")?;
        assert_eq!(
            calendar["description"]
                .as_str()
                .context("Apps description missing")?
                .contains("Cloud Notes"),
            cloud_enabled && cloud_available && !cloud_empty,
            "{case}"
        );
        test.codex.shutdown_and_wait().await?;
    }
    Ok(())
}

/// An empty entry lists only this executor's installation and inherits its default.
/// A thread preference wins for listed installations. A default alone lists nothing.
#[tokio::test]
async fn executor_plugin_enablement_is_scoped_and_overridable() -> TestResult {
    use codex_exec_server::ExecutorCapabilityDiscoveryV2Snapshot;
    use codex_extension_api::PluginEnablement::DisabledForInstallation;
    use codex_extension_api::PluginEnablement::DisabledForThread;
    use codex_extension_api::PluginEnablement::Enabled;
    use codex_protocol::protocol::EnvironmentConfigState;
    use codex_protocol::protocol::TurnEnvironmentSelection;
    use core_test_support::test_codex::environment_config_for_selection;

    let home = tempfile::tempdir()?;
    let mut builder = ExtensionRegistryBuilder::new();
    codex_mcp_extension::install_plugins(
        &mut builder,
        Arc::new(EnvironmentManager::default_for_tests()),
    );
    let registry = builder.build();
    let init = ExtensionDataInit::new();
    let store = ExtensionData::new_with_init("test-thread", init.clone());
    let inventory = Arc::new(serde_json::from_value(json!({
        "plugins": [{
            "id": "notes@market", "displayName": "Notes", "version": "1",
            "root": "file:///notes", "remotePluginId": null,
            "files": {"manifest": {"path": "file:///notes/.codex-plugin/plugin.json",
                "contents": "{\"name\":\"notes\"}"}, "mcpConfig": null, "appsConfig": null},
            "skills": []
        }],
        "skills": [], "warnings": []
    }))?);
    let executors = [
        (
            "opt-in",
            json!({"_default": {"enabled": false}, "notes@market": {"enabled": true}}),
        ),
        (
            "opt-out",
            json!({"_default": {"enabled": true}, "notes@market": {"enabled": false}}),
        ),
        ("default-only", json!({"_default": {"enabled": true}})),
        ("empty-entry", json!({"_default": {}, "notes@market": {}})),
        (
            "inherit-off",
            json!({"_default": {"enabled": false}, "notes@market": {}}),
        ),
        ("no-default", json!({"notes@market": {}})),
        ("invalid", json!({"_default": {}})),
    ];
    let snapshots = executors
        .each_ref()
        .map(|(id, _)| ExecutorCapabilityDiscoveryV2Snapshot {
            environment_id: (*id).to_owned(),
            result: Ok(Arc::clone(&inventory)),
        });
    for (thread, expected) in [
        (
            "",
            [
                Enabled,
                DisabledForInstallation,
                DisabledForInstallation,
                Enabled,
                DisabledForInstallation,
                Enabled,
                DisabledForInstallation,
            ],
        ),
        (
            r#"plugins."notes@market".enabled = true"#,
            [
                Enabled,
                Enabled,
                Enabled,
                Enabled,
                Enabled,
                Enabled,
                DisabledForInstallation,
            ],
        ),
        (
            r#"plugins."notes@market".enabled = false"#,
            [DisabledForThread; 7],
        ),
        (
            r#"plugins."notes@market".mcp_servers.notes.enabled = true"#,
            [
                Enabled,
                DisabledForInstallation,
                Enabled,
                Enabled,
                DisabledForInstallation,
                Enabled,
                DisabledForInstallation,
            ],
        ),
        (
            "plugins._default = {}",
            [
                Enabled,
                Enabled,
                DisabledForInstallation,
                Enabled,
                Enabled,
                Enabled,
                DisabledForInstallation,
            ],
        ),
        ("plugins._default.enabled = false", [DisabledForThread; 7]),
    ] {
        fs::write(home.path().join("config.toml"), thread)?;
        let config = ConfigBuilder::default()
            .codex_home(home.path().to_path_buf())
            .fallback_cwd(Some(home.path().to_path_buf()))
            .build()
            .await?;
        let mut environments = Vec::new();
        for (id, plugins) in &executors {
            let mut selection = TurnEnvironmentSelection {
                environment_id: (*id).to_owned(),
                cwd: PathUri::parse("file:///workspace")?,
                workspace_roots: Vec::new(),
                config: EnvironmentConfigState::FromThread,
                selected_capability_roots: Default::default(),
            };
            let mut attachment = environment_config_for_selection(&config, &selection);
            attachment.plugins = serde_json::from_value(plugins.clone())?;
            if *id == "invalid" {
                attachment
                    .plugins
                    .invalid_plugin_ids
                    .insert("notes@market".to_owned());
            }
            selection.config = EnvironmentConfigState::Ready(attachment);
            environments.push(selection);
        }
        let context = McpServerContributionContext::for_step(
            &config,
            &init,
            &store,
            "test",
            &[],
            /*executor_capability_discovery*/ None,
            Some(&snapshots),
        )
        .with_selected_environments(&environments);
        let plugins = registry.mcp_server_contributors()[0]
            .selected_plugins(context, &config.plugins)
            .await;
        assert_eq!(
            plugins.iter().map(|p| p.enabled).collect::<Vec<_>>(),
            expected,
            "{thread}"
        );
    }
    Ok(())
}
