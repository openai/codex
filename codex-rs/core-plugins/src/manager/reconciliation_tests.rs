#![cfg(test)]

//! Reconciling installed remote plugins with local state across refreshes and failures.

use super::*;
use crate::remote::REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME;
use crate::remote::RemotePluginCapabilities;
use crate::remote::RemotePluginChange;
use crate::test_support::test_plugins_manager;
use codex_plugin::PluginId;
use pretty_assertions::assert_eq;
use std::time::Duration;
use wiremock::matchers::query_param;

#[test]
fn remote_installed_plugins_cache_refresh_coalesces_materializations() {
    let tmp = TempDir::new().unwrap();
    let manager = std::sync::Arc::new(test_plugins_manager(tmp.path().to_path_buf()));
    let materialization_callback_count =
        std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let unrelated_callback_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    manager
        .remote_installed_plugins_cache_refresh_state
        .write()
        .expect("refresh state lock")
        .in_flight = true;
    let materialization = |name: &str| RemotePluginMaterialization {
        plugin_id: PluginId::new(
            name.to_string(),
            REMOTE_WORKSPACE_MARKETPLACE_NAME.to_string(),
        )
        .expect("valid plugin id"),
        scope: crate::remote::RemotePluginScope::Workspace,
        discoverability: Some(crate::remote::RemotePluginShareDiscoverability::Listed),
        authenticated_account_id: Some("account-123".to_string()),
        staged_hook_hashes: Default::default(),
    };
    let change = |name: &str| EffectivePluginsChange {
        materialized_remote_plugins: vec![materialization(name)],
        ..Default::default()
    };
    let callback = |count: std::sync::Arc<std::sync::atomic::AtomicUsize>| {
        let callback: EffectivePluginsChangedCallback = std::sync::Arc::new(move |_change| {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        callback
    };
    let generation = manager
        .prepare_remote_installed_plugins_cache_generation(/*auth*/ None)
        .expect("prepare remote installed cache generation");
    let request =
        |change, on_effective_plugins_changed| RemoteInstalledPluginsCacheRefreshRequest {
            generation,
            service_config: RemotePluginServiceConfig::new(
                "https://example.com".to_string(),
                test_http_client_factory(),
                /*product_sku*/ None,
            ),
            auth: None,
            notify: RemoteInstalledPluginsCacheRefreshNotify::IfCacheChanged,
            on_effective_plugins_changed: Some(on_effective_plugins_changed),
            change,
        };

    manager.schedule_remote_installed_plugins_cache_refresh(request(
        change("beta"),
        callback(std::sync::Arc::clone(&materialization_callback_count)),
    ));
    manager.schedule_remote_installed_plugins_cache_refresh(request(
        change("alpha"),
        callback(std::sync::Arc::clone(&unrelated_callback_count)),
    ));

    let state = manager
        .remote_installed_plugins_cache_refresh_state
        .read()
        .expect("refresh state lock");
    let request = state.requested.as_ref().expect("pending refresh");
    assert_eq!(
        request.change,
        EffectivePluginsChange {
            materialized_remote_plugins: vec![materialization("alpha"), materialization("beta"),],
            ..Default::default()
        }
    );
    request
        .on_effective_plugins_changed
        .as_ref()
        .expect("pending callback")(request.change.clone());
    assert_eq!(
        materialization_callback_count.load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    assert_eq!(
        unrelated_callback_count.load(std::sync::atomic::Ordering::Relaxed),
        0
    );
}

#[tokio::test]
async fn background_remote_installed_bundle_sync_stays_deduped() {
    let codex_home = TempDir::new().unwrap();
    write_file(
        &codex_home.path().join(CONFIG_TOML_FILE),
        r#"[features]
plugins = true
remote_plugin = true
"#,
    );
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/backend-api/ps/plugins/installed"))
        .and(query_param("includeDownloadUrls", "true"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(200))
                .set_body_json(serde_json::json!({
                    "plugins": [],
                    "pagination": {"next_page_token": null},
                })),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut config = load_config(codex_home.path(), codex_home.path()).await;
    config.chatgpt_base_url = format!("{}/backend-api", server.uri());
    let first_manager = std::sync::Arc::new(test_plugins_manager_with_options(
        codex_home.path().to_path_buf(),
        Some(Product::Codex),
        Some(AuthMode::Chatgpt),
    ));
    let second_manager = std::sync::Arc::new(test_plugins_manager_with_options(
        codex_home.path().to_path_buf(),
        Some(Product::Codex),
        Some(AuthMode::Chatgpt),
    ));
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();

    first_manager.maybe_start_remote_installed_plugin_bundle_sync(
        &config,
        Some(auth.clone()),
        /*on_effective_plugins_changed*/ None,
        InstalledPluginSyncSource::PluginInstalled,
    );
    second_manager.maybe_start_remote_installed_plugin_bundle_sync(
        &config,
        Some(auth),
        /*on_effective_plugins_changed*/ None,
        InstalledPluginSyncSource::PluginInstalled,
    );

    let _guard = first_manager
        .acquire_remote_installed_plugin_sync_guard()
        .await
        .expect("background bundle sync should finish");
    server.verify().await;
}

fn cached_workspace_plugin(name: &str, enabled: bool) -> serde_json::Value {
    serde_json::json!({
        "id": format!("plugins~Plugin_{name}"), "name": name,
        "scope": "WORKSPACE", "discoverability": "LISTED", "enabled": enabled,
        "installation_policy": "AVAILABLE", "authentication_policy": "ON_USE",
        "release": {
            "version": "local", "display_name": name, "description": "Test plugin",
            "interface": {},
        },
    })
}

#[tokio::test]
async fn reconcile_remote_installed_plugins_reports_cached_state_changes() {
    let codex_home = TempDir::new().unwrap();
    write_file(
        &codex_home.path().join(CONFIG_TOML_FILE),
        "[features]\nplugins = true\n",
    );
    write_cached_plugin(
        codex_home.path(),
        REMOTE_WORKSPACE_MARKETPLACE_NAME,
        "linear",
    );
    let plugin_root = codex_home
        .path()
        .join("plugins/cache/workspace-directory/linear/local");
    write_file(
        &plugin_root.join(".mcp.json"),
        r#"{"mcpServers":{"example":{"command":"unused"}}}"#,
    );
    write_file(
        &plugin_root.join("hooks/hooks.json"),
        r#"{"hooks":{"UserPromptSubmit":[{"hooks":[{"type":"command","command":"echo hook"}]}]}}"#,
    );
    let server = MockServer::start().await;
    let mut config = load_config(codex_home.path(), codex_home.path()).await;
    config.chatgpt_base_url = format!("{}/backend-api", server.uri());
    let auth_manager = test_auth_manager(Some(AuthMode::Chatgpt));
    let auth = auth_manager.auth_cached().expect("test ChatGPT auth");
    let manager = test_plugins_manager_with_auth_manager(
        codex_home.path().to_path_buf(),
        Some(Product::Codex),
        auth_manager,
    );
    manager
        .store
        .write_remote_plugin_id(
            &PluginId::parse("linear@workspace-directory").unwrap(),
            "plugins~Plugin_linear",
        )
        .unwrap();
    let change = RemotePluginChange {
        plugin_id: "linear@workspace-directory".to_string(),
        capabilities: RemotePluginCapabilities {
            has_mcps: true,
            has_hooks: true,
            has_skills: true,
            ..Default::default()
        },
    };
    // None represents an uninstall. Reinstalling its retained bundle must report an
    // activation even though the known previous snapshot has no entry for the plugin.
    for (enabled, changes) in [
        (Some(true), Vec::new()),
        (Some(false), vec![change.clone()]),
        (Some(false), Vec::new()),
        (Some(true), vec![change.clone()]),
        (None, vec![change.clone()]),
        (Some(true), vec![change.clone()]),
        (Some(true), Vec::new()),
    ] {
        if enabled.is_none() {
            // Fail cleanup before it reaches the bundle; removal hints must survive.
            write_file(
                &codex_home
                    .path()
                    .join("plugins/cache/openai-curated-remote"),
                "not a directory",
            );
        }
        let plugins = enabled
            .into_iter()
            .map(|enabled| cached_workspace_plugin("linear", enabled))
            .collect::<Vec<_>>();
        // No download URL: every installed pass must reuse the cached version.
        Mock::given(method("GET"))
            .and(path("/backend-api/ps/plugins/installed"))
            .and(query_param("includeDownloadUrls", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "plugins": plugins,
                "pagination": { "next_page_token": null },
            })))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            manager
                .reconcile_remote_installed_plugins(&config, Some(&auth))
                .await
                .expect("reconcile cached plugin state"),
            RemoteInstalledPluginBundleSyncOutcome {
                changed_plugins: changes,
                ..Default::default()
            }
        );
        assert!(plugin_root.exists());
        if enabled.is_none() {
            assert_eq!(
                manager.plugins_for_config(&config).await,
                PluginLoadOutcome::default()
            );
        }
        server.verify().await;
        server.reset().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn reconcile_applies_remote_disablement_through_symlinked_roots() {
    for path_to_link in ["plugins", "plugins/cache"] {
        let home = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        write_file(
            &home.path().join(CONFIG_TOML_FILE),
            "[features]\nplugins = true\n",
        );
        let market = REMOTE_WORKSPACE_MARKETPLACE_NAME;
        write_cached_plugin(target.path(), market, "linear");
        write_cached_plugin(target.path(), market, "slack");
        let store = PluginStore::new(target.path().to_owned());
        let linear = PluginId::parse("linear@workspace-directory").unwrap();
        store
            .write_remote_plugin_id(&linear, "plugins~Plugin_linear")
            .unwrap();
        let link = home.path().join(path_to_link);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target.path().join(path_to_link), &link).unwrap();

        let server = MockServer::start().await;
        let mut config = load_config(home.path(), home.path()).await;
        config.chatgpt_base_url = format!("{}/backend-api", server.uri());
        let auth_manager = test_auth_manager(Some(AuthMode::Chatgpt));
        let auth = auth_manager.auth_cached().unwrap();
        let manager = test_plugins_manager_with_auth_manager(
            home.path().to_owned(),
            Some(Product::Codex),
            auth_manager,
        );
        manager.write_remote_installed_plugins_cache(vec![remote_installed_plugin_in_marketplace(
            "linear", market,
        )]);
        assert_eq!(
            manager
                .plugins_for_config(&config)
                .await
                .capability_summaries()
                .len(),
            1
        );

        let rows =
            ["linear", "slack"].map(|name| cached_workspace_plugin(name, /*enabled*/ false));
        Mock::given(method("GET"))
            .and(path("/backend-api/ps/plugins/installed"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "plugins": rows, "pagination": {"next_page_token": null},
            })))
            .expect(1)
            .mount(&server)
            .await;
        let outcome = manager
            .reconcile_remote_installed_plugins(&config, Some(&auth))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            RemoteInstalledPluginBundleSyncOutcome {
                changed_plugins: vec![RemotePluginChange {
                    plugin_id: "linear@workspace-directory".into(),
                    capabilities: RemotePluginCapabilities {
                        has_skills: true,
                        ..Default::default()
                    },
                }],
                ..Default::default()
            }
        );
        assert!(
            manager
                .plugins_for_config(&config)
                .await
                .capability_summaries()
                .is_empty()
        );
        assert_eq!(
            fs::read_link(link).unwrap(),
            target.path().join(path_to_link)
        );
        assert_eq!(
            store.active_plugin_version(&linear).as_deref(),
            Some("local")
        );
        let slack = PluginId::parse("slack@workspace-directory").unwrap();
        assert_eq!(
            store.remote_plugin_id(&slack).unwrap().as_deref(),
            Some("plugins~Plugin_slack")
        );
    }
}

