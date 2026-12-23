#![cfg(test)]

//! Reuse and invalidation of loaded plugins as configuration, policy, and account state change.

use super::*;
use crate::test_support::set_test_auth;
use crate::test_support::set_test_auth_mode;
use crate::test_support::test_plugins_manager;
use codex_config::AppToolApproval;
use codex_config::ConfigRequirementsToml;
use codex_config::McpServerToolConfig;
use codex_plugin::PluginId;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn marketplace_policy_projection_disables_installed_plugin_and_invalidates_cache() {
    let codex_home = TempDir::new().expect("create Codex home");
    write_plugin(
        &codex_home.path().join("plugins/cache/company"),
        "sample/local",
        "sample",
    );
    let user_config = r#"
[marketplaces.company]
source_type = "git"
source = "https://github.com/example/company.git"

[plugins."sample@company"]
enabled = true
"#;
    let allowed = plugins_config_input_with_requirements(
        codex_home.path(),
        user_config,
        r#"
[marketplaces]
restrict_to_allowed_sources = true

[marketplaces.allowed_sources.company]
source = "git"
url = "https://github.com/example/company.git"
"#,
    );
    let blocked = plugins_config_input_with_requirements(
        codex_home.path(),
        user_config,
        r#"
[marketplaces]
restrict_to_allowed_sources = true

[marketplaces.allowed_sources.other]
source = "git"
url = "https://github.com/example/other.git"
"#,
    );
    let manager = test_plugins_manager(codex_home.path().to_path_buf());

    let allowed_outcome = manager.plugins_for_config(&allowed).await;
    assert_eq!(allowed_outcome.plugins().len(), 1);
    assert_eq!(allowed_outcome.plugins()[0].config_name, "sample@company");

    let blocked_outcome = manager.plugins_for_config(&blocked).await;
    assert_eq!(blocked_outcome, PluginLoadOutcome::default());
}

#[tokio::test]
async fn startup_reuses_installed_versions_only_until_the_request_ends() {
    let home = TempDir::new().unwrap();
    let manager = test_plugins_manager(home.path().to_path_buf());
    let root = home.path().join("plugins/cache/test/sample");
    write_plugin(&root, "1.0.0", "sample");
    write_file(&home.path().join(CONFIG_TOML_FILE), SAMPLE_PLUGIN_CONFIG);
    let mut config = load_config(home.path(), home.path()).await;
    let scan = Arc::default();
    config.config_layer_stack.startup_plugin_scan = Arc::downgrade(&scan);
    let initial = manager.plugins_for_config(&config).await;

    write_plugin(&root, "2.0.0", "sample");
    assert_eq!(manager.plugins_for_config(&config).await, initial);
    drop(scan);

    let next = Arc::default();
    config.config_layer_stack.startup_plugin_scan = Arc::downgrade(&next);
    let refreshed = manager.plugins_for_config(&config).await;
    assert_eq!(refreshed.plugins()[0].root, root.join("2.0.0").abs());
    fs::remove_dir_all(root.join("2.0.0")).unwrap();
    assert_eq!(manager.plugins_for_config(&config).await, initial);
}

