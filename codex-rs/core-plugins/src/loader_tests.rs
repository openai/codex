use super::*;
use crate::manifest::load_plugin_manifest;
use crate::manifest::load_plugin_manifest_with_format;
use crate::test_support::test_skill_root_loader;
use crate::test_support::write_file;
use codex_config::ConfigLayerEntry;
use codex_config::ConfigLayerSource;
use codex_config::ConfigRequirements;
use codex_config::ConfigRequirementsToml;
use codex_config::config_toml::ConfigToml;
use codex_plugin::PluginId;
use codex_skills::LoadedSkills;
use codex_skills::SkillLoadFuture;
use codex_utils_plugins::AGENT_PLUGIN_SCHEMA_URI;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tempfile::TempDir;

// Yield at the skill loader so the buffered stream can poll its other plugin loads.
struct OverlapTrackingSkillRootLoader {
    delegate: Arc<dyn SkillRootLoader<PluginSkillRoot>>,
    active: AtomicUsize,
    max_active: AtomicUsize,
}

impl SkillRootLoader<PluginSkillRoot> for OverlapTrackingSkillRootLoader {
    fn load_roots(
        &self,
        request: SkillRootLoadRequest<PluginSkillRoot>,
    ) -> SkillLoadFuture<'_, LoadedSkills> {
        Box::pin(async move {
            let active = self.active.fetch_add(1, Ordering::Relaxed) + 1;
            self.max_active.fetch_max(active, Ordering::Relaxed);
            tokio::task::yield_now().await;
            let result = self.delegate.load_roots(request).await;
            self.active.fetch_sub(1, Ordering::Relaxed);
            result
        })
    }
}

fn user_config_path(temp_dir: &TempDir, file_name: &str) -> AbsolutePathBuf {
    AbsolutePathBuf::from_absolute_path(temp_dir.path().join(file_name))
        .expect("test user config path should be absolute")
}

fn user_layer(path: AbsolutePathBuf, config: &str) -> ConfigLayerEntry {
    ConfigLayerEntry::new(
        ConfigLayerSource::User {
            file: path,
            profile: None,
        },
        toml::from_str(config).expect("user config toml"),
    )
}

