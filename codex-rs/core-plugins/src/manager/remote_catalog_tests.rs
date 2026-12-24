#![cfg(test)]

//! How installed remote plugins contribute to marketplace listings and cached metadata.

use super::*;
use crate::remote::REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME;
use crate::test_support::set_test_auth_mode;
use crate::test_support::test_plugins_manager;
use codex_model_provider::AMAZON_BEDROCK_PROVIDER_ID;
use codex_plugin::PluginId;
use pretty_assertions::assert_eq;

#[test]
fn remote_installation_requires_a_materialized_package_and_matching_identity() {
    let home = TempDir::new().unwrap();
    let manager = test_plugins_manager(home.path().to_path_buf());
    let key = "sample@openai-curated-remote";
    let id = PluginId::parse(key).unwrap();
    let root = manager.store.plugin_root(&id, "1.0.0");
    let manifest = root.join(".codex-plugin/plugin.json");
    write_file(&manifest, r#"{"name":"sample","version":"1.0.0"}"#);

    let installed = |remote_id| manager.matching_remote_installation(key, remote_id);
    assert!(installed("owner").is_none());
    manager.store.write_remote_plugin_id(&id, "owner").unwrap();
    let installation = installed("owner").unwrap();
    assert_eq!(installation.version, "1.0.0");
    assert_eq!(installation.root, root);
    assert!(installed("different-owner").is_none());
    fs::remove_file(manifest.as_path()).unwrap();
    assert!(installed("owner").is_none());
}

#[tokio::test]
async fn remote_installed_cache_ignores_plugins_missing_local_cache() {
    let codex_home = TempDir::new().unwrap();
    write_file(
        &codex_home.path().join(CONFIG_TOML_FILE),
        r#"[features]
plugins = true
"#,
    );

    let config = load_config(codex_home.path(), codex_home.path()).await;
    let manager = test_plugins_manager(codex_home.path().to_path_buf());
    manager.write_remote_installed_plugins_cache(vec![remote_installed_linear_plugin()]);

    let outcome = manager.plugins_for_config(&config).await;
    assert_eq!(outcome, PluginLoadOutcome::default());
}

#[tokio::test]
async fn remote_installed_cache_prefers_local_curated_conflicts_when_remote_plugin_disabled() {
    let codex_home = TempDir::new().unwrap();
    write_file(
        &codex_home.path().join(CONFIG_TOML_FILE),
        r#"[features]
plugins = true
remote_plugin = false

[plugins."linear@openai-curated"]
enabled = true

[plugins."calendar@openai-curated"]
enabled = true

[plugins."linear@openai-api-curated"]
enabled = true
"#,
    );
    write_cached_plugin(codex_home.path(), "openai-curated", "linear");
    write_cached_plugin(codex_home.path(), "openai-curated", "calendar");
    write_cached_plugin(codex_home.path(), "openai-api-curated", "linear");
    write_cached_plugin(codex_home.path(), "openai-curated-remote", "linear");
    write_cached_plugin(codex_home.path(), "openai-curated-remote", "remote-only");

    let config = load_config(codex_home.path(), codex_home.path()).await;
    let manager = test_plugins_manager_with_options(
        codex_home.path().to_path_buf(),
        Some(Product::Codex),
        Some(AuthMode::Chatgpt),
    );
    manager.write_remote_installed_plugins_cache(vec![
        remote_installed_plugin("linear"),
        remote_installed_plugin("remote-only"),
    ]);

    assert_eq!(
        loaded_plugin_names(&manager, &config).await,
        vec![
            "calendar@openai-curated".to_string(),
            "linear@openai-curated".to_string(),
            "remote-only@openai-curated-remote".to_string(),
        ]
    );
}

#[tokio::test]
async fn api_curated_plugin_does_not_suppress_remote_curated_conflict_for_chatgpt() {
    let codex_home = TempDir::new().unwrap();
    write_file(
        &codex_home.path().join(CONFIG_TOML_FILE),
        r#"[features]
plugins = true
remote_plugin = false

[plugins."linear@openai-api-curated"]
enabled = true
"#,
    );
    write_cached_plugin(codex_home.path(), "openai-api-curated", "linear");
    write_cached_plugin(codex_home.path(), "openai-curated-remote", "linear");

    let config = load_config(codex_home.path(), codex_home.path()).await;
    let manager = test_plugins_manager_with_options(
        codex_home.path().to_path_buf(),
        Some(Product::Codex),
        Some(AuthMode::Chatgpt),
    );
    manager.write_remote_installed_plugins_cache(vec![remote_installed_plugin("linear")]);

    assert_eq!(
        loaded_plugin_names(&manager, &config).await,
        vec!["linear@openai-curated-remote".to_string()]
    );
}

#[tokio::test]
async fn remote_global_catalog_ignores_local_curated_plugins() {
    let codex_home = TempDir::new().unwrap();
    write_file(
        &codex_home.path().join(CONFIG_TOML_FILE),
        r#"[features]
plugins = true

[plugins."linear@openai-curated"]
enabled = true

[plugins."linear@openai-api-curated"]
enabled = true

[plugins."calendar@openai-curated"]
enabled = true
"#,
    );
    write_cached_plugin(codex_home.path(), "openai-curated", "linear");
    write_cached_plugin(codex_home.path(), "openai-api-curated", "linear");
    write_cached_plugin(codex_home.path(), "openai-curated", "calendar");
    write_cached_plugin(codex_home.path(), "openai-curated-remote", "linear");
    write_cached_plugin(codex_home.path(), "openai-curated-remote", "remote-only");

    let config = load_config(codex_home.path(), codex_home.path()).await;
    let manager = test_plugins_manager_with_options(
        codex_home.path().to_path_buf(),
        Some(Product::Codex),
        Some(AuthMode::Chatgpt),
    );
    manager.write_remote_installed_plugins_cache(vec![
        remote_installed_plugin("linear"),
        remote_installed_plugin("remote-only"),
    ]);

    assert_eq!(
        loaded_plugin_names(&manager, &config).await,
        vec![
            "linear@openai-curated-remote".to_string(),
            "remote-only@openai-curated-remote".to_string(),
        ]
    );
}

#[tokio::test]
async fn non_chatgpt_auth_rejects_cached_remote_curated_plugins_after_auth_switch() {
    let codex_home = TempDir::new().unwrap();
    write_file(
        &codex_home.path().join(CONFIG_TOML_FILE),
        r#"[features]
plugins = true

[plugins."linear@openai-curated"]
enabled = true

[plugins."linear@openai-api-curated"]
enabled = true
"#,
    );
    write_cached_plugin(codex_home.path(), "openai-curated", "linear");
    write_cached_plugin(codex_home.path(), "openai-api-curated", "linear");
    write_cached_plugin(codex_home.path(), "openai-curated-remote", "remote-only");

    let mut config = load_config(codex_home.path(), codex_home.path()).await;
    let auth_manager = test_auth_manager(/*auth_mode*/ None);
    set_test_auth_mode(&auth_manager, Some(AuthMode::Chatgpt)).await;
    let manager = test_plugins_manager_with_auth_manager(
        codex_home.path().to_path_buf(),
        Some(Product::Codex),
        Arc::clone(&auth_manager),
    );
    manager.write_remote_installed_plugins_cache(vec![remote_installed_plugin("remote-only")]);
    assert_eq!(
        loaded_plugin_names(&manager, &config).await,
        vec!["remote-only@openai-curated-remote".to_string()]
    );

    set_test_auth_mode(&auth_manager, /*auth_mode*/ None).await;
    assert_eq!(
        loaded_plugin_names(&manager, &config).await,
        vec!["linear@openai-api-curated".to_string()]
    );

    for auth_mode in [AuthMode::ApiKey, AuthMode::BedrockApiKey] {
        set_test_auth_mode(&auth_manager, Some(auth_mode)).await;

        assert_eq!(
            loaded_plugin_names(&manager, &config).await,
            vec!["linear@openai-api-curated".to_string()]
        );
    }

    set_test_auth_mode(&auth_manager, /*auth_mode*/ None).await;
    for model_provider_id in ["openai", AMAZON_BEDROCK_PROVIDER_ID, "ollama"] {
        config.model_provider_id = model_provider_id.to_string();
        assert_eq!(
            loaded_plugin_names(&manager, &config).await,
            vec!["linear@openai-api-curated".to_string()]
        );
    }

    set_test_auth_mode(&auth_manager, Some(AuthMode::Chatgpt)).await;
    assert_eq!(
        loaded_plugin_names(&manager, &config).await,
        vec!["remote-only@openai-curated-remote".to_string()]
    );
}

#[tokio::test]
async fn build_remote_installed_plugin_marketplaces_from_cache_uses_remote_metadata() {
    let codex_home = TempDir::new().unwrap();
    let manager = test_plugins_manager(codex_home.path().to_path_buf());
    let mut plugin = remote_installed_linear_plugin();
    plugin.install_policy = codex_app_server_protocol::PluginInstallPolicy::InstalledByDefault;
    plugin.auth_policy = codex_app_server_protocol::PluginAuthPolicy::OnInstall;
    plugin.interface = Some(codex_app_server_protocol::PluginInterface {
        display_name: Some("Linear".to_string()),
        short_description: Some("Track remote work".to_string()),
        long_description: None,
        developer_name: None,
        category: None,
        capabilities: Vec::new(),
        website_url: None,
        privacy_policy_url: None,
        terms_of_service_url: None,
        default_prompt: None,
        brand_color: Some("#111111".to_string()),
        composer_icon: None,
        composer_icon_url: None,
        logo: None,
        logo_dark: None,
        logo_url: None,
        logo_url_dark: None,
        screenshots: Vec::new(),
        screenshot_urls: Vec::new(),
    });
    plugin.keywords = vec!["issues".to_string()];
    manager.write_remote_installed_plugins_cache(vec![plugin]);

    let marketplaces = manager
        .build_remote_installed_plugin_marketplaces_from_cache(&[REMOTE_GLOBAL_MARKETPLACE_NAME])
        .expect("remote installed cache should be present");
    assert_eq!(marketplaces.len(), 1);
    assert_eq!(marketplaces[0].name, "openai-curated-remote");
    assert_eq!(marketplaces[0].display_name, "OpenAI Curated Remote");
    assert_eq!(marketplaces[0].plugins.len(), 1);
    let plugin = &marketplaces[0].plugins[0];
    assert_eq!(plugin.id, "linear@openai-curated-remote");
    assert_eq!(plugin.remote_plugin_id, "plugins~Plugin_linear");
    assert_eq!(plugin.name, "linear");
    assert_eq!(plugin.installed, true);
    assert_eq!(plugin.enabled, true);
    assert_eq!(
        plugin.install_policy,
        codex_app_server_protocol::PluginInstallPolicy::InstalledByDefault
    );
    assert_eq!(
        plugin.auth_policy,
        codex_app_server_protocol::PluginAuthPolicy::OnInstall
    );
    assert_eq!(plugin.keywords, vec!["issues".to_string()]);
    assert_eq!(
        plugin
            .interface
            .as_ref()
            .and_then(|interface| interface.display_name.as_deref()),
        Some("Linear")
    );
    assert_eq!(
        plugin
            .interface
            .as_ref()
            .and_then(|interface| interface.short_description.as_deref()),
        Some("Track remote work")
    );
    assert_eq!(
        manager
            .build_remote_installed_plugin_marketplaces_from_cache(&[
                REMOTE_WORKSPACE_MARKETPLACE_NAME
            ])
            .expect("remote installed cache should be present"),
        Vec::new()
    );
}

// A reduced snapshot remains usable for execution, but display callers must fetch enrichment.
// Display-resolution changes alone must not invalidate effective runtime metadata.
#[tokio::test]
async fn unresolved_display_assets_does_not_satisfy_display_cache_reads() {
    let codex_home = TempDir::new().unwrap();
    let manager = test_plugins_manager(codex_home.path().to_path_buf());
    let auth = manager.auth_manager.auth_cached();
    let plugins = vec![remote_installed_linear_plugin()];
    let generation = manager
        .prepare_remote_installed_plugins_cache_generation(auth.as_ref())
        .unwrap();
    assert_eq!(
        manager
            .write_remote_installed_plugins_cache_snapshot(
                generation,
                plugins.clone(),
                auth.as_ref(),
                /*chatgpt_base_url*/ None,
                RemoteInstalledPluginsCachePublication::Refresh(InstalledPluginDisplayAssets::Skip),
            )
            .map(|update| update.metadata_change_id.is_some()),
        Some(true)
    );
    assert!(
        manager
            .build_remote_installed_plugin_marketplaces_from_cache(&[
                REMOTE_GLOBAL_MARKETPLACE_NAME
            ],)
            .is_none()
    );
    let runtime = manager
        .build_remote_installed_plugin_marketplaces_from_cache_with_display_assets(
            &[REMOTE_GLOBAL_MARKETPLACE_NAME],
            InstalledPluginDisplayAssets::Skip,
        )
        .expect("runtime metadata is ready");
    assert_eq!(runtime[0].plugins.len(), 1);
    assert_eq!(
        manager
            .write_remote_installed_plugins_cache_snapshot(
                generation,
                plugins.clone(),
                auth.as_ref(),
                /*chatgpt_base_url*/ None,
                RemoteInstalledPluginsCachePublication::Refresh(
                    InstalledPluginDisplayAssets::Include
                ),
            )
            .map(|update| update.metadata_change_id.is_some()),
        Some(false)
    );
    assert_eq!(
        manager.build_remote_installed_plugin_marketplaces_from_cache(&[
            REMOTE_GLOBAL_MARKETPLACE_NAME
        ],),
        Some(runtime)
    );
    assert_eq!(
        manager
            .write_remote_installed_plugins_cache_snapshot(
                generation,
                plugins,
                auth.as_ref(),
                /*chatgpt_base_url*/ None,
                RemoteInstalledPluginsCachePublication::Refresh(InstalledPluginDisplayAssets::Skip),
            )
            .map(|update| update.metadata_change_id.is_some()),
        Some(false)
    );
    assert!(
        manager
            .build_remote_installed_plugin_marketplaces_from_cache(&[])
            .is_none()
    );
}

#[tokio::test]
async fn publish_catalog_changes_without_invalidating_the_installed_runtime() {
    let codex_home = TempDir::new().unwrap();
    let manager = test_plugins_manager(codex_home.path().to_path_buf());
    let auth = manager.auth_manager.auth_cached();
    let generation = manager
        .prepare_remote_installed_plugins_cache_generation(auth.as_ref())
        .unwrap();
    let mut plugin = remote_installed_linear_plugin();
    let initial = manager
        .write_remote_installed_plugins_cache_snapshot(
            generation,
            vec![plugin.clone()],
            auth.as_ref(),
            /*chatgpt_base_url*/ None,
            RemoteInstalledPluginsCachePublication::Refresh(InstalledPluginDisplayAssets::Include),
        )
        .unwrap();
    assert!(initial.metadata_change_id.is_some());

    plugin.version = Some("2.0.0".into());
    plugin.installed_at = chrono::DateTime::from_timestamp(/*secs*/ 1, /*nsecs*/ 0);
    let update = manager
        .write_remote_installed_plugins_cache_snapshot(
            generation,
            vec![plugin.clone()],
            auth.as_ref(),
            /*chatgpt_base_url*/ None,
            RemoteInstalledPluginsCachePublication::Refresh(InstalledPluginDisplayAssets::Include),
        )
        .unwrap();
    assert!(update.metadata_change_id.is_none());
    assert_eq!(
        manager.build_remote_installed_plugin_marketplaces_from_cache(&[
            REMOTE_GLOBAL_MARKETPLACE_NAME
        ]),
        Some(
            crate::remote::group_remote_installed_plugins_by_marketplaces(
                &[plugin],
                &[REMOTE_GLOBAL_MARKETPLACE_NAME],
            )
        )
    );
}

#[test]
fn active_directory_upgrade_is_retained_until_the_host_can_be_notified() {
    let home = TempDir::new().unwrap();
    let manager = test_plugins_manager(home.path().to_path_buf());
    let base = home
        .path()
        .join("plugins/cache/openai-curated-remote/linear");
    let id = PluginId::parse("linear@openai-curated-remote").unwrap();
    write_plugin_with_version(&base, "0.6.0", "linear", Some("0.6.0"));
    manager
        .store
        .write_remote_plugin_id(&id, "plugins~Plugin_old")
        .unwrap();
    let mut plugin = remote_installed_linear_plugin();
    plugin.id = "plugins~Plugin_replacement".into();
    plugin.version = Some("0.9.0".into());
    assert!(manager.write_remote_installed_plugins_cache(vec![plugin.clone()]));
    assert!(manager.take_pending_runtime_change().is_some());
    assert!(
        manager
            .matching_remote_installation(&id.as_key(), &plugin.id)
            .is_none()
    );

    std::fs::remove_dir_all(base.join("0.6.0")).unwrap();
    write_plugin_with_version(&base, "0.7.0", "linear", Some("0.7.0"));
    assert!(manager.write_remote_installed_plugins_cache(vec![plugin.clone()]));
    assert!(!manager.write_remote_installed_plugins_cache(vec![plugin]));
    assert!(manager.take_pending_runtime_change().is_some());
    assert!(manager.take_pending_runtime_change().is_none());
}

#[tokio::test]
async fn build_remote_installed_plugin_marketplaces_from_cache_filters_by_marketplace_name() {
    let codex_home = TempDir::new().unwrap();
    let manager = test_plugins_manager(codex_home.path().to_path_buf());
    manager.write_remote_installed_plugins_cache(vec![
        remote_installed_plugin_in_marketplace(
            "workspace-linear",
            REMOTE_WORKSPACE_MARKETPLACE_NAME,
        ),
        remote_installed_plugin_in_marketplace(
            "shared-linear",
            REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME,
        ),
    ]);

    let marketplaces = manager
        .build_remote_installed_plugin_marketplaces_from_cache(&[REMOTE_WORKSPACE_MARKETPLACE_NAME])
        .expect("remote installed cache should be present");

    assert_eq!(marketplaces.len(), 1);
    assert_eq!(marketplaces[0].name, REMOTE_WORKSPACE_MARKETPLACE_NAME);
    assert_eq!(
        marketplaces[0]
            .plugins
            .iter()
            .map(|plugin| plugin.id.as_str())
            .collect::<Vec<_>>(),
        vec!["workspace-linear@workspace-directory"]
    );
}