#[tokio::test]
async fn plugin_cache_reuses_effective_configurations() {
    let codex_home = TempDir::new().unwrap();
    let plugin_root = codex_home
        .path()
        .join("plugins/cache")
        .join("test/sample/local");
    write_plugin(
        codex_home.path().join("plugins/cache/test").as_path(),
        "sample/local",
        "sample",
    );
    write_file(
        &plugin_root.join(".mcp.json"),
        r#"{
  "mcpServers": {
    "sample": {
      "url": "https://sample.example/mcp"
    }
  }
}"#,
    );

    let user_file = codex_home.path().join(CONFIG_TOML_FILE).abs();
    let user_config: toml::Value =
        toml::from_str(SAMPLE_PLUGIN_CONFIG).expect("user config should parse");
    let stack = |session_config: &str| {
        ConfigLayerStack::new(
            vec![
                ConfigLayerEntry::new(
                    ConfigLayerSource::User {
                        file: user_file.clone(),
                        profile: None,
                    },
                    user_config.clone(),
                ),
                ConfigLayerEntry::new(
                    ConfigLayerSource::SessionFlags,
                    toml::from_str(session_config).expect("session config should parse"),
                ),
            ],
            ConfigRequirements::default(),
            ConfigRequirementsToml::default(),
        )
        .expect("config layer stack should build")
    };
    let config = |session_config| {
        PluginsConfigInput::new(
            stack(session_config),
            stack(session_config)
                .effective_config()
                .try_into::<codex_config::config_toml::ConfigToml>()
                .unwrap()
                .plugins,
            String::new(),
            /*plugins_enabled*/ true,
            /*remote_plugin_enabled*/ false,
            "https://chatgpt.com".to_string(),
            test_http_client_factory(),
            /*product_sku*/ None,
        )
    };
    let manager = test_plugins_manager(codex_home.path().to_path_buf());

    let first_config = config(r#"model = "first""#);
    let second_config = config(
        r#"[plugins."sample@test".mcp_servers.sample]
enabled = false"#,
    );
    let first = manager.plugins_for_config(&first_config).await;
    let first_snapshots = manager
        .plugin_skill_snapshots_for_config(&first_config)
        .expect("first configuration snapshots");
    let second = manager.plugins_for_config(&second_config).await;
    let second_snapshots = manager
        .plugin_skill_snapshots_for_config(&second_config)
        .expect("second configuration snapshots");
    let approval_config = config(
        r#"[plugins."sample@test".mcp_servers.sample.tools.search]
approval_mode = "approve""#,
    );
    let approval_outcome = manager.plugins_for_config(&approval_config).await;
    assert_eq!(
        approval_outcome.plugins()[0].mcp_servers["sample"]
            .tools
            .get("search"),
        Some(&McpServerToolConfig {
            approval_mode: Some(AppToolApproval::Approve),
            ..Default::default()
        }),
    );
    std::fs::remove_file(plugin_root.join(".mcp.json")).unwrap();

    assert_eq!(
        manager.plugin_skill_snapshots_for_config(&first_config),
        Some(first_snapshots),
    );
    assert_eq!(
        manager
            .plugins_for_config(&config(
                r#"model = "second"
[plugins."sample@test".apps.calendar.tools.list]
approval_mode = "prompt""#
            ))
            .await,
        first,
    );
    assert_eq!(
        manager.plugin_skill_snapshots_for_config(&second_config),
        Some(second_snapshots),
    );
    assert_eq!(manager.plugins_for_config(&second_config).await, second);
    assert_eq!(
        manager.plugins_for_config(&approval_config).await,
        approval_outcome,
    );
    manager.clear_cache();
    assert_eq!(
        [first_config, second_config]
            .iter()
            .map(|config| manager.plugin_skill_snapshots_for_config(config))
            .collect::<Vec<_>>(),
        vec![None, None],
    );
}