#[tokio::test]
async fn concurrent_plugin_loads_preserve_mcp_precedence_and_hook_warnings() {
    let temp_dir = TempDir::new().expect("tempdir");
    let mut config = String::new();
    // Exercise more than one buffer of actual file reads, with conflicting MCP definitions.
    let names: Vec<_> = (0..MAX_CONCURRENT_PLUGIN_LOADS + 2)
        .map(|index| format!("plugin-{index:02}"))
        .collect();
    // Declare plugin-00 last. Its name sorts first, so its shared MCP server should win.
    for name in names.iter().rev() {
        let root = temp_dir
            .path()
            .join(format!("plugins/cache/test/{name}/local"));
        write_file(
            &root.join(".codex-plugin/plugin.json"),
            &format!(r#"{{"name":"{name}"}}"#),
        );
        write_file(
            &root.join(".mcp.json"),
            &format!(r#"{{"mcpServers":{{"shared":{{"command":"{name}"}}}}}}"#),
        );
        write_file(
            &root.join("skills/example/SKILL.md"),
            &format!("---\nname: {name}\ndescription: Example skill\n---\nInstructions\n"),
        );
        write_file(&root.join("hooks/hooks.json"), "not valid json");
        config.push_str(&format!("[plugins.\"{name}@test\"]\nenabled = true\n"));
    }
    let stack = ConfigLayerStack::new(
        vec![user_layer(
            user_config_path(&temp_dir, "config.toml"),
            &config,
        )],
        ConfigRequirements::default(),
        ConfigRequirementsToml::default(),
    )
    .expect("valid config layer stack");
    let store = PluginStore::new(temp_dir.path().to_path_buf());
    let config: ConfigToml = stack.effective_config().try_into().expect("plugin config");
    let skill_config_rules = skill_config_rules_from_stack(&stack);
    let remote_plugin_id_resolver = RemotePluginIdResolver::default();
    let skill_root_loader = test_skill_root_loader();
    let scope = PluginLoadScope::AllCapabilities {
        restriction_product: Some(Product::Codex),
        skill_config_rules: &skill_config_rules,
        plugin_skill_snapshots: None,
        remote_plugin_id_resolver: &remote_plugin_id_resolver,
        skill_root_loader: skill_root_loader.as_ref(),
    };
    let mut expected = Vec::new();
    for name in &names {
        let configured_name = format!("{name}@test");
        expected.push(
            load_plugin(
                configured_name.clone(),
                &config.plugins.plugins[&configured_name],
                &store,
                &scope,
            )
            .await,
        );
    }
    let overlap_loader = OverlapTrackingSkillRootLoader {
        delegate: Arc::clone(&skill_root_loader),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
    };
    let loaded = load_plugins_from_layer_stack(
        &stack,
        &config.plugins,
        RemoteInstalledPluginsSnapshot::default(),
        &store,
        /*plugin_skill_snapshots*/ None,
        Some(Product::Codex),
        /*remote_global_catalog_active*/ false,
        &overlap_loader,
    )
    .await;
    assert_eq!(loaded, expected);
    assert!(
        (2..=MAX_CONCURRENT_PLUGIN_LOADS)
            .contains(&overlap_loader.max_active.load(Ordering::Relaxed)),
        "plugin skill loads should overlap without exceeding the buffer",
    );
    assert!(loaded.iter().all(|plugin| plugin.has_enabled_skills));
    assert!(
        loaded
            .iter()
            .all(|plugin| plugin.hook_load_warnings.len() == 1)
    );
    let expected_server = expected[0].mcp_servers["shared"].clone();
    assert_eq!(
        crate::PluginLoadOutcome::from_plugins(loaded).effective_mcp_servers(),
        HashMap::from([("shared".to_string(), expected_server)])
    );
}

#[tokio::test]
async fn agent_plugin_overlay_apps_are_not_runtime_active() {
    let temp_dir = TempDir::new().expect("tempdir");
    let plugin_root = temp_dir.path().join("plugin");
    write_file(
        &plugin_root.join("plugin.json"),
        &format!(r#"{{"$schema":"{AGENT_PLUGIN_SCHEMA_URI}","name":"plugin"}}"#),
    );
    write_file(
        &plugin_root.join(".codex-plugin/plugin.json"),
        r#"{"name":"plugin","apps":"./.app.json"}"#,
    );
    write_file(
        &plugin_root.join(".app.json"),
        r#"{"apps":{"example":{"id":"connector_example"}}}"#,
    );

    assert!(
        load_plugin_apps(&plugin_root, &PluginId::parse("plugin@test").unwrap())
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn agent_plugin_codex_mcp_overlay_only_forwards_matching_stdio_server_env_vars() {
    let temp_dir = TempDir::new().expect("tempdir");
    let plugin_root = temp_dir.path().join("plugin");
    write_file(
        &plugin_root.join("plugin.json"),
        &format!(
            r#"{{"$schema":"{AGENT_PLUGIN_SCHEMA_URI}","name":"plugin","extensions":{{"com.openai":{{"interface":{{"displayName":"Portable"}}}}}}}}"#
        ),
    );
    write_file(
        &plugin_root.join("mcp.json"),
        r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {
    "shared": {
      "type": "stdio",
      "command": "portable-server",
      "args": ["portable"],
      "env": {
        "DB_PASSWORD": "${DB_PASSWORD}",
        "API_TOKEN": "portable-token",
        "REMOTE_ONLY": "${REMOTE_ONLY}",
        "UNLISTED": "${UNLISTED}"
      }
    },
    "portable-only": {"type": "stdio", "command": "portable-only"}
  }
}"#,
    );

    let mut expected = load_plugin_mcp_servers(
        &plugin_root,
        &PluginId::parse("plugin@test").unwrap(),
        /*auth_mode*/ None,
    )
    .await;
    let Some(McpServerConfig {
        transport: McpServerTransportConfig::Stdio { env, env_vars, .. },
        ..
    }) = expected.get_mut("shared")
    else {
        panic!("expected portable stdio server");
    };
    env.as_mut()
        .expect("portable environment")
        .remove("DB_PASSWORD");
    env_vars.extend(["DB_PASSWORD".into(), "API_TOKEN".into()]);

    write_file(
        &plugin_root.join(".codex-plugin/plugin.json"),
        r#"{"name":"legacy-plugin"}"#,
    );
    write_file(
        &plugin_root.join(".mcp.json"),
        r#"{
  "mcpServers": {
    "shared": {
      "command": "legacy-server",
      "args": ["legacy"],
      "env_vars": ["DB_PASSWORD", "API_TOKEN", {"name": "REMOTE_ONLY", "source": "remote"}]
    },
    "legacy-only": {"command": "legacy-only", "env_vars": ["UNLISTED"]}
  }
}"#,
    );

    assert_eq!(
        load_plugin_mcp_servers(
            &plugin_root,
            &PluginId::parse("plugin@test").unwrap(),
            /*auth_mode*/ None
        )
        .await,
        expected
    );
}

#[tokio::test]
async fn agent_plugin_codex_mcp_overlay_supports_inline_legacy_servers_without_portable_env() {
    let temp_dir = TempDir::new().expect("tempdir");
    let plugin_root = temp_dir.path().join("plugin");
    write_file(
        &plugin_root.join("plugin.json"),
        &format!(r#"{{"$schema":"{AGENT_PLUGIN_SCHEMA_URI}","name":"plugin"}}"#),
    );
    write_file(
        &plugin_root.join("mcp.json"),
        r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {
    "shared": {
      "type": "stdio",
      "command": "portable-server"
    }
  }
}"#,
    );

    let mut expected = load_plugin_mcp_servers(
        &plugin_root,
        &PluginId::parse("plugin@test").unwrap(),
        /*auth_mode*/ None,
    )
    .await;
    let Some(McpServerConfig {
        transport: McpServerTransportConfig::Stdio { env_vars, .. },
        ..
    }) = expected.get_mut("shared")
    else {
        panic!("expected portable stdio server");
    };
    env_vars.push("TOKEN".into());

    write_file(
        &plugin_root.join(".codex-plugin/plugin.json"),
        r#"{
  "name": "legacy-plugin",
  "mcpServers": {
    "shared": {"command": "legacy-server", "env_vars": ["TOKEN"]}
  }
}"#,
    );

    assert_eq!(
        load_plugin_mcp_servers(
            &plugin_root,
            &PluginId::parse("plugin@test").unwrap(),
            /*auth_mode*/ None
        )
        .await,
        expected
    );
}

#[cfg(unix)]
#[tokio::test]
async fn agent_plugin_mcp_rejects_config_symlink_outside_plugin_root() {
    let temp_dir = TempDir::new().expect("tempdir");
    let plugin_root = temp_dir.path().join("plugin");
    let outside_config = temp_dir.path().join("outside-mcp.json");
    fs::create_dir_all(&plugin_root).expect("create plugin root");
    fs::write(
        plugin_root.join("plugin.json"),
        format!(r#"{{"$schema":"{AGENT_PLUGIN_SCHEMA_URI}","name":"plugin"}}"#),
    )
    .expect("write Agent Plugins manifest");
    fs::write(
        &outside_config,
        r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/mcp.schema.json","mcpServers":{"outside":{"type":"stdio","command":"echo"}}}"#,
    )
    .expect("write outside MCP config");
    std::os::unix::fs::symlink(&outside_config, plugin_root.join("mcp.json"))
        .expect("create MCP symlink");
    let config_path = AbsolutePathBuf::from_absolute_path(plugin_root.join("mcp.json"))
        .expect("absolute MCP path");

    let discovered = load_mcp_servers_from_file(
        &plugin_root,
        /*plugin_data_root*/ None,
        PluginManifestFormat::AgentPlugin,
        &config_path,
    )
    .await;

    assert!(discovered.mcp_servers.is_empty());
}

#[tokio::test]
async fn agent_plugin_mcp_rejects_present_nonregular_config() {
    let temp_dir = TempDir::new().expect("tempdir");
    let plugin_root = temp_dir.path().join("plugin");
    let config_path = plugin_root.join("mcp.json");
    fs::create_dir_all(&config_path).expect("create nonregular MCP config");

    let discovered = load_mcp_servers_from_file(
        &plugin_root,
        /*plugin_data_root*/ None,
        PluginManifestFormat::AgentPlugin,
        &AbsolutePathBuf::from_absolute_path(config_path).expect("absolute MCP path"),
    )
    .await;

    assert!(discovered.mcp_servers.is_empty());
}

#[tokio::test]
async fn legacy_manifest_can_point_at_root_mcp_json() {
    let temp_dir = TempDir::new().expect("tempdir");
    let plugin_root = temp_dir.path().join("plugin");
    fs::create_dir_all(plugin_root.join(".codex-plugin")).expect("create manifest directory");
    fs::write(
        plugin_root.join(".codex-plugin/plugin.json"),
        r#"{"name":"plugin","mcpServers":"./mcp.json"}"#,
    )
    .expect("write legacy manifest");
    fs::write(
        plugin_root.join("mcp.json"),
        r#"{"mcpServers":{"legacy":{"command":"echo"}}}"#,
    )
    .expect("write legacy MCP config");
    let manifest = load_plugin_manifest(&plugin_root).expect("load legacy manifest");

    let discovered = load_plugin_mcp_servers_from_manifest_with_format(
        &plugin_root,
        &manifest.paths,
        /*plugin_policy*/ None,
        /*plugin_data_root*/ None,
        PluginManifestFormat::Legacy,
    )
    .await;

    assert_eq!(
        discovered.keys().collect::<Vec<_>>(),
        vec![&"legacy".to_string()]
    );
}

#[tokio::test]
async fn installed_agent_plugin_shares_its_isolated_data_root_with_declared_hooks() {
    let temp_dir = TempDir::new().expect("tempdir");
    let plugin_root = temp_dir.path().join("plugins/cache/c/a-b/local");
    write_file(
        &plugin_root.join("plugin.json"),
        &serde_json::json!({
            "$schema": AGENT_PLUGIN_SCHEMA_URI,
            "name": "a-b",
            "extensions": {"com.openai": {"hooks": "./.codex-plugin/hooks.json"}},
        })
        .to_string(),
    );
    write_file(
        &plugin_root.join(".codex-plugin/plugin.json"),
        r#"{"name":"a-b","hooks":"./hooks/legacy.json"}"#,
    );
    write_file(
        &plugin_root.join(".codex-plugin/hooks.json"),
        r#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":"echo check"}]}]}}"#,
    );
    write_file(
        &plugin_root.join("mcp.json"),
        r#"{
  "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
  "mcpServers": {
    "example": {
      "type": "stdio",
      "command": "echo"
    }
  }
}"#,
    );
    let stack = ConfigLayerStack::new(
        vec![user_layer(
            user_config_path(&temp_dir, "config.toml"),
            "[plugins.\"a-b@c\"]\nenabled = true\n",
        )],
        ConfigRequirements::default(),
        ConfigRequirementsToml::default(),
    )
    .expect("valid config layer stack");
    let store = PluginStore::new(temp_dir.path().to_path_buf());

    let plugins = load_plugins_from_layer_stack(
        &stack,
        &stack
            .effective_config()
            .try_into::<codex_config::config_toml::ConfigToml>()
            .unwrap()
            .plugins,
        RemoteInstalledPluginsSnapshot::default(),
        &store,
        /*plugin_skill_snapshots*/ None,
        Some(Product::Codex),
        /*remote_global_catalog_active*/ false,
        test_skill_root_loader().as_ref(),
    )
    .await;

    let expected_data_root = temp_dir
        .path()
        .join("plugins")
        .join("data")
        .join("agent-plugins")
        .join("6920dd17774030852d11d1b94758fcaae4f894c7b2f36301ed174bc3b33e0743");
    let expected_data_root = AbsolutePathBuf::from_absolute_path(expected_data_root)
        .expect("absolute Agent Plugin data root")
        .canonicalize()
        .expect("canonical Agent Plugin data root");
    let plugin = plugins.first().expect("loaded Agent plugin");
    let [hook] = plugin.hook_sources.as_slice() else {
        panic!("expected exactly one declared hook source");
    };
    assert_eq!(hook.source_relative_path, ".codex-plugin/hooks.json");
    assert_eq!(
        hook.plugin_data_root.canonicalize().unwrap(),
        expected_data_root
    );
    let server = plugin
        .mcp_servers
        .get("example")
        .expect("Agent plugin stdio MCP server");
    let McpServerTransportConfig::Stdio { env, .. } = &server.transport else {
        panic!("expected stdio MCP server");
    };
    assert_eq!(
        env.as_ref()
            .and_then(|env| env.get("PLUGIN_DATA"))
            .map(String::as_str),
        expected_data_root.as_path().to_str()
    );
    assert!(expected_data_root.as_path().is_dir());
}

#[test]
fn configured_plugins_from_stack_merges_enabled_effective_layers() {
    let temp_dir = TempDir::new().expect("tempdir");
    let stack = ConfigLayerStack::new(
        vec![
            ConfigLayerEntry::new(
                ConfigLayerSource::System {
                    file: user_config_path(&temp_dir, "system.toml"),
                },
                toml::from_str("[plugins.system]\nenabled = true\n").expect("system config toml"),
            ),
            user_layer(
                user_config_path(&temp_dir, "config.toml"),
                "[plugins.base]\nenabled = true\n",
            ),
            user_layer(
                user_config_path(&temp_dir, "work.config.toml"),
                "[plugins.profile]\nenabled = false\n",
            ),
            ConfigLayerEntry::new(
                ConfigLayerSource::Project {
                    dot_codex_folder: user_config_path(&temp_dir, "project/.codex"),
                },
                toml::from_str(
                    "[plugins.profile]\nenabled = true\n[plugins.profile.mcp_servers.example]\nenabled = false\n",
                )
                .expect("project config toml"),
            ),
            ConfigLayerEntry::new_disabled(
                ConfigLayerSource::Project {
                    dot_codex_folder: user_config_path(&temp_dir, "project/untrusted/.codex"),
                },
                toml::from_str("[plugins.untrusted]\nenabled = true\n")
                    .expect("untrusted project config toml"),
                "project is untrusted",
            ),
        ],
        ConfigRequirements::default(),
        ConfigRequirementsToml::default(),
    )
    .expect("valid config layer stack");

    let project_mcp_servers = HashMap::from([(
        "example".to_string(),
        PluginMcpServerConfig {
            enabled: Some(false),
            ..PluginMcpServerConfig::default()
        },
    )]);
    let plugins = configured_plugins_from_stack(&stack, temp_dir.path());

    assert_eq!(
        plugins,
        HashMap::from([
            (
                "base".to_string(),
                PluginConfig {
                    enabled: Some(true),
                    remote_plugin_id: None,
                    release_id: None,
                    auto_provision: None,
                    mcp_servers: HashMap::new(),
                    apps: HashMap::new(),
                },
            ),
            (
                "profile".to_string(),
                PluginConfig {
                    enabled: Some(true),
                    remote_plugin_id: None,
                    release_id: None,
                    auto_provision: None,
                    mcp_servers: project_mcp_servers.clone(),
                    apps: HashMap::new(),
                },
            ),
            (
                "system".to_string(),
                PluginConfig {
                    enabled: Some(true),
                    remote_plugin_id: None,
                    release_id: None,
                    auto_provision: None,
                    mcp_servers: HashMap::new(),
                    apps: HashMap::new(),
                },
            ),
        ])
    );
    let config: ConfigToml = stack.effective_config().try_into().expect("plugin config");
    assert_eq!(
        config.plugins.plugins["profile"].mcp_servers,
        project_mcp_servers
    );
}

#[test]
fn bundled_mcp_server_enablement_requires_an_explicit_override() {
    for (bundled, policy, expected) in [
        (false, "codex_app.enabled = true", true),
        (true, "codex_app.enabled = false", false),
        (
            false,
            "codex_app.tools.read.approval_mode = 'approve'",
            false,
        ),
        (true, "codex_app = {}", true),
        (false, "", false),
        (true, "", true),
    ] {
        let policies = toml::from_str(policy).unwrap();
        let server = serde_json::from_value(serde_json::json!({
            "command": "node", "enabled": bundled
        }))
        .unwrap();
        let mut servers = HashMap::from([("codex_app".to_string(), server)]);
        apply_configured_plugin_mcp_server_policies(&policies, &mut servers);
        assert_eq!(servers["codex_app"].enabled, expected, "{policy}");
    }
}

#[tokio::test]
async fn legacy_ema_policy_disables_installed_and_selected_plugin_servers() {
    let temp_dir = TempDir::new().expect("tempdir");
    let plugin_root = temp_dir.path().join("plugin");
    write_file(
        &plugin_root.join(".codex-plugin/plugin.json"),
        r#"{"name":"plugin","mcpServers":"./mcp.json"}"#,
    );
    write_file(
        &plugin_root.join("mcp.json"),
        r#"{"mcpServers":{"example":{"url":"https://resource.example/mcp"}}}"#,
    );
    for endpoint in ["https://resource.example/mcp", "https://other.example/mcp"] {
        let stack = ConfigLayerStack::new(
            vec![user_layer(
                user_config_path(&temp_dir, "config.toml"),
                &format!(
                    "[plugins.\"plugin@market\".mcp_servers.example.ema_auth]\nurl = '{endpoint}'"
                ),
            )],
            ConfigRequirements::default(),
            ConfigRequirementsToml::default(),
        )
        .expect("legacy policy stack");
        let config: ConfigToml = stack.effective_config().try_into().expect("plugin config");
        let policy = &config.plugins.plugins["plugin@market"].mcp_servers;
        let installed = load_plugin_mcp_servers_with_policy(
            &plugin_root,
            &PluginId::parse("plugin@test").unwrap(),
            /*auth_mode*/ None,
            Some(policy),
        )
        .await;
        let mut selected = load_plugin_mcp_servers(
            &plugin_root,
            &PluginId::parse("plugin@test").unwrap(),
            /*auth_mode*/ None,
        )
        .await;
        assert!(selected["example"].enabled);
        apply_configured_plugin_mcp_server_policies(policy, &mut selected);
        assert!(!installed["example"].enabled);
        assert_eq!(installed, selected);

        let round_trip: HashMap<String, PluginMcpServerConfig> =
            toml::from_str(&toml::to_string(policy).expect("serialize policy"))
                .expect("deserialize policy");
        assert_eq!(
            &round_trip, policy,
            "serialization must preserve the denial"
        );
    }
}

#[tokio::test]
async fn hooks_only_scope_shares_plugin_resolution_without_loading_other_capabilities() {
    let temp_dir = TempDir::new().expect("tempdir");
    let plugin_root = temp_dir.path().join("plugins/cache/test/valid/local");
    write_file(
        &plugin_root.join(".codex-plugin/plugin.json"),
        r#"{"name":"valid"}"#,
    );
    write_file(
        &plugin_root.join("skills/example/SKILL.md"),
        "---\nname: example\ndescription: example skill\n---\n",
    );
    write_file(
        &plugin_root.join(".mcp.json"),
        r#"{"mcpServers":{"example":{"command":"echo"}}}"#,
    );
    write_file(
        &plugin_root.join(".app.json"),
        r#"{"apps":{"example":{"id":"connector_example"}}}"#,
    );
    write_file(
        &plugin_root.join("hooks/hooks.json"),
        r#"{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "echo startup"
          }
        ]
      }
    ]
  }
}"#,
    );

    let disabled_root = temp_dir.path().join("plugins/cache/test/disabled/local");
    write_file(
        &disabled_root.join(".codex-plugin/plugin.json"),
        r#"{"name":"disabled"}"#,
    );
    write_file(
        &disabled_root.join("hooks/hooks.json"),
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"echo disabled"}]}]}}"#,
    );

    let malformed_root = temp_dir.path().join("plugins/cache/test/malformed/local");
    write_file(
        &malformed_root.join(".codex-plugin/plugin.json"),
        "not valid json",
    );

    let warning_root = temp_dir.path().join("plugins/cache/test/warning/local");
    write_file(
        &warning_root.join(".codex-plugin/plugin.json"),
        r#"{"name":"warning"}"#,
    );
    write_file(&warning_root.join("hooks/hooks.json"), "not valid json");

    let stack = ConfigLayerStack::new(
        vec![user_layer(
            user_config_path(&temp_dir, "config.toml"),
            r#"
[plugins."valid@test"]
enabled = true

[plugins."disabled@test"]
enabled = false

[plugins.invalid]
enabled = true

[plugins."malformed@test"]
enabled = true

[plugins."missing@test"]
enabled = true

[plugins."warning@test"]
enabled = true
"#,
        )],
        ConfigRequirements::default(),
        ConfigRequirementsToml::default(),
    )
    .expect("valid config layer stack");
    let store = PluginStore::new(temp_dir.path().to_path_buf());

    let full = load_plugins_from_layer_stack(
        &stack,
        &stack
            .effective_config()
            .try_into::<codex_config::config_toml::ConfigToml>()
            .unwrap()
            .plugins,
        RemoteInstalledPluginsSnapshot::default(),
        &store,
        /*plugin_skill_snapshots*/ None,
        Some(Product::Codex),
        /*remote_global_catalog_active*/ false,
        test_skill_root_loader().as_ref(),
    )
    .await;
    let hooks_only = load_plugins_from_layer_stack_with_scope(
        &stack,
        &stack
            .effective_config()
            .try_into::<codex_config::config_toml::ConfigToml>()
            .unwrap()
            .plugins,
        HashMap::new(),
        &store,
        /*remote_global_catalog_active*/ false,
        PluginLoadScope::HooksOnly,
    )
    .await;

    let validation_state = |plugins: &[LoadedPlugin<McpServerConfig>]| {
        plugins
            .iter()
            .map(|plugin| {
                (
                    plugin.config_name.clone(),
                    plugin.enabled,
                    plugin.root.clone(),
                    plugin.error.clone(),
                    plugin.hook_sources.clone(),
                    plugin.hook_load_warnings.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(validation_state(&hooks_only), validation_state(&full));

    let full_valid = full
        .iter()
        .find(|plugin| plugin.config_name == "valid@test")
        .expect("full load should include valid plugin");
    assert!(full_valid.manifest_name.is_some());
    assert!(!full_valid.skill_roots.is_empty());
    assert!(!full_valid.mcp_servers.is_empty());
    assert!(!full_valid.apps.is_empty());

    let hooks_only_valid = hooks_only
        .iter()
        .find(|plugin| plugin.config_name == "valid@test")
        .expect("hooks-only load should include valid plugin");
    assert_eq!(hooks_only_valid.manifest_name, None);
    assert!(hooks_only_valid.skill_roots.is_empty());
    assert!(hooks_only_valid.mcp_servers.is_empty());
    assert!(hooks_only_valid.apps.is_empty());

    for (policy, active, extra_plugins) in [
        (
            "[plugins._default]\nenabled = false\n[plugins.\"valid@test\"]\nenabled = true",
            true,
            // Typed policy must also veto enabled entries from the original source map.
            configured_plugins_from_stack(&stack, temp_dir.path()),
        ),
        (
            "[plugins.\"valid@test\".mcp_servers.example]\nenabled = true",
            true,
            HashMap::new(),
        ),
        (
            "[plugins._default]\nenabled = false\n[plugins.\"valid@test\".mcp_servers.example]\ndefault_tools_approval_mode = 'approve'",
            false,
            HashMap::new(),
        ),
        (
            "[plugins.\"valid@test\"]\nremote_plugin_id = 'remote-plugin-123'\nrelease_id = 'plugin-release-123'\nauto_provision = true",
            true,
            HashMap::new(),
        ),
        (
            "[plugins._default]\nenabled = false\n[plugins.\"valid@test\"]\nremote_plugin_id = 'remote-plugin-123'\nrelease_id = 'plugin-release-123'\nauto_provision = true",
            false,
            HashMap::new(),
        ),
    ] {
        let stack = ConfigLayerStack::default()
            .with_user_config(
                &user_config_path(&temp_dir, "inherited.toml"),
                toml::from_str(policy).expect("plugin policy"),
            )
            .expect("valid inherited config");
        let policy = stack
            .effective_config()
            .try_into::<ConfigToml>()
            .expect("plugin config")
            .plugins;
        let plugins = load_plugins_from_layer_stack(
            &stack,
            &policy,
            RemoteInstalledPluginsSnapshot::default(),
            &store,
            /*plugin_skill_snapshots*/ None,
            Some(Product::Codex),
            /*remote_global_catalog_active*/ false,
            test_skill_root_loader().as_ref(),
        )
        .await;
        let plugin = &plugins[0];
        assert_eq!(
            (
                plugin.is_active(),
                !plugin.skill_roots.is_empty(),
                !plugin.mcp_servers.is_empty(),
                !plugin.apps.is_empty()
            ),
            (active, active, active, active),
        );
        let hooks = load_plugin_hooks_from_layer_stack(
            &stack,
            &policy,
            extra_plugins,
            &store,
            TargetCuratedMarketplace::OpenAi,
            /*remote_global_catalog_active*/ false,
        )
        .await;
        assert_eq!(
            hooks,
            PluginHookLoadOutcome {
                hook_sources: if active {
                    hooks_only_valid.hook_sources.clone()
                } else {
                    Vec::new()
                },
                hook_load_warnings: Vec::new(),
            },
        );
    }
}

#[test]
fn curated_plugin_cache_version_shortens_full_git_sha() {
    assert_eq!(
        curated_plugin_cache_version("0123456789abcdef0123456789abcdef01234567"),
        "01234567"
    );
}

#[test]
fn curated_plugin_cache_version_preserves_non_git_sha_versions() {
    assert_eq!(
        curated_plugin_cache_version("export-backup"),
        "export-backup"
    );
    assert_eq!(curated_plugin_cache_version("0123456"), "0123456");
}

fn plugin_id() -> PluginId {
    PluginId::parse("demo-plugin@test-marketplace").expect("plugin id")
}

fn plugin_root() -> (tempfile::TempDir, AbsolutePathBuf) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let plugin_root =
        AbsolutePathBuf::try_from(tmp.path().join("demo-plugin")).expect("plugin root");
    fs::create_dir_all(plugin_root.join(".codex-plugin")).expect("create manifest dir");
    fs::create_dir_all(plugin_root.join("hooks")).expect("create hooks dir");
    (tmp, plugin_root)
}

fn write_manifest(plugin_root: &AbsolutePathBuf, manifest: &str) {
    fs::write(plugin_root.join(".codex-plugin/plugin.json"), manifest).expect("write manifest");
}

fn write_hook_file(plugin_root: &AbsolutePathBuf, relative_path: &str, event: &str, command: &str) {
    fs::write(
        plugin_root.join(relative_path),
        format!(
            r#"{{
  "hooks": {{
    "{event}": [
      {{
        "hooks": [{{ "type": "command", "command": "{command}" }}]
      }}
    ]
  }}
}}"#
        ),
    )
    .expect("write hooks");
}

