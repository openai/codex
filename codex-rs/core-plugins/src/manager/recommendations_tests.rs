#![cfg(test)]

//! Featured and recommended plugins, including refresh and account invalidation.

use super::*;
use crate::remote::RecommendedPlugin;
use crate::test_support::test_plugins_manager;
use pretty_assertions::assert_eq;
use std::time::Duration;
use wiremock::matchers::query_param;

#[tokio::test]
async fn featured_plugin_ids_for_config_uses_restriction_product_query_param() {
    let tmp = tempfile::tempdir().unwrap();
    write_file(
        &tmp.path().join(CONFIG_TOML_FILE),
        r#"[features]
plugins = true
"#,
    );

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/backend-api/plugins/featured"))
        .and(query_param("platform", "chat"))
        .and(header("authorization", "Bearer Access Token"))
        .and(header("chatgpt-account-id", "account_id"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"["chat-plugin"]"#))
        .mount(&server)
        .await;

    let mut config = load_config(tmp.path(), tmp.path()).await;
    config.chatgpt_base_url = format!("{}/backend-api/", server.uri());
    let manager = test_plugins_manager_with_options(
        tmp.path().to_path_buf(),
        Some(Product::Chatgpt),
        /*auth_mode*/ None,
    );

    let featured_plugin_ids = manager
        .featured_plugin_ids_for_config(
            &config,
            Some(&CodexAuth::create_dummy_chatgpt_auth_for_testing()),
        )
        .await
        .unwrap();

    assert_eq!(featured_plugin_ids, vec!["chat-plugin".to_string()]);
}

#[tokio::test]
async fn featured_plugin_ids_for_config_defaults_query_param_to_codex() {
    let tmp = tempfile::tempdir().unwrap();
    write_file(
        &tmp.path().join(CONFIG_TOML_FILE),
        r#"[features]
plugins = true
"#,
    );

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/backend-api/plugins/featured"))
        .and(query_param("platform", "codex"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"["codex-plugin"]"#))
        .mount(&server)
        .await;

    let mut config = load_config(tmp.path(), tmp.path()).await;
    config.chatgpt_base_url = format!("{}/backend-api/", server.uri());
    let manager = test_plugins_manager_with_options(
        tmp.path().to_path_buf(),
        /*restriction_product*/ None,
        /*auth_mode*/ None,
    );

    let featured_plugin_ids = manager
        .featured_plugin_ids_for_config(&config, /*auth*/ None)
        .await
        .unwrap();

    assert_eq!(featured_plugin_ids, vec!["codex-plugin".to_string()]);
}

#[tokio::test]
async fn remote_plugin_caches_refresh_warms_recommended_plugins_cache() {
    let tmp = tempfile::tempdir().unwrap();
    write_file(
        &tmp.path().join(CONFIG_TOML_FILE),
        r#"[features]
plugins = true
"#,
    );

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ps/plugins/suggested/codex"))
        .and(query_param("scope", "GLOBAL"))
        .and(header("authorization", "Bearer Access Token"))
        .and(header("chatgpt-account-id", "account_id"))
        .and(header("OAI-Product-Sku", "codex"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "enabled": true,
            "plugins": []
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut config = load_config(tmp.path(), tmp.path())
        .await
        .with_plugin_recommendations_enabled(/*enabled*/ true);
    config.chatgpt_base_url = server.uri();
    let manager = std::sync::Arc::new(test_plugins_manager(tmp.path().to_path_buf()));
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let cache_key = plugin_service_cache_key(&config, Some(&auth));
    let cached_mode = || {
        let cache = manager.recommended_plugins_cache.lock().unwrap();
        let result = cache.get(&cache_key)?.fetch_result.get()?;
        result.as_ref().ok().cloned()
    };

    manager.maybe_start_remote_plugin_caches_refresh(
        &config,
        Some(auth.clone()),
        /*on_effective_plugins_changed*/ None,
    );

    let mode = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(mode) = cached_mode() {
                break mode;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("recommended plugins cache should be warmed");
    assert_eq!(
        mode,
        RecommendedPluginsMode::Endpoint {
            plugins: Vec::new()
        }
    );
    assert_eq!(
        manager
            .recommended_plugins_mode_for_config(&config, Some(&auth))
            .await,
        mode
    );
    manager.clear_recommended_plugins_cache();
    assert!(cached_mode().is_none());
}

#[tokio::test]
async fn invalidated_recommendations_keep_the_last_catalog_until_refresh_succeeds() {
    let tmp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let mut config = load_config(tmp.path(), tmp.path()).await;
    config.chatgpt_base_url = server.uri();
    let manager = test_plugins_manager(tmp.path().to_path_buf());
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let recommendations = || manager.recommended_plugins_mode_for_config(&config, Some(&auth));
    let catalog = |enabled: bool| {
        ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"enabled": enabled, "plugins": []}))
    };
    for response in [
        catalog(true),
        ResponseTemplate::new(503),
        ResponseTemplate::new(503),
        catalog(false),
    ] {
        Mock::given(method("GET"))
            .and(path("/ps/plugins/suggested/codex"))
            .respond_with(response)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }

    let enabled = RecommendedPluginsMode::Endpoint {
        plugins: Vec::new(),
    };
    assert_eq!(recommendations().await, enabled);

    manager.invalidate_recommendations_for_actors(&config.chatgpt_base_url, [&auth]);
    let (left, right) = tokio::join!(recommendations(), recommendations());
    assert_eq!(left, enabled);
    assert_eq!(right, enabled);
    assert_eq!(
        recommendations().await,
        enabled,
        "a failed retry retains the catalog"
    );
    assert_eq!(recommendations().await, RecommendedPluginsMode::Legacy);
    assert_eq!(recommendations().await, RecommendedPluginsMode::Legacy);
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn actor_invalidation_reloads_every_sku_only_for_the_matching_account_and_backend() {
    let tmp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let other_server = MockServer::start().await;
    let mut config = load_config(tmp.path(), tmp.path()).await;
    config.chatgpt_base_url = server.uri();
    let mut work = config.clone();
    work.product_sku = Some("tpp".to_string());
    let mut other_backend = config.clone();
    other_backend.chatgpt_base_url = other_server.uri();
    let manager = test_plugins_manager(tmp.path().to_path_buf());
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let other_auth = CodexAuth::from_external_chatgpt_tokens(
        "header.e30.other",
        "other-account",
        /*chatgpt_plan_type*/ None,
    )
    .expect("build second ChatGPT auth");

    let catalogs = [
        (&config, &auth, &server, true, 3),
        (&work, &auth, &server, false, 3),
        (&config, &other_auth, &server, true, 2),
        (&other_backend, &auth, &other_server, true, 1),
    ];
    for (config, auth, server, enabled, calls) in catalogs {
        Mock::given(method("GET"))
            .and(path("/ps/plugins/suggested/codex"))
            .and(header("chatgpt-account-id", auth.get_account_id().unwrap()))
            .and(header(
                "OAI-Product-Sku",
                config.product_sku.as_deref().unwrap_or("codex"),
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"enabled": enabled, "plugins": []})),
            )
            .expect(calls)
            .mount(server)
            .await;
    }
    let read_catalogs = async || {
        for (config, auth, _, enabled, _) in catalogs {
            let expected = if enabled {
                RecommendedPluginsMode::Endpoint {
                    plugins: Vec::new(),
                }
            } else {
                RecommendedPluginsMode::Legacy
            };
            assert_eq!(
                manager
                    .recommended_plugins_mode_for_config(config, Some(auth))
                    .await,
                expected
            );
        }
    };
    read_catalogs().await;
    manager.invalidate_recommendations_for_actors(&config.chatgpt_base_url, [&auth]);
    read_catalogs().await;
    // A local install can span two accounts if the user switches while the prompt is open.
    manager.invalidate_recommendations_for_actors(&config.chatgpt_base_url, [&auth, &other_auth]);
    read_catalogs().await;
}

#[tokio::test]
async fn actor_invalidation_rejects_stale_recommendation_fetch_completion() {
    let tmp = tempfile::tempdir().unwrap();
    write_file(
        &tmp.path().join(CONFIG_TOML_FILE),
        "[features]\nplugins = true\n",
    );
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let server = MockServer::start().await;
    let request_started = Arc::new(tokio::sync::Notify::new());
    let started = Arc::clone(&request_started);
    let (release_response, released) = std::sync::mpsc::channel();
    let released = std::sync::Mutex::new(released);
    let old_response = ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "enabled": true,
        "plugins": [{"id": "plugin_old", "name": "old", "display_name": "Old"}]
    }));
    Mock::given(method("GET"))
        .and(path("/ps/plugins/suggested/codex"))
        .respond_with(move |_: &wiremock::Request| {
            started.notify_one();
            // Wiremock runs its own server thread. Dropping the sender also releases it.
            let _ = released.lock().unwrap().recv();
            old_response.clone()
        })
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/ps/plugins/suggested/codex"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "enabled": true,
            "plugins": []
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut config = load_config(tmp.path(), tmp.path()).await;
    config.chatgpt_base_url = server.uri();
    let manager = test_plugins_manager(tmp.path().to_path_buf());
    let old_lookup = manager.recommended_plugins_mode_for_config(&config, Some(&auth));
    tokio::pin!(old_lookup);
    tokio::select! {
        biased;
        _ = request_started.notified() => {}
        mode = old_lookup.as_mut() => panic!("old fetch finished before release: {mode:?}"),
    }

    manager.invalidate_recommendations_for_actors(&config.chatgpt_base_url, [&auth]);
    release_response
        .send(())
        .expect("release old HTTP response");

    // Keep the old initializer unpolled until the new fetch publishes. An invalidated
    // fetch must not overwrite the fresh result.
    let new_mode = tokio::time::timeout(
        Duration::from_secs(10),
        manager.recommended_plugins_mode_for_config(&config, Some(&auth)),
    )
    .await
    .expect("new lookup should finish independently of the invalidated fetch");
    assert_eq!(
        new_mode,
        RecommendedPluginsMode::Endpoint {
            plugins: Vec::new()
        }
    );
    assert_eq!(
        old_lookup.await,
        RecommendedPluginsMode::Endpoint {
            plugins: vec![RecommendedPlugin {
                config_id: "old@openai-curated-remote".to_string(),
                remote_plugin_id: "plugin_old".to_string(),
                display_name: "Old".to_string(),
            }]
        }
    );
    assert_eq!(
        manager
            .recommended_plugins_mode_for_config(&config, Some(&auth))
            .await,
        new_mode
    );
    server.verify().await;
}