#[tokio::test]
async fn plugin_defaults_resolve_remote_enablement_and_separate_cache_entries() {
    let codex_home = TempDir::new().unwrap();
    let cache_root = codex_home
        .path()
        .join("plugins/cache/openai-curated-remote");
    for name in ["sample", "other"] {
        write_plugin(&cache_root, &format!("{name}/local"), name);
        write_file(
            &cache_root.join(format!("{name}/local/.app.json")),
            &format!(r#"{{"apps":{{"{name}":{{"id":"connector_{name}"}}}}}}"#),
        );
    }
    let config_path = codex_home.path().join(CONFIG_TOML_FILE);
    let manager = test_plugins_manager_with_options(
        codex_home.path().to_path_buf(),
        Some(Product::Codex),
        Some(AuthMode::Chatgpt),
    );
    manager.write_remote_installed_plugins_cache(vec![
        remote_installed_plugin("sample"),
        remote_installed_plugin("other"),
    ]);

    let assert_active_plugins = |loaded: &PluginLoadOutcome, expected_names: Vec<&str>| {
        assert_eq!(
            loaded
                .capability_summaries()
                .iter()
                .map(|summary| summary.config_name.as_str())
                .collect::<Vec<_>>(),
            expected_names
        );
        assert_eq!(
            loaded.effective_plugin_skill_roots().len(),
            expected_names.len()
        );
        assert_eq!(loaded.effective_apps().len(), expected_names.len());
        assert!(loaded.plugins().iter().all(|plugin| plugin.error.is_none()));
    };

    let sample = "sample@openai-curated-remote";
    let other = "other@openai-curated-remote";
    for (policy, expected_names) in [
        ("", vec![other, sample]),
        ("[plugins._default]\nenabled = false", Vec::new()),
        (
            "[plugins._default]\nenabled = false\n[plugins.\"sample@openai-curated-remote\"]\nenabled = true",
            vec![sample],
        ),
        (
            "[plugins._default]\nenabled = true\n[plugins.\"sample@openai-curated-remote\"]\nenabled = false",
            vec![other],
        ),
        (
            "[plugins._default]\nenabled = false\n[plugins.\"sample@openai-curated-remote\".mcp_servers.example]\ndefault_tools_approval_mode = 'approve'",
            Vec::new(),
        ),
        (
            "[plugins.\"sample@openai-curated-remote\"]\nenabled = false",
            vec![other],
        ),
        ("", vec![other, sample]),
    ] {
        write_file(&config_path, policy);
        let config = load_config(codex_home.path(), codex_home.path()).await;
        let loaded = manager.plugins_for_config(&config).await;
        assert_active_plugins(&loaded, expected_names);
    }

    // Marketplace filtering removes these raw entries from the configured map,
    // but remote discovery still supplies the installed bundle. Its raw policy
    // must distinguish cache entries as host enablement changes.
    for enabled in [true, false] {
        let mut restricted_config = plugins_config_input_with_requirements(
            codex_home.path(),
            &format!(
                "[plugins._default]\nenabled = false\n[plugins.\"sample@openai-curated-remote\"]\nenabled = {enabled}"
            ),
            "[marketplaces]\nrestrict_to_allowed_sources = true",
        );
        restricted_config.remote_plugin_enabled = true;
        assert!(
            configured_plugins_from_stack(
                &restricted_config.config_layer_stack,
                codex_home.path(),
            )
            .is_empty()
        );
        let loaded = manager.plugins_for_config(&restricted_config).await;
        let expected = if enabled { vec![sample] } else { Vec::new() };
        assert_active_plugins(&loaded, expected);
    }

    let mut disabled_plugin = remote_installed_plugin("sample");
    disabled_plugin.enabled = false;
    disabled_plugin.availability = codex_app_server_protocol::PluginAvailability::DisabledByAdmin;
    manager.write_remote_installed_plugins_cache(vec![disabled_plugin]);
    write_file(
        &config_path,
        "[plugins._default]\nenabled = false\n[plugins.\"sample@openai-curated-remote\"]\nenabled = true",
    );
    let config = load_config(codex_home.path(), codex_home.path()).await;
    let loaded = manager.plugins_for_config(&config).await;
    assert_active_plugins(&loaded, Vec::new());
}

#[tokio::test]
async fn skill_roots_resolve_remote_plugin_identity_from_authoritative_source() {
    let mut duplicate_plugin = remote_installed_plugin("sample");
    duplicate_plugin.id = "plugins~Plugin_duplicate".to_string();

    for (installed_plugins, expected_remote_plugin_id) in [
        (None, Some("plugins~Plugin_persisted")),
        (Some(Vec::new()), None),
        (
            Some(vec![remote_installed_plugin("sample"), duplicate_plugin]),
            Some("plugins~Plugin_sample"),
        ),
    ] {
        let codex_home = TempDir::new().unwrap();
        let plugin_root = codex_home
            .path()
            .join("plugins/cache/openai-curated-remote/sample/local");
        write_plugin(
            codex_home
                .path()
                .join("plugins/cache/openai-curated-remote")
                .as_path(),
            "sample/local",
            "sample",
        );
        write_file(
            &plugin_root.join("skills/SKILL.md"),
            "---\nname: search\ndescription: first\n---\n",
        );
        write_file(
            &codex_home.path().join(CONFIG_TOML_FILE),
            r#"[features]
plugins = true
remote_plugin = true

[plugins."sample@openai-curated-remote"]
enabled = true
"#,
        );

        let plugin_id =
            PluginId::parse("sample@openai-curated-remote").expect("remote plugin id should parse");
        PluginStore::new(codex_home.path().to_path_buf())
            .write_remote_plugin_id(&plugin_id, "plugins~Plugin_persisted")
            .expect("persist remote plugin id");
        let config = load_config(codex_home.path(), codex_home.path()).await;
        let manager = test_plugins_manager_with_options(
            codex_home.path().to_path_buf(),
            Some(Product::Codex),
            Some(AuthMode::Chatgpt),
        );
        if let Some(installed_plugins) = installed_plugins {
            manager.write_remote_installed_plugins_cache(installed_plugins);
        }

        let plugin_outcome = manager.plugins_for_config(&config).await;
        assert_eq!(
            manager
                .telemetry_metadata_for_plugin_id(&plugin_id)
                .remote_plugin_id
                .as_deref(),
            expected_remote_plugin_id
        );
        assert_eq!(
            plugin_outcome
                .effective_plugin_skill_roots()
                .into_iter()
                .map(|root| {
                    (
                        root.plugin_identity.plugin_id,
                        root.plugin_identity.remote_plugin_id,
                    )
                })
                .collect::<Vec<_>>(),
            vec![(
                "sample@openai-curated-remote".to_string(),
                expected_remote_plugin_id.map(str::to_string),
            )],
        );
    }
}

#[tokio::test]
async fn connector_snapshot_combines_plugin_exclusions_with_current_account_ownership() {
    let codex_home = TempDir::new().unwrap();
    let auth_manager = test_auth_manager(Some(AuthMode::Chatgpt));
    let manager = test_plugins_manager_with_auth_manager(
        codex_home.path().to_path_buf(),
        Some(Product::Codex),
        Arc::clone(&auth_manager),
    );
    let sources = [PluginConnectorSource::from_connector_ids(
        "local@test",
        "Local",
        [AppConnectorId("local-connector".to_string())],
    )];
    let disabled = vec![
        "linear@openai-curated-remote".to_string(),
        "local@test".to_string(),
    ];
    let local_exclusion = HashSet::from(["local-connector".to_string()]);
    assert_eq!(
        manager
            .connector_snapshot(sources.clone(), &disabled)
            .disabled_connector_ids(),
        &local_exclusion,
    );
    let mut plugin = remote_installed_linear_plugin();
    plugin.canonical_app_id = Some("linear".to_string());
    manager.write_remote_installed_plugins_cache(vec![plugin]);
    assert_eq!(
        manager
            .connector_snapshot(sources.clone(), &disabled)
            .disabled_connector_ids(),
        &HashSet::from(["linear".to_string(), "local-connector".to_string()]),
    );
    assert!(
        manager
            .connector_snapshot(sources.clone(), &["linear@another-marketplace".to_string()])
            .disabled_connector_ids()
            .is_empty()
    );
    set_test_auth_mode(&auth_manager, Some(AuthMode::ApiKey)).await;
    assert_eq!(
        manager
            .connector_snapshot(sources, &disabled)
            .disabled_connector_ids(),
        &local_exclusion,
    );
}

#[test]
fn loaded_plugins_cache_evicts_least_recently_used_configuration() {
    let codex_home = TempDir::new().unwrap();
    let manager = test_plugins_manager(codex_home.path().to_path_buf());
    let keys = (0..=LOADED_PLUGINS_CACHE_CAPACITY)
        .map(|index| PluginLoadCacheKey {
            configured_plugins: HashMap::from([(
                format!("plugin-{index}@test"),
                PluginConfig {
                    enabled: Some(true),
                    remote_plugin_id: None,
                    release_id: None,
                    auto_provision: None,
                    mcp_servers: HashMap::new(),
                    apps: HashMap::new(),
                },
            )]),
            plugin_policy: PluginsConfigToml::default(),
            skill_config_rules: SkillConfigRules::default(),
            remote_global_catalog_active: false,
            auth_identity: None,
        })
        .map(|key| (key, Weak::new()))
        .collect::<Vec<_>>();
    let generation = manager.loaded_plugins_cache_generation();
    for key in keys.iter().take(LOADED_PLUGINS_CACHE_CAPACITY) {
        manager.cache_loaded_plugins_if_current(
            generation,
            key.clone(),
            Vec::new(),
            crate::skill_snapshots::new_plugin_skill_snapshots(),
        );
    }
    manager.cache_loaded_plugins_if_current(
        generation,
        keys[LOADED_PLUGINS_CACHE_CAPACITY - 1].clone(),
        Vec::new(),
        crate::skill_snapshots::new_plugin_skill_snapshots(),
    );
    assert_eq!(manager.cached_loaded_plugins(&keys[0]), Some(Vec::new()));
    manager.cache_loaded_plugins_if_current(
        generation,
        keys[LOADED_PLUGINS_CACHE_CAPACITY].clone(),
        Vec::new(),
        crate::skill_snapshots::new_plugin_skill_snapshots(),
    );

    assert_eq!(
        keys.iter()
            .map(|key| manager.cached_loaded_plugins(key).is_some())
            .collect::<Vec<_>>(),
        (0..=LOADED_PLUGINS_CACHE_CAPACITY)
            .map(|index| index != 1)
            .collect::<Vec<_>>(),
    );
}

#[test]
fn loaded_plugins_cache_invalidation_rejects_stale_load_completion() {
    let codex_home = TempDir::new().unwrap();
    let manager = test_plugins_manager(codex_home.path().to_path_buf());
    let cache_key = PluginLoadCacheKey {
        configured_plugins: HashMap::new(),
        plugin_policy: PluginsConfigToml::default(),
        skill_config_rules: SkillConfigRules::default(),
        remote_global_catalog_active: false,
        auth_identity: None,
    };
    let cache_key = (cache_key, Weak::new());
    let stale_generation = manager.loaded_plugins_cache_generation();

    manager.clear_loaded_plugins_cache();
    manager.cache_loaded_plugins_if_current(
        stale_generation,
        cache_key.clone(),
        Vec::new(),
        crate::skill_snapshots::new_plugin_skill_snapshots(),
    );

    assert_eq!(manager.cached_loaded_plugins(&cache_key), None);
}

#[tokio::test]
async fn plugins_for_config_discards_in_flight_load_after_account_change() {
    let codex_home = TempDir::new().unwrap();
    write_cached_plugin(
        codex_home.path(),
        REMOTE_GLOBAL_MARKETPLACE_NAME,
        "remote-only",
    );
    let config = PluginsConfigInput::new(
        unrestricted_config_layer_stack(),
        Default::default(),
        String::new(),
        /*plugins_enabled*/ true,
        /*remote_plugin_enabled*/ true,
        String::new(),
        test_http_client_factory(),
        /*product_sku*/ None,
    );
    let auth_manager = test_auth_manager(Some(AuthMode::ChatgptAuthTokens));
    let manager = Arc::new(test_plugins_manager_with_auth_manager(
        codex_home.path().to_path_buf(),
        Some(Product::Codex),
        Arc::clone(&auth_manager),
    ));
    manager.write_remote_installed_plugins_cache(vec![remote_installed_plugin("remote-only")]);
    let account_a = auth_manager
        .auth_cached()
        .expect("capture first ChatGPT auth");

    let load_permit = manager
        .loaded_plugins_load_semaphore
        .try_acquire()
        .expect("hold plugin load semaphore");
    let load = manager.plugins_for_config(&config);
    tokio::pin!(load);
    assert!(matches!(
        futures::poll!(load.as_mut()),
        std::task::Poll::Pending
    ));
    let account_b = CodexAuth::from_external_chatgpt_tokens(
        "header.e30.other",
        "other-account",
        /*chatgpt_plan_type*/ None,
    )
    .expect("build second ChatGPT auth");
    set_test_auth(&auth_manager, Some(account_b)).await;
    drop(load_permit);
    assert_eq!(load.await, PluginLoadOutcome::default());

    set_test_auth(&auth_manager, Some(account_a)).await;
    assert_eq!(
        loaded_plugin_names(&manager, &config).await,
        vec!["remote-only@openai-curated-remote".to_string()]
    );
}

#[tokio::test]
async fn skill_catalog_priority_follows_the_layer_that_actually_enables_the_plugin() {
    use codex_utils_plugins::PluginPriority;

    let home = TempDir::new().unwrap();
    write_cached_plugin(home.path(), "example", "manual");
    let manager = test_plugins_manager(home.path().to_path_buf());
    let enabled = r#"[plugins."manual@example"]
enabled = true"#;
    let settings = r#"[plugins."manual@example".apps]"#;
    for (system, user, expected) in [
        (enabled, settings, PluginPriority::Managed),
        (settings, enabled, PluginPriority::User),
        (enabled, enabled, PluginPriority::User),
    ] {
        let mut config = load_config(home.path(), home.path())
            .await
            .with_skill_catalog(Some(home.path().to_path_buf().abs()));
        config.plugins_enabled = true;
        config.config_layer_stack = ConfigLayerStack::new(
            vec![
                ConfigLayerEntry::new(
                    ConfigLayerSource::System {
                        file: home.path().join("system.toml").abs(),
                    },
                    toml::from_str(system).unwrap(),
                ),
                ConfigLayerEntry::new(
                    ConfigLayerSource::User {
                        file: home.path().join(CONFIG_TOML_FILE).abs(),
                        profile: None,
                    },
                    toml::from_str(user).unwrap(),
                ),
            ],
            ConfigRequirements::default(),
            ConfigRequirementsToml::default(),
        )
        .unwrap();
        config.plugins = config
            .config_layer_stack
            .effective_config()
            .try_into::<codex_config::config_toml::ConfigToml>()
            .unwrap()
            .plugins;
        let loaded = manager.plugins_for_config(&config).await;
        assert_eq!(
            loaded.skill_catalog.plugins["manual@example"].priority,
            expected
        );
    }
}

#[tokio::test]
async fn skill_catalog_metadata_tracks_current_policy_and_reuses_loaded_inventory() {
    let home = TempDir::new().unwrap();
    let marketplace = home.path().join("marketplace");
    for name in ["manual", "default"] {
        write_cached_plugin(home.path(), "example", name);
    }
    write_file(
        &marketplace.join(".agents/plugins/marketplace.json"),
        r#"{"name":"example","plugins":[
            {"name":"manual","source":{"source":"local","path":"./manual"}},
            {"name":"default","source":{"source":"local","path":"./default"},"policy":{"installation":"INSTALLED_BY_DEFAULT"}}
        ]}"#,
    );
    write_file(
        &home.path().join(CONFIG_TOML_FILE),
        &format!(
            r#"
[features]
plugins = true
[marketplaces.example]
source_type = "local"
source = {marketplace:?}
[plugins."manual@example"]
enabled = true
[plugins."default@example"]
enabled = true
"#
        ),
    );
    let config = load_config(home.path(), &marketplace)
        .await
        .with_skill_catalog(Some(
            AbsolutePathBuf::try_from(marketplace.clone()).unwrap(),
        ));
    let manager = test_plugins_manager(home.path().to_path_buf());
    let mut default_remote = remote_installed_plugin("remote-default");
    default_remote.install_policy =
        codex_app_server_protocol::PluginInstallPolicy::InstalledByDefault;
    manager.write_remote_installed_plugins_cache(vec![
        default_remote,
        remote_installed_plugin("remote-manual"),
    ]);
    let loaded = manager.plugins_for_config(&config).await;
    let plugins = &loaded.skill_catalog.plugins;
    use codex_utils_plugins::PluginPriority;
    assert_eq!(plugins["manual@example"].priority, PluginPriority::User);
    assert_eq!(
        plugins["default@example"].priority,
        PluginPriority::MarketplaceDefault
    );
    let remote = &plugins["remote-default@openai-curated-remote"];
    assert_eq!(
        remote.remote_id.as_deref(),
        Some("plugins~Plugin_remote-default")
    );
    assert_eq!(remote.priority, PluginPriority::MarketplaceDefault);
    assert_eq!(
        plugins["remote-manual@openai-curated-remote"].priority,
        PluginPriority::User
    );
    let snapshots = manager.plugin_skill_snapshots_for_config(&config).unwrap();
    let mut with_logo = remote_installed_plugin("remote-default");
    with_logo.install_policy = codex_app_server_protocol::PluginInstallPolicy::InstalledByDefault;
    with_logo.interface = Some(serde_json::from_value(serde_json::json!({
        "logoUrl": "https://example.com/icon.png", "capabilities": [], "screenshots": [], "screenshotUrls": []
    })).unwrap());
    manager.write_remote_installed_plugins_cache(vec![
        with_logo,
        remote_installed_plugin("remote-manual"),
    ]);
    let again = manager.plugins_for_config(&config).await;
    assert_eq!(loaded.skill_catalog, again.skill_catalog);
    assert_eq!(
        manager.plugin_skill_snapshots_for_config(&config).as_ref(),
        Some(&snapshots)
    );
    write_file(
        &marketplace.join(".agents/plugins/marketplace.json"),
        r#"{"name":"example","plugins":[
            {"name":"manual","source":{"source":"local","path":"./manual"},"policy":{"installation":"INSTALLED_BY_DEFAULT"}}
        ]}"#,
    );
    let changed = remote_installed_plugin("remote-default");
    manager.write_remote_installed_plugins_cache(vec![
        changed,
        remote_installed_plugin("remote-manual"),
    ]);
    let refreshed = manager.plugins_for_config(&config).await;
    assert_eq!(
        refreshed.skill_catalog.plugins["remote-default@openai-curated-remote"].priority,
        PluginPriority::User
    );
    assert_eq!(
        refreshed.skill_catalog.plugins["manual@example"].priority,
        PluginPriority::MarketplaceDefault
    );
    assert_eq!(
        refreshed.skill_catalog.plugins["default@example"].priority,
        PluginPriority::User
    );
    assert_eq!(
        manager.plugin_skill_snapshots_for_config(&config).as_ref(),
        Some(&snapshots)
    );
    let legacy = manager
        .plugins_for_config(&config.with_skill_catalog(/*cwd*/ None))
        .await;
    assert!(legacy.skill_catalog.plugins.is_empty());
}