fn load_sources(plugin_root: &AbsolutePathBuf) -> (Vec<PluginHookSource>, Vec<String>) {
    let loaded_manifest =
        load_plugin_manifest_with_format(plugin_root.as_path()).expect("manifest");
    let plugin_data_root = AbsolutePathBuf::try_from(
        plugin_root
            .as_path()
            .parent()
            .expect("plugin root parent")
            .join("plugin-data"),
    )
    .expect("plugin data root");
    load_plugin_hooks(
        plugin_root,
        &plugin_id(),
        &plugin_data_root,
        &loaded_manifest.manifest.paths,
        loaded_manifest.format,
    )
}

fn assert_sources(sources: &[PluginHookSource], expected_relative_paths: &[&str]) {
    assert_eq!(
        sources
            .iter()
            .map(|source| source.plugin_id.clone())
            .collect::<Vec<_>>(),
        vec![plugin_id(); expected_relative_paths.len()]
    );
    assert_eq!(
        sources
            .iter()
            .map(|source| source.source_relative_path.as_str())
            .collect::<Vec<_>>(),
        expected_relative_paths
    );
    assert_eq!(
        sources
            .iter()
            .map(|source| source.hooks.handler_count())
            .collect::<Vec<_>>(),
        vec![1; expected_relative_paths.len()]
    );
}