#[tokio::test]
async fn uninstall_does_not_reactivate_a_disabled_plugin_with_a_corrupt_receipt() {
    assert_uninstall_keeps_plugin_disabled(|receipt| write_file(receipt, "{")).await;
}

#[cfg(unix)]
#[tokio::test]
async fn uninstall_removes_a_symlinked_receipt_without_touching_its_target() {
    let target = TempDir::new().unwrap();
    let file = target.path().join("receipt");
    write_file(&file, "untouched");
    assert_uninstall_keeps_plugin_disabled(|receipt| {
        std::os::unix::fs::symlink(&file, receipt).unwrap();
    })
    .await;
    assert_eq!(fs::read_to_string(file).unwrap(), "untouched");
}

async fn assert_uninstall_keeps_plugin_disabled(write_receipt: impl FnOnce(&Path)) {
    let home = TempDir::new().unwrap();
    write_file(
        &home.path().join(CONFIG_TOML_FILE),
        r#"[features]
plugins = true

[plugins."linear@workspace-directory"]
enabled = true
"#,
    );
    write_cached_plugin(home.path(), REMOTE_WORKSPACE_MARKETPLACE_NAME, "linear");
    let root = home.path().join("plugins/cache/workspace-directory/linear");
    write_receipt(
        &root.join(codex_core_plugin_common::installed::REMOTE_PLUGIN_INSTALL_METADATA_FILE),
    );
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/backend-api/ps/plugins/installed"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "plugins": [], "pagination": {"next_page_token": null},
        })))
        .mount(&server)
        .await;
    let mut config = load_config(home.path(), home.path()).await;
    config.chatgpt_base_url = format!("{}/backend-api", server.uri());
    let auth_manager = test_auth_manager(Some(AuthMode::Chatgpt));
    let auth = auth_manager.auth_cached().unwrap();
    let manager = test_plugins_manager_with_auth_manager(
        home.path().to_owned(),
        Some(Product::Codex),
        auth_manager,
    );
    let mut plugin =
        remote_installed_plugin_in_marketplace("linear", REMOTE_WORKSPACE_MARKETPLACE_NAME);
    plugin.enabled = false;
    manager.write_remote_installed_plugins_cache(vec![plugin]);
    assert!(
        manager
            .plugins_for_config(&config)
            .await
            .capability_summaries()
            .is_empty()
    );

    manager
        .reconcile_remote_installed_plugins(&config, Some(&auth))
        .await
        .unwrap();
    assert!(
        manager
            .plugins_for_config(&config)
            .await
            .capability_summaries()
            .is_empty()
    );
    assert!(!root.exists());
}