#[tokio::test]
async fn recommended_plugin_candidates_use_endpoint_results_and_filter_disabled_tools() {
    let tmp = tempfile::tempdir().unwrap();
    write_file(
        &tmp.path().join(CONFIG_TOML_FILE),
        r#"[features]
plugins = true
"#,
    );
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ps/plugins/suggested/codex"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "enabled": true,
            "plugins": [
                {
                    "id": "plugin_linear",
                    "name": "linear",
                    "display_name": "Linear"
                },
                {
                    "id": "plugin_github",
                    "name": "github",
                    "display_name": "GitHub"
                }
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut config = load_config(tmp.path(), tmp.path()).await;
    config.chatgpt_base_url = server.uri();
    let manager = test_plugins_manager(tmp.path().to_path_buf());
    let mut installed_linear = remote_installed_plugin("linear");
    installed_linear.id = "plugin_linear".to_string();
    manager.write_remote_installed_plugins_cache(vec![installed_linear]);
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let disabled_tools = [ToolSuggestDisabledTool::plugin(
        "github@openai-curated-remote",
    )];
    let candidates = manager
        .recommended_plugin_candidates_for_config(RecommendedPluginCandidatesInput {
            plugins_config: &config,
            auth: Some(&auth),
            disabled_tools: &disabled_tools,
            app_server_client_name: None,
        })
        .await;

    assert_eq!(
        candidates,
        Some(vec![DiscoverableTool::from(DiscoverablePluginInfo {
            id: "linear@openai-curated-remote".to_string(),
            remote_plugin_id: Some("plugin_linear".to_string()),
            name: "Linear".to_string(),
            description: None,
            has_skills: false,
            mcp_server_names: Vec::new(),
            app_connector_ids: Vec::new(),
        })])
    );
}

#[tokio::test]
async fn recommended_plugins_mode_retries_after_fetch_failure() {
    let tmp = tempfile::tempdir().unwrap();
    write_file(
        &tmp.path().join(CONFIG_TOML_FILE),
        r#"[features]
plugins = true
"#,
    );

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ps/plugins/suggested/codex"))
        .respond_with(ResponseTemplate::new(500).set_body_string("unavailable"))
        .expect(1)
        .mount(&server)
        .await;

    let mut config = load_config(tmp.path(), tmp.path()).await;
    config.chatgpt_base_url = server.uri();
    let manager = test_plugins_manager(tmp.path().to_path_buf());
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let lookup = || manager.recommended_plugins_mode_for_config(&config, Some(&auth));
    let mut first = Box::pin(lookup());
    assert!(futures::poll!(first.as_mut()).is_pending());
    let mut waiting = Box::pin(lookup());
    assert!(futures::poll!(waiting.as_mut()).is_pending());
    drop(first);

    // A waiting caller takes over a cancelled fetch. Both callers share the cold failure.
    let (left, right) = tokio::join!(waiting, lookup());
    assert_eq!(
        (left, right),
        (
            RecommendedPluginsMode::Legacy,
            RecommendedPluginsMode::Legacy
        )
    );
    server.verify().await;
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/ps/plugins/suggested/codex"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "enabled": true,
            "plugins": []
        })))
        .expect(1)
        .mount(&server)
        .await;

    assert_eq!(
        lookup().await,
        RecommendedPluginsMode::Endpoint {
            plugins: Vec::new()
        }
    );
}