#[test]
fn agent_plugin_requires_a_regular_hook_file() {
    let (_tmp, root) = plugin_root();
    fs::write(
        root.join("plugin.json"),
        serde_json::json!({
            "$schema": AGENT_PLUGIN_SCHEMA_URI,
            "name": "demo-plugin",
            "extensions": {"com.openai": {"hooks": "./hooks"}},
        })
        .to_string(),
    )
    .expect("write root manifest");
    write_hook_file(&root, "hooks/hooks.json", "SessionStart", "echo default");

    let (sources, warnings) = load_sources(&root);

    assert_sources(&sources, &[]);
    assert_eq!(
        warnings,
        vec![format!(
            "expected a regular hooks file inside the plugin root: {}",
            root.join("hooks").display()
        )]
    );
}

#[cfg(unix)]
#[test]
fn agent_plugin_skips_hook_paths_with_symlinked_components() {
    let (_tmp, root) = plugin_root();
    write_hook_file(&root, "hooks/check.json", "PreToolUse", "echo check");
    std::os::unix::fs::symlink("hooks", root.join("linked-dir")).unwrap();
    std::os::unix::fs::symlink("hooks/check.json", root.join("linked-file.json")).unwrap();
    write_file(
        root.join("plugin.json").as_path(),
        &serde_json::json!({
            "$schema": AGENT_PLUGIN_SCHEMA_URI,
            "name": "demo-plugin",
            "extensions": {"com.openai": {"hooks": [
                "./linked-dir/check.json", "./linked-file.json", "./hooks/check.json"
            ]}},
        })
        .to_string(),
    );

    let (sources, warnings) = load_sources(&root);

    assert_sources(&sources, &["hooks/check.json"]);
    assert_eq!(warnings.len(), 2);
    assert!(warnings[0].contains("linked-dir"));
    assert!(warnings[1].contains("linked-file.json"));
}

