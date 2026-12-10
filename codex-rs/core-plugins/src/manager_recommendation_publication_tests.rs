//! Regression coverage for recommendation invalidation when installed snapshots are published.

use super::*;
use crate::remote::RecommendedPlugin;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn installed_snapshot_changes_invalidate_only_the_affected_recommendations() {
    let codex_home = TempDir::new().unwrap();
    write_cached_plugin(
        codex_home.path(),
        REMOTE_WORKSPACE_MARKETPLACE_NAME,
        "linear",
    );
    let server = MockServer::start().await;
    let mut config = load_config(codex_home.path(), codex_home.path()).await;
    config.chatgpt_base_url = server.uri();
    let auth_manager = test_auth_manager(Some(AuthMode::Chatgpt));
    let auth = auth_manager.auth_cached().expect("test ChatGPT auth");
    let other_auth = CodexAuth::from_external_chatgpt_tokens(
        "header.e30.other",
        "other-account",
        /*chatgpt_plan_type*/ None,
    )
    .expect("build second ChatGPT auth");
    let manager = test_plugins_manager_with_auth_manager(
        codex_home.path().to_path_buf(),
        Some(Product::Codex),
        auth_manager,
    );
    let installed_state = Arc::new(std::sync::Mutex::new(Some(true)));
    let response_state = Arc::clone(&installed_state);
    let started = Arc::new(tokio::sync::Notify::new());
    let installed = Arc::clone(&started);
    Mock::given(method("GET"))
        .and(path("/ps/plugins/installed"))
        .respond_with(move |_: &wiremock::Request| {
            installed.notify_one();
            let plugins = (*response_state.lock().unwrap())
                .into_iter()
                .map(|enabled| {
                    serde_json::json!({
                        "id": "plugins~Plugin_linear",
                        "name": "linear",
                        "scope": "WORKSPACE",
                        "discoverability": "LISTED",
                        "installation_policy": "AVAILABLE",
                        "authentication_policy": "ON_USE",
                        "release": {
                            "version": "local",
                            "display_name": "Linear",
                            "description": "Test plugin",
                            "interface": {},
                        },
                        "enabled": enabled,
                    })
                })
                .collect::<Vec<_>>();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "plugins": plugins,
                "pagination": {"next_page_token": null},
            }))
        })
        .expect(8)
        .mount(&server)
        .await;
    let suggested_response = ResponseTemplate::new(200)
        .set_body_json(serde_json::json!({"enabled": true, "plugins": []}));
    let conflict_started = Arc::new(tokio::sync::Notify::new());
    let requested = Arc::clone(&conflict_started);
    let reads = std::sync::atomic::AtomicUsize::new(0);
    let conflicting = Mock::given(method("GET"))
        .and(path("/ps/plugins/suggested/codex"))
        .and(header("OAI-Product-Sku", "conflict"))
        .respond_with(move |_: &wiremock::Request| {
            requested.notify_one();
            if reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 1 {
                return ResponseTemplate::new(500);
            }
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "enabled": true,
                "plugins": [{"id": "plugins~Plugin_linear", "name": "linear", "display_name": "Linear"}]
            }))
        })
        .expect(3)
        .mount_as_scoped(&server)
        .await;
    let suggested = Mock::given(method("GET"))
        .and(path("/ps/plugins/suggested/codex"))
        .and(header("chatgpt-account-id", auth.get_account_id().unwrap()))
        .respond_with(suggested_response.clone())
        .expect(7)
        .mount_as_scoped(&server)
        .await;
    let other_suggested = Mock::given(method("GET"))
        .and(path("/ps/plugins/suggested/codex"))
        .and(header(
            "chatgpt-account-id",
            other_auth.get_account_id().unwrap(),
        ))
        .respond_with(suggested_response)
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let expected = RecommendedPluginsMode::Endpoint {
        plugins: Vec::new(),
    };
    let read_recommendations = async || {
        assert_eq!(
            manager
                .recommended_plugins_mode_for_config(&config, Some(&auth))
                .await,
            expected
        );
    };
    read_recommendations().await;
    assert_eq!(
        manager
            .recommended_plugins_mode_for_config(&config, Some(&other_auth))
            .await,
        expected
    );

    // Pause the first sync while two other SKUs prewarm.
    let sync = manager.reconcile_remote_installed_plugins(&config, Some(&auth));
    tokio::pin!(sync);
    tokio::select! {
        biased;
        _ = started.notified() => {}
        result = sync.as_mut() => panic!("unexpected early reconciliation: {result:?}"),
    }
    let mut startup_config = config.clone();
    startup_config.product_sku = Some("startup".to_string());
    let startup = || manager.recommended_plugins_mode_for_config(&startup_config, Some(&auth));
    assert_eq!(startup().await, expected);
    let mut conflict_config = config.clone();
    conflict_config.product_sku = Some("conflict".to_string());
    let conflict = || manager.recommended_plugins_mode_for_config(&conflict_config, Some(&auth));
    let pending = conflict();
    tokio::pin!(pending);
    tokio::select! {
        biased;
        _ = conflict_started.notified() => {}
        result = pending.as_mut() => panic!("unexpected early recommendation: {result:?}"),
    }
    sync.await.expect("publish initial installed plugins");
    // An uninstall can make the inventory older than the suggestions. Refresh
    // the overlapping catalog and trust a successful response even if Linear remains.
    let refreshed = RecommendedPluginsMode::Endpoint {
        plugins: vec![RecommendedPlugin {
            config_id: "linear@openai-curated-remote".to_string(),
            remote_plugin_id: "plugins~Plugin_linear".to_string(),
            display_name: "Linear".to_string(),
        }],
    };
    // The failed refresh must not fall back to recommending the disputed plugin.
    assert_eq!(pending.await, expected);
    assert_eq!(conflict().await, refreshed);
    assert_eq!(conflicting.received_requests().await.len(), 3);
    // The non-overlapping startup catalog needs no second request.
    assert_eq!(startup().await, expected);
    assert_eq!(suggested.received_requests().await.len(), 2);
    read_recommendations().await;
    assert_eq!(suggested.received_requests().await.len(), 3);

    for (state, expected_reads) in [(Some(true), 4), (Some(false), 5), (Some(false), 5)] {
        *installed_state.lock().unwrap() = state;
        manager
            .reconcile_remote_installed_plugins(&config, Some(&auth))
            .await
            .expect("reconcile installed plugins");
        read_recommendations().await;
        if state == Some(true) {
            // Both initial reads can omit a concurrently uninstalled plugin.
            // The first unchanged snapshot revalidates only the retained catalog.
            assert_eq!(suggested.received_requests().await.len(), 3);
            assert_eq!(startup().await, expected);
            assert_eq!(conflict().await, refreshed);
        }
        assert_eq!(suggested.received_requests().await.len(), expected_reads);
    }

    *installed_state.lock().unwrap() = Some(true);
    manager
        .build_and_cache_remote_installed_plugin_marketplaces_with_display_assets(
            &config,
            Some(&auth),
            &[],
            /*on_effective_plugins_changed*/ None,
            InstalledPluginDisplayAssets::Skip,
        )
        .await
        .expect("refresh installed metadata before reconciliation");
    read_recommendations().await;
    assert_eq!(suggested.received_requests().await.len(), 6);
    manager
        .reconcile_remote_installed_plugins(&config, Some(&auth))
        .await
        .expect("reconcile the already published state");
    read_recommendations().await;
    assert_eq!(suggested.received_requests().await.len(), 6);

    for expected_reads in [7, 7] {
        *installed_state.lock().unwrap() = None;
        manager
            .reconcile_remote_installed_plugins(&config, Some(&auth))
            .await
            .expect("reconcile removed plugin");
        read_recommendations().await;
        assert_eq!(suggested.received_requests().await.len(), expected_reads);
    }
    assert_eq!(
        manager
            .recommended_plugins_mode_for_config(&config, Some(&other_auth))
            .await,
        expected
    );
    assert_eq!(other_suggested.received_requests().await.len(), 1);
    server.verify().await;
}