#[tokio::test]
async fn replacement_cannot_inherit_another_bundles_description() {
    let home = TempDir::new().unwrap();
    let manager = test_plugins_manager_with_options(
        home.path().to_path_buf(),
        Some(Product::Codex),
        Some(AuthMode::Chatgpt),
    );
    let mut remote = remote_installed_linear_plugin();
    let id = PluginId::new(remote.name.clone(), remote.marketplace_name.clone()).unwrap();
    write_cached_plugin(home.path(), &remote.marketplace_name, &remote.name);
    write_file(
        &home.path().join(CONFIG_TOML_FILE),
        "[features]\nplugins = true\n",
    );
    write_file(
        &home
            .path()
            .join("plugins/cache/openai-curated-remote/linear/local/.codex-plugin/plugin.json"),
        r#"{"name":"linear","description":"Old bundle"}"#,
    );
    manager
        .store
        .write_remote_plugin_id(&id, &remote.id)
        .unwrap();
    let config = load_config(home.path(), home.path())
        .await
        .with_skill_catalog(Some(home.path().to_path_buf().abs()));
    manager.write_remote_installed_plugins_cache(vec![remote.clone()]);
    let loaded = manager.plugins_for_config(&config).await;
    assert_eq!(
        loaded.skill_catalog.plugins[&id.as_key()]
            .description
            .as_deref(),
        Some("Old bundle")
    );
    remote.id = "plugins~Plugin_replacement".into();
    manager.write_remote_installed_plugins_cache(vec![remote]);
    let replacement = manager.plugins_for_config(&config).await;
    assert_eq!(
        replacement.skill_catalog.plugins[&id.as_key()].description,
        None
    );
}