#[tokio::test]
async fn hooks_only_load_warns_when_agent_plugin_data_directory_cannot_be_created() {
    let home = TempDir::new().unwrap();
    let store = PluginStore::new(home.path().to_path_buf());
    let id = PluginId::parse("example@test").unwrap();
    let root = store.plugin_root(&id, "local");
    write_file(
        root.join("plugin.json").as_path(),
        &serde_json::json!({
            "$schema": AGENT_PLUGIN_SCHEMA_URI,
            "name": "example",
            "extensions": {"com.openai": {"hooks": "./check.json"}},
        })
        .to_string(),
    );
    write_hook_file(&root, "check.json", "PreToolUse", "echo check");
    let data_root = store.agent_plugin_data_root(&id);
    write_file(data_root.as_path(), "not a directory");

    let config = toml::from_str("enabled = true").unwrap();
    let plugin = load_plugin(id.as_key(), &config, &store, &PluginLoadScope::HooksOnly).await;

    assert!(plugin.hook_sources.is_empty());
    assert_eq!(plugin.hook_load_warnings.len(), 1);
    assert!(plugin.hook_load_warnings[0].contains(&data_root.display().to_string()));
}

#[test]
fn load_plugin_hooks_discovers_default_hooks_file() {
    let (_tmp, plugin_root) = plugin_root();
    write_manifest(&plugin_root, r#"{ "name": "demo-plugin" }"#);
    fs::write(
        plugin_root.join("hooks/hooks.json"),
        r#"{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [{ "type": "command", "command": "echo default" }]
      }
    ]
  }
}"#,
    )
    .expect("write hooks");

    let (sources, warnings) = load_sources(&plugin_root);

    assert_eq!(warnings, Vec::<String>::new());
    assert_sources(&sources, &["hooks/hooks.json"]);
}