#[tokio::test]
async fn reconcile_remote_installed_plugins_rejects_incomplete_snapshot_without_cleanup() {
    let codex_home = TempDir::new().unwrap();
    write_file(
        &codex_home.path().join(CONFIG_TOML_FILE),
        r#"[features]
plugins = true
remote_plugin = true
"#,
    );
    write_cached_plugin(codex_home.path(), REMOTE_GLOBAL_MARKETPLACE_NAME, "linear");
    write_cached_plugin(
        codex_home.path(),
        REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME,
        "malformed",
    );
    write_cached_plugin(
        codex_home.path(),
        REMOTE_WORKSPACE_MARKETPLACE_NAME,
        "renamed-malformed",
    );
    let malformed_remote_plugin_id = "plugins~Plugin_malformed";
    let malformed_plugin_id = PluginId::new(
        "malformed".to_string(),
        REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME.to_string(),
    )
    .expect("valid malformed plugin id");
    PluginStore::new(codex_home.path().to_path_buf())
        .write_remote_plugin_id(&malformed_plugin_id, malformed_remote_plugin_id)
        .expect("persist malformed plugin identity");

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/backend-api/ps/plugins/installed"))
        .and(query_param("includeDownloadUrls", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "plugins": [
                {
                    "id": "plugins~Plugin_linear",
                    "name": "linear",
                    "scope": "GLOBAL",
                    "installation_policy": "AVAILABLE",
                    "authentication_policy": "ON_USE",
                    "status": "ENABLED",
                    "release": {
                        "version": "local",
                        "display_name": "",
                        "description": "Track work",
                        "interface": {},
                    },
                    "enabled": true,
                },
                {
                    "id": malformed_remote_plugin_id,
                    "name": "renamed-malformed",
                    "scope": "WORKSPACE",
                    "installation_policy": "AVAILABLE",
                    "authentication_policy": "ON_USE",
                    "status": "ENABLED",
                    "release": {
                        "version": "local",
                        "display_name": "Malformed",
                        "description": "Missing discoverability",
                        "interface": {},
                    },
                    "enabled": true,
                },
            ],
            "pagination": {"next_page_token": null},
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut config = load_config(codex_home.path(), codex_home.path()).await;
    config.chatgpt_base_url = format!("{}/backend-api", server.uri());
    let auth_manager = test_auth_manager(Some(AuthMode::Chatgpt));
    let auth = auth_manager.auth_cached().expect("test ChatGPT auth");
    let manager = std::sync::Arc::new(test_plugins_manager_with_auth_manager(
        codex_home.path().to_path_buf(),
        Some(Product::Codex),
        auth_manager,
    ));
    let mut previous_malformed = remote_installed_plugin_in_marketplace(
        "malformed",
        REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME,
    );
    previous_malformed.id = malformed_remote_plugin_id.to_string();
    previous_malformed.version = Some("local".to_string());
    previous_malformed.active_bundle = Some(crate::remote::ActiveRemotePluginBundle {
        directory_version: "local".into(),
        remote_plugin_id: Some(malformed_remote_plugin_id.to_string()),
    });
    previous_malformed.enabled = false;
    manager.write_remote_installed_plugins_cache(vec![previous_malformed.clone()]);

    let result = manager
        .reconcile_remote_installed_plugins(&config, Some(&auth))
        .await;

    assert!(matches!(
        result,
        Err(RemoteInstalledPluginBundleSyncError::Catalog(
            RemotePluginCatalogError::UnexpectedResponse(_)
        ))
    ));
    server.verify().await;
    assert_eq!(
        manager
            .remote_installed_plugins_cache
            .read()
            .expect("installed plugin cache lock")
            .plugins
            .clone(),
        Some(vec![previous_malformed])
    );
    let plugin_cache_root = codex_home.path().join("plugins/cache");
    let renamed_malformed_cache = plugin_cache_root
        .join(REMOTE_WORKSPACE_MARKETPLACE_NAME)
        .join("renamed-malformed");
    let previous_malformed_cache = plugin_cache_root
        .join(REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME)
        .join("malformed");
    let linear_metadata = plugin_cache_root
        .join(REMOTE_GLOBAL_MARKETPLACE_NAME)
        .join("linear")
        .join(".codex-remote-plugin-install.json");
    assert!(renamed_malformed_cache.exists());
    assert!(previous_malformed_cache.exists());
    assert!(!linear_metadata.exists());
}

#[tokio::test]
async fn failed_installed_plugin_pagination_preserves_inventory_and_releases_mutation_gate() {
    let codex_home = TempDir::new().unwrap();
    write_file(
        &codex_home.path().join(CONFIG_TOML_FILE),
        "[features]\nplugins = true\nremote_plugin = true\n",
    );
    write_cached_plugin(
        codex_home.path(),
        REMOTE_GLOBAL_MARKETPLACE_NAME,
        "retained",
    );
    let server = MockServer::start().await;
    // Both bundle sync and its metadata fallback must reject the incomplete inventory.
    Mock::given(method("GET"))
        .and(path("/backend-api/ps/plugins/installed"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "plugins": [],
            "pagination": {"next_page_token": "next"},
        })))
        .expect(4)
        .mount(&server)
        .await;
    let mut config = load_config(codex_home.path(), codex_home.path()).await;
    config.chatgpt_base_url = format!("{}/backend-api", server.uri());
    let auth_manager = test_auth_manager(Some(AuthMode::Chatgpt));
    let auth = auth_manager.auth_cached().expect("test ChatGPT auth");
    let manager = Arc::new(test_plugins_manager_with_auth_manager(
        codex_home.path().to_path_buf(),
        Some(Product::Codex),
        auth_manager,
    ));
    let mut retained = remote_installed_plugin("retained");
    retained.active_bundle = Some(crate::remote::ActiveRemotePluginBundle {
        directory_version: "local".into(),
        remote_plugin_id: None,
    });
    let previous_inventory = vec![retained];
    manager.write_remote_installed_plugins_cache(previous_inventory.clone());

    manager.maybe_start_remote_installed_plugin_bundle_sync(
        &config,
        Some(auth),
        /*on_effective_plugins_changed*/ None,
        InstalledPluginSyncSource::PluginInstalled,
    );
    // Starting the sync acquires the gate synchronously, so this waits for its release.
    let _guard = tokio::time::timeout(
        Duration::from_secs(5),
        manager.acquire_remote_installed_plugin_sync_guard(),
    )
    .await
    .expect("failed pagination should promptly release the mutation gate")
    .expect("mutation gate should remain available");
    tokio::time::timeout(Duration::from_secs(5), async {
        while manager
            .remote_installed_plugins_cache_refresh_state
            .read()
            .expect("refresh state lock")
            .in_flight
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fallback metadata refresh should finish");

    assert_eq!(
        manager
            .remote_installed_plugins_cache
            .read()
            .expect("installed cache lock")
            .plugins
            .clone(),
        Some(previous_inventory),
    );
    assert!(
        codex_home
            .path()
            .join("plugins/cache/openai-curated-remote/retained")
            .exists()
    );
    server.verify().await;
}

#[test]
fn reconciliation_fences_refresh_publication_and_recovers_after_cancellation() {
    let codex_home = TempDir::new().unwrap();
    let manager = test_plugins_manager(codex_home.path().to_path_buf());
    let reconcile_generation = manager
        .begin_remote_installed_plugins_reconcile(/*auth*/ None)
        .expect("begin reconciliation");
    let stale_refresh_generation = manager
        .remote_installed_plugins_cache_generation_if_current(/*auth*/ None)
        .expect("capture concurrent refresh generation");

    assert_eq!(
        manager
            .write_remote_installed_plugins_cache_snapshot(
                stale_refresh_generation,
                Vec::new(),
                /*auth*/ None,
                /*chatgpt_base_url*/ None,
                RemoteInstalledPluginsCachePublication::Refresh(
                    InstalledPluginDisplayAssets::Include
                ),
            )
            .map(|update| update.metadata_change_id.is_some()),
        None
    );
    assert_eq!(
        manager
            .write_remote_installed_plugins_cache_snapshot(
                reconcile_generation,
                vec![remote_installed_linear_plugin()],
                /*auth*/ None,
                /*chatgpt_base_url*/ None,
                RemoteInstalledPluginsCachePublication::Reconcile,
            )
            .map(|update| update.metadata_change_id.is_some()),
        Some(true)
    );
    let cancelled_generation = manager
        .begin_remote_installed_plugins_reconcile(/*auth*/ None)
        .expect("begin cancelled reconciliation");
    let reconciliation = RemoteInstalledPluginsReconciliationGuard {
        manager: &manager,
        generation: cancelled_generation,
        committed: false,
    };

    drop(reconciliation);

    let refresh_generation = manager
        .remote_installed_plugins_cache_generation_if_current(/*auth*/ None)
        .expect("capture refresh generation after cancellation");
    assert_eq!(
        manager
            .write_remote_installed_plugins_cache_snapshot(
                refresh_generation,
                vec![remote_installed_plugin("beta")],
                /*auth*/ None,
                /*chatgpt_base_url*/ None,
                RemoteInstalledPluginsCachePublication::Refresh(
                    InstalledPluginDisplayAssets::Include
                ),
            )
            .map(|update| update.metadata_change_id.is_some()),
        Some(true)
    );
    // Delivering an observed change must not consume the separate recovery obligation.
    assert!(manager.take_pending_runtime_change().is_some());
    let failed_retry_generation = manager
        .begin_remote_installed_plugins_reconcile(/*auth*/ None)
        .expect("begin retry before catalog failure");
    manager.abandon_remote_installed_plugins_reconcile(
        failed_retry_generation,
        /*require_refresh*/ false,
    );
    assert_eq!(
        manager
            .remote_installed_plugins_cache
            .read()
            .unwrap()
            .reconciliation,
        ReconciliationState::RetryRequired
    );
    let retry_generation = manager
        .begin_remote_installed_plugins_reconcile(/*auth*/ None)
        .expect("begin retry after cancellation");
    manager.abandon_remote_installed_plugins_reconcile(
        failed_retry_generation,
        /*require_refresh*/ true,
    );
    assert_eq!(
        manager
            .write_remote_installed_plugins_cache_snapshot(
                retry_generation,
                vec![remote_installed_plugin("beta")],
                /*auth*/ None,
                /*chatgpt_base_url*/ None,
                RemoteInstalledPluginsCachePublication::Reconcile,
            )
            .map(|update| update.metadata_change_id.is_some()),
        Some(true)
    );
}
