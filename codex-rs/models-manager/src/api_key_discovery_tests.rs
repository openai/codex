//! API-key discovery opt-outs must gate network requests and cached catalog authority.

use super::*;
use codex_protocol::openai_models::ModelOrigin;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn api_key_discovery_disabled_preserves_command_auth_discovery_and_merging() {
    let models = vec![remote_model(
        "command-auth",
        "Command Auth",
        /*priority*/ 0,
    )];
    let endpoint = Arc::new(TestModelsEndpoint {
        has_command_auth: true,
        responses: Mutex::new(vec![Ok(models.clone())].into()),
        ..TestModelsEndpoint::default()
    });
    let manager = OpenAiModelsManager::new_without_cache(
        endpoint.clone(),
        Some(AuthManager::from_auth_for_testing(CodexAuth::from_api_key(
            "test-key",
        ))),
    );
    let mut merged = load_remote_models_from_file().unwrap();
    merged.extend(models.clone());
    assert_eq!(
        manager
            .raw_model_catalog(RefreshStrategy::Online, DEFAULT_HTTP_CLIENT_FACTORY)
            .await
            .models,
        merged
    );
    assert_eq!(endpoint.fetch_count(), 1);
}

#[tokio::test]
async fn disabled_discovery_records_bypass_for_cold_and_initialized_catalogs() {
    let endpoint = TestModelsEndpoint::without_refresh(vec![vec![remote_model(
        "dynamic", "Dynamic", /*priority*/ 0,
    )]]);
    let auth = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("test-key"));
    let manager = OpenAiModelsManager::new_without_cache(endpoint.clone(), Some(auth));
    let http = DEFAULT_HTTP_CLIENT_FACTORY;
    let bundled = load_remote_models_from_file().unwrap();

    for initialized in [false, true] {
        if initialized {
            manager.set_api_key_model_discovery_enabled(/*enabled*/ true);
            manager.ensure_initialized(http.clone()).await;
            manager.set_api_key_model_discovery_enabled(/*enabled*/ false);
        }
        let observed = crate::lookup::observe(async {
            manager.ensure_initialized(http.clone()).await;
            for strategy in [RefreshStrategy::InMemory, RefreshStrategy::OnlineIfUncached] {
                assert_eq!(
                    manager
                        .raw_model_catalog(strategy, http.clone())
                        .await
                        .models,
                    bundled
                );
            }
            assert_eq!(manager.get_remote_models().await, bundled);
            assert_eq!(manager.try_get_remote_models().unwrap(), bundled);
        })
        .await;
        assert_eq!(observed, vec![("bypass", "fallback", "foreground"); 5]);
        assert_eq!(endpoint.fetch_count(), usize::from(initialized));
    }
}

#[tokio::test]
async fn api_key_discovery_flag_controls_fetches_and_cached_catalogs() {
    let home = tempdir().unwrap();
    let models = vec![remote_model("dynamic", "Dynamic", /*priority*/ 0)];
    let endpoint = TestModelsEndpoint::without_refresh(vec![models.clone()]);
    let auth = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("test-key"));
    let manager =
        OpenAiModelsManager::new(home.path().into(), endpoint.clone(), Some(auth.clone()));
    let bundled = load_remote_models_from_file().unwrap();
    let config = ModelsManagerConfig::default();

    // Per-request overrides must not change the shared bundled fallback used by later lookups.
    let bundled_model = bundled.first().expect("bundled model");
    let overrides = ModelsManagerConfig {
        base_instructions: Some("Instructions for this request only".to_string()),
        ..Default::default()
    };
    let mut expected_model = bundled_model.clone();
    expected_model
        .model_messages
        .get_or_insert_default()
        .instructions_template = overrides.base_instructions.as_deref().map(Into::into);
    assert_eq!(
        manager
            .get_model_info(&bundled_model.slug, &overrides)
            .await,
        CatalogModel {
            model: expected_model.into(),
            origin: ModelOrigin::Bundled,
        }
    );
    assert_eq!(
        manager.get_model_info(&bundled_model.slug, &config).await,
        CatalogModel {
            model: bundled_model.clone().into(),
            origin: ModelOrigin::Bundled,
        }
    );

    for strategy in [
        RefreshStrategy::Online,
        RefreshStrategy::OnlineIfUncached,
        RefreshStrategy::Offline,
    ] {
        assert_eq!(
            manager
                .raw_model_catalog(strategy, DEFAULT_HTTP_CLIENT_FACTORY)
                .await
                .models,
            bundled
        );
    }
    assert_eq!(endpoint.fetch_count(), 0);

    let manager =
        OpenAiModelsManager::new(home.path().into(), endpoint.clone(), Some(auth.clone()));
    manager.set_api_key_model_discovery_enabled(/*enabled*/ true);
    assert_eq!(
        manager
            .raw_model_catalog(RefreshStrategy::Online, DEFAULT_HTTP_CLIENT_FACTORY)
            .await
            .models,
        models
    );
    assert_eq!(endpoint.fetch_count(), 1);
    assert_eq!(
        manager.get_model_info("dynamic", &config).await,
        CatalogModel {
            model: models[0].clone().into(),
            origin: ModelOrigin::Provider
        }
    );

    // A runtime rollback must also suppress the already-loaded catalog.
    manager.set_api_key_model_discovery_enabled(/*enabled*/ false);
    assert_eq!(
        manager
            .raw_model_catalog(RefreshStrategy::Online, DEFAULT_HTTP_CLIENT_FACTORY)
            .await
            .models,
        bundled
    );
    assert_eq!(manager.try_get_remote_models().unwrap(), bundled);
    assert_eq!(
        manager.get_model_info("dynamic", &config).await.origin,
        ModelOrigin::Synthetic
    );
    assert_eq!(endpoint.fetch_count(), 1);

    // A new session must honor its startup flag even when a matching disk cache exists.
    for enabled in [false, true] {
        let restarted =
            OpenAiModelsManager::new(home.path().into(), endpoint.clone(), Some(auth.clone()));
        restarted.set_api_key_model_discovery_enabled(enabled);
        let expected = if enabled { &models } else { &bundled };
        for strategy in [RefreshStrategy::Offline, RefreshStrategy::OnlineIfUncached] {
            assert_eq!(
                &restarted
                    .raw_model_catalog(strategy, DEFAULT_HTTP_CLIENT_FACTORY)
                    .await
                    .models,
                expected
            );
        }
        assert_eq!(&restarted.try_get_remote_models().unwrap(), expected);
    }
    assert_eq!(endpoint.fetch_count(), 1);
}