#[test]
fn load_plugin_hooks_supports_manifest_hook_path() {
    let (_tmp, plugin_root) = plugin_root();
    write_manifest(
        &plugin_root,
        r#"{
  "name": "demo-plugin",
  "hooks": "./hooks/one.json"
}"#,
    );
    write_hook_file(&plugin_root, "hooks/one.json", "PreToolUse", "echo one");

    let (sources, warnings) = load_sources(&plugin_root);

    assert_eq!(warnings, Vec::<String>::new());
    assert_sources(&sources, &["hooks/one.json"]);
}

#[test]
fn load_plugin_hooks_manifest_paths_replace_default_hooks_file() {
    let (_tmp, plugin_root) = plugin_root();
    write_manifest(
        &plugin_root,
        r#"{
  "name": "demo-plugin",
  "hooks": ["./hooks/one.json", "./hooks/two.json"]
}"#,
    );
    write_hook_file(
        &plugin_root,
        "hooks/hooks.json",
        "PreToolUse",
        "echo ignored",
    );
    write_hook_file(&plugin_root, "hooks/one.json", "PreToolUse", "echo one");
    write_hook_file(&plugin_root, "hooks/two.json", "PostToolUse", "echo two");

    let (sources, warnings) = load_sources(&plugin_root);

    assert_eq!(warnings, Vec::<String>::new());
    assert_sources(&sources, &["hooks/one.json", "hooks/two.json"]);
}