#[tokio::test]
async fn installed_snapshot_backend_switch_invalidates_only_the_new_backend() {
    let codex_home = TempDir::new().unwrap();
    let first_server = MockServer::start().await;
    let second_server = MockServer::start().await;
    let mut first_config = load_config(codex_home.path(), codex_home.path()).await;
    first_config.chatgpt_base_url = first_server.uri();
    let mut second_config = first_config.clone();
    second_config.chatgpt_base_url = second_server.uri();
    let auth_manager = test_auth_manager(Some(AuthMode::Chatgpt));
    let auth = auth_manager.auth_cached().expect("test ChatGPT auth");
    let manager = test_plugins_manager_with_auth_manager(
        codex_home.path().to_path_buf(),
        Some(Product::Codex),
        auth_manager,
    );
    let installed_response = ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "plugins": [],
        "pagination": {"next_page_token": null},
    }));
    for (server, calls) in [(&first_server, 1), (&second_server, 2)] {
        Mock::given(method("GET"))
            .and(path("/ps/plugins/installed"))
            .respond_with(installed_response.clone())
            .expect(calls)
            .mount(server)
            .await;
    }
    let suggested_response = ResponseTemplate::new(200)
        .set_body_json(serde_json::json!({"enabled": true, "plugins": []}));
    let mut suggested = Vec::new();
    for (server, calls) in [(&first_server, 1), (&second_server, 2)] {
        suggested.push(
            Mock::given(method("GET"))
                .and(path("/ps/plugins/suggested/codex"))
                .respond_with(suggested_response.clone())
                .expect(calls)
                .mount_as_scoped(server)
                .await,
        );
    }
    let expected = RecommendedPluginsMode::Endpoint {
        plugins: Vec::new(),
    };
    assert_eq!(
        manager
            .recommended_plugins_mode_for_config(&second_config, Some(&auth))
            .await,
        expected
    );
    let publish = async |config: &PluginsConfigInput| {
        manager
            .build_and_cache_remote_installed_plugin_marketplaces_with_display_assets(
                config,
                Some(&auth),
                &[],
                /*on_effective_plugins_changed*/ None,
                InstalledPluginDisplayAssets::Skip,
            )
            .await
            .expect("publish installed snapshot");
    };
    publish(&first_config).await;
    assert_eq!(
        manager
            .recommended_plugins_mode_for_config(&first_config, Some(&auth))
            .await,
        expected
    );
    publish(&second_config).await;
    for unchanged in [false, true] {
        if unchanged {
            publish(&second_config).await;
        }
        assert_eq!(
            manager
                .recommended_plugins_mode_for_config(&second_config, Some(&auth))
                .await,
            expected
        );
        assert_eq!(
            manager
                .recommended_plugins_mode_for_config(&first_config, Some(&auth))
                .await,
            expected
        );
        assert_eq!(suggested[0].received_requests().await.len(), 1);
        assert_eq!(suggested[1].received_requests().await.len(), 2);
    }
    first_server.verify().await;
    second_server.verify().await;
}