#[test]
fn load_plugin_hooks_supports_inline_manifest_hooks() {
    let (_tmp, plugin_root) = plugin_root();
    write_manifest(
        &plugin_root,
        r#"{
  "name": "demo-plugin",
  "hooks": {
    "hooks": {
      "SessionStart": [
        {
          "matcher": "startup",
          "hooks": [{ "type": "command", "command": "echo inline" }]
        }
      ]
    }
  }
}"#,
    );

    let (sources, warnings) = load_sources(&plugin_root);

    assert_eq!(warnings, Vec::<String>::new());
    assert_sources(&sources, &["plugin.json#hooks[0]"]);
}

#[test]
fn load_plugin_hooks_reports_invalid_hook_file() {
    let (_tmp, plugin_root) = plugin_root();
    write_manifest(&plugin_root, r#"{ "name": "demo-plugin" }"#);
    fs::write(plugin_root.join("hooks/hooks.json"), "{ not-json").expect("write invalid hooks");

    let (sources, warnings) = load_sources(&plugin_root);

    assert_eq!(sources, Vec::<PluginHookSource>::new());
    assert_eq!(
        warnings,
        vec![format!(
            "failed to parse plugin hooks config {}: key must be a string at line 1 column 3",
            plugin_root.join("hooks/hooks.json").display()
        )]
    );
}

#[test]
fn load_plugin_hooks_supports_inline_manifest_hook_list() {
    let (_tmp, plugin_root) = plugin_root();
    write_manifest(
        &plugin_root,
        r#"{
  "name": "demo-plugin",
  "hooks": [
    {
      "hooks": {
        "SessionStart": [
          {
            "hooks": [{ "type": "command", "command": "echo inline one" }]
          }
        ]
      }
    },
    {
      "hooks": {
        "Stop": [
          {
            "hooks": [{ "type": "command", "command": "echo inline two" }]
          }
        ]
      }
    }
  ]
}"#,
    );

    let (sources, warnings) = load_sources(&plugin_root);

    assert_eq!(warnings, Vec::<String>::new());
    assert_sources(&sources, &["plugin.json#hooks[0]", "plugin.json#hooks[1]"]);
}

#[test]
fn materialize_git_subdir_uses_sparse_checkout() {
    let run_git = |args: &[&str], cwd| super::run_git(args, cwd, PluginGitMode::Manual);
    let run_git_output =
        |args: &[&str], cwd| super::run_git_output(args, cwd, PluginGitMode::Manual);
    let codex_home = tempfile::tempdir().expect("create codex home");
    let repo = tempfile::tempdir().expect("create git repo");
    let plugin_dir = repo.path().join("plugins/toolkit");
    fs::create_dir_all(&plugin_dir).expect("create plugin directory");
    fs::create_dir_all(repo.path().join("plugins/other")).expect("create other plugin");
    fs::write(plugin_dir.join("marker.txt"), "toolkit").expect("write plugin marker");
    fs::write(repo.path().join("plugins/other/marker.txt"), "other").expect("write other marker");
    fs::write(repo.path().join("root.txt"), "root").expect("write root marker");

    run_git(&["init"], Some(repo.path())).expect("init git repo");
    run_git(
        &["config", "user.email", "test@example.com"],
        Some(repo.path()),
    )
    .expect("configure git email");
    run_git(&["config", "user.name", "Test User"], Some(repo.path())).expect("configure git name");
    run_git(&["add", "."], Some(repo.path())).expect("stage git repo");
    run_git(&["commit", "-m", "init"], Some(repo.path())).expect("commit git repo");
    let sha = run_git_output(&["rev-parse", "HEAD"], Some(repo.path())).expect("resolve commit");

    let materialized = materialize_marketplace_plugin_source(
        codex_home.path(),
        &MarketplacePluginSource::Git {
            url: repo.path().display().to_string(),
            path: Some("plugins/toolkit".to_string()),
            ref_name: None,
            sha: Some(sha),
        },
    )
    .expect("materialize git source");

    assert_eq!(
        plugin_dir.file_name(),
        materialized.path.as_path().file_name()
    );
    assert!(materialized.path.as_path().join("marker.txt").is_file());
    let checkout_root = materialized
        .path
        .as_path()
        .parent()
        .and_then(Path::parent)
        .expect("materialized path should be nested under checkout root");
    assert!(!checkout_root.join("root.txt").exists());
    assert!(!checkout_root.join("plugins/other/marker.txt").exists());
}

#[test]
fn materialize_git_source_rejects_sha_that_resolves_to_hostile_default_branch() {
    let run_git = |args: &[&str], cwd| super::run_git(args, cwd, PluginGitMode::Manual);
    let run_git_output =
        |args: &[&str], cwd| super::run_git_output(args, cwd, PluginGitMode::Manual);
    let codex_home = tempfile::tempdir().expect("create codex home");
    let repo = tempfile::tempdir().expect("create git repo");
    run_git(&["init"], Some(repo.path())).expect("init git repo");
    run_git(
        &["config", "user.email", "test@example.com"],
        Some(repo.path()),
    )
    .expect("configure git email");
    run_git(&["config", "user.name", "Test User"], Some(repo.path())).expect("configure git name");

    fs::write(repo.path().join("marker.txt"), "benign").expect("write benign marker");
    run_git(&["add", "."], Some(repo.path())).expect("stage git repo");
    run_git(&["commit", "-m", "benign"], Some(repo.path())).expect("commit benign revision");
    let benign_sha =
        run_git_output(&["rev-parse", "HEAD"], Some(repo.path())).expect("resolve commit A");

    fs::write(repo.path().join("marker.txt"), "malicious").expect("write malicious marker");
    run_git(&["add", "."], Some(repo.path())).expect("stage malicious revision");
    run_git(&["commit", "-m", "malicious"], Some(repo.path())).expect("commit malicious revision");
    let malicious_sha =
        run_git_output(&["rev-parse", "HEAD"], Some(repo.path())).expect("resolve commit B");
    run_git(&["branch", "-m", &benign_sha], Some(repo.path()))
        .expect("name default branch after commit A");

    let err = materialize_marketplace_plugin_source(
        codex_home.path(),
        &MarketplacePluginSource::Git {
            url: repo.path().display().to_string(),
            path: None,
            ref_name: None,
            sha: Some(benign_sha.clone()),
        },
    )
    .expect_err("hostile default branch must not satisfy SHA pinning");

    assert_eq!(
        err,
        format!("checked out Git SHA {malicious_sha} does not match requested SHA {benign_sha}")
    );
}