#[tokio::test]
async fn startup_conflict_cannot_initialize_a_recreated_catalog() {
    let home = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let mut config = load_config(home.path(), home.path()).await;
    config.chatgpt_base_url = server.uri();
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let manager = crate::test_support::test_plugins_manager(home.path().to_path_buf());
    let started = Arc::new(tokio::sync::Notify::new());
    let requested = Arc::clone(&started);
    Mock::given(method("GET"))
        .and(path("/ps/plugins/suggested/codex"))
        .respond_with(move |_: &wiremock::Request| {
            requested.notify_one();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "enabled": true,
                "plugins": [{"id": "plugin_linear", "name": "linear", "display_name": "Linear"}]
            }))
        })
        .expect(1)
        .mount(&server)
        .await;

    let lookup = manager.recommended_plugins_mode_for_config(&config, Some(&auth));
    tokio::pin!(lookup);
    tokio::select! {
        biased;
        _ = started.notified() => {}
        result = lookup.as_mut() => panic!("unexpected early recommendation: {result:?}"),
    }
    let key = plugin_service_cache_key(&config, Some(&auth));
    let old = Arc::clone(&manager.recommended_plugins_cache.lock().unwrap()[&key]);
    old.initial_installed_ids
        .set(Arc::new(["plugin_linear".to_string()].into()))
        .unwrap();
    manager.clear_recommended_plugins_cache();
    // A new sign-in has allocated the same key but has not sent its request yet.
    let new = Arc::clone(
        manager
            .recommended_plugins_cache
            .lock()
            .unwrap()
            .entry(key)
            .or_default(),
    );
    assert_eq!(
        lookup.await,
        RecommendedPluginsMode::Endpoint { plugins: vec![] }
    );
    assert!(new.fetch_result.get().is_none());
}

#[tokio::test]
async fn canceled_startup_fetch_revalidates_with_current_inventory() {
    let home = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let mut config = load_config(home.path(), home.path()).await;
    config.chatgpt_base_url = server.uri();
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let manager = crate::test_support::test_plugins_manager(home.path().to_path_buf());
    Mock::given(method("GET"))
        .and(path("/ps/plugins/suggested/codex"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "enabled": true,
            "plugins": [{"id": "plugin_linear", "name": "linear", "display_name": "Linear"}]
        })))
        .expect(2)
        .mount(&server)
        .await;

    for invalidate in [false, true] {
        manager.clear_recommended_plugins_cache();
        let key = plugin_service_cache_key(&config, Some(&auth));
        let entry = Arc::clone(
            manager
                .recommended_plugins_cache
                .lock()
                .unwrap()
                .entry(key)
                .or_default(),
        );
        let mut initializer = Box::pin(entry.fetch_result.get_or_init(std::future::pending));
        assert!(futures::poll!(initializer.as_mut()).is_pending());
        entry.initial_reconciliation.set(1).unwrap();
        let lookup = manager.recommended_plugins_mode_for_config(&config, Some(&auth));
        tokio::pin!(lookup);
        assert!(futures::poll!(lookup.as_mut()).is_pending());
        entry
            .initial_installed_ids
            .set(Arc::new(["plugin_linear".to_string()].into()))
            .unwrap();
        if invalidate {
            manager.invalidate_recommendations_for_actors(&config.chatgpt_base_url, [&auth]);
        }
        drop(initializer);
        // The surviving waiter reads after publication, so the service is authoritative.
        assert_eq!(
            lookup.await,
            RecommendedPluginsMode::Endpoint {
                plugins: vec![RecommendedPlugin {
                    config_id: "linear@openai-curated-remote".to_string(),
                    remote_plugin_id: "plugin_linear".to_string(),
                    display_name: "Linear".to_string(),
                }],
            }
        );
    }
}
