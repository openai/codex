#![cfg(not(target_os = "windows"))]
use anyhow::Result;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::built_in_model_providers;
use codex_models_manager::CatalogModel;
use codex_models_manager::EtagHint;
use codex_models_manager::ModelOrigin;
use codex_models_manager::ModelsManagerConfig;
use codex_models_manager::bundled_models_response;
use codex_models_manager::cache::ModelsCache;
use codex_models_manager::cache::ModelsCacheEntry;
use codex_models_manager::cache::ModelsCacheError;
use codex_models_manager::cache::ModelsCacheFuture;
use codex_models_manager::manager::ModelCatalogSettings;
use codex_models_manager::manager::RefreshStrategy;
use codex_models_manager::manager::SharedModelsManager;
use codex_models_manager::model_info::BASE_INSTRUCTIONS;
use codex_models_manager::model_info::model_info_from_slug;
use codex_prompts::render_model_instructions;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ConfigShellToolType;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelMessages;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::openai_models::ModelVisibility;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use codex_protocol::openai_models::TruncationPolicyConfig;
use codex_protocol::openai_models::default_input_modalities;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::user_input::UserInput;
use core_test_support::TempDirExt;
use core_test_support::load_default_config_for_test;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_models_once;
use core_test_support::responses::mount_models_once_with_delay;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::skip_if_sandbox;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::local_requests;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio::time::sleep;
use tokio::time::timeout;
use wiremock::BodyPrintLimit;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

const REMOTE_MODEL_SLUG: &str = "codex-test";

enum ChildCatalogCache {
    Warm,
    Cold,
    Disabled,
}

#[test_case(ChildCatalogCache::Warm; "warm_cache")]
#[test_case(ChildCatalogCache::Cold; "cold_cache")]
#[test_case(ChildCatalogCache::Disabled; "without_cache")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_loads_remote_tool_search_with_thread_provider_headers(
    cache: ChildCatalogCache,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = MockServer::start().await;
    let cache_home = TempDir::new()?;
    let catalog_settings = match cache {
        ChildCatalogCache::Warm | ChildCatalogCache::Cold => {
            ModelCatalogSettings::disk(cache_home.path().to_path_buf())
        }
        ChildCatalogCache::Disabled => ModelCatalogSettings::default(),
    };
    let mut model = test_remote_model(
        REMOTE_MODEL_SLUG,
        ModelVisibility::List,
        /*priority*/ 0,
    );
    model.supports_search_tool = true;
    let _models = Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ModelsResponse {
            models: vec![model],
        }))
        .expect(match cache {
            ChildCatalogCache::Warm => 2..=2,
            ChildCatalogCache::Cold | ChildCatalogCache::Disabled => 2..=3,
        })
        .mount_as_scoped(&server)
        .await;
    let mut test = test_codex()
        .with_model(REMOTE_MODEL_SLUG)
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model_catalog_settings(catalog_settings)
        .with_config(|config| {
            config
                .features
                .enable(Feature::Collab)
                .expect("enable collaboration");
            config
                .features
                .disable(Feature::MultiAgentV2)
                .expect("disable multi-agent v2");
            config.agent_max_depth = 2;
        })
        .build_with_auto_env(&server)
        .await?;
    test.codex.shutdown_and_wait().await?;
    test.config
        .model_provider
        .http_headers
        .get_or_insert_default()
        .insert("X-OpenAI-Product-Sku".to_string(), "test-product".into());
    let root = test
        .thread_manager
        .start_thread(StartThreadOptions {
            metrics_service_name: Some("codex_work_cca".to_string()),
            ..test.start_thread_options().await
        })
        .await?;
    test.codex = root.thread;
    test.session_configured = root.session_configured;
    if matches!(cache, ChildCatalogCache::Cold) {
        tokio::fs::remove_file(cache_home.path().join("models_cache.codex_work_cca.json")).await?;
    }
    assert_child_retains_tool_search(&mut test, &server).await
}

#[derive(Debug, Default)]
struct FailingWritesCache {
    entry: Mutex<Option<ModelsCacheEntry>>,
    reject_writes: AtomicBool,
}

impl ModelsCache for FailingWritesCache {
    fn load<'a>(
        &'a self,
        _client_version: &'a str,
    ) -> ModelsCacheFuture<'a, Result<Option<ModelsCacheEntry>, ModelsCacheError>> {
        Box::pin(async { Ok(self.entry.lock().expect("cache lock").clone()) })
    }

    fn store<'a>(
        &'a self,
        entry: &'a ModelsCacheEntry,
    ) -> ModelsCacheFuture<'a, Result<(), ModelsCacheError>> {
        Box::pin(async move {
            if self.reject_writes.load(Ordering::SeqCst) {
                return Err(ModelsCacheError::new("injected cache write failure"));
            }
            *self.entry.lock().expect("cache lock") = Some(entry.clone());
            Ok(())
        })
    }

    fn refresh_ttl<'a>(
        &'a self,
        _client_version: &'a str,
        _identity: &'a str,
        _etag: &'a str,
    ) -> ModelsCacheFuture<'a, Result<(), ModelsCacheError>> {
        Box::pin(async { Err(ModelsCacheError::new("unexpected TTL refresh")) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_preserves_parent_catalog_after_cache_write_failure() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = MockServer::start().await;
    let cache = Arc::new(FailingWritesCache::default());
    let mut model = test_remote_model(
        REMOTE_MODEL_SLUG,
        ModelVisibility::List,
        /*priority*/ 0,
    );
    model.supports_search_tool = false;
    let initial = mount_models_once(
        &server,
        ModelsResponse {
            models: vec![model.clone()],
        },
    )
    .await;
    let mut test = test_codex()
        .with_model(REMOTE_MODEL_SLUG)
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model_catalog_settings(ModelCatalogSettings::with_cache(cache.clone()))
        .with_config(|config| {
            config
                .features
                .enable(Feature::Collab)
                .expect("enable collaboration");
            config
                .features
                .disable(Feature::MultiAgentV2)
                .expect("disable multi-agent v2");
            config.agent_max_depth = 2;
        })
        .build_with_auto_env(&server)
        .await?;
    assert_eq!(initial.requests().len(), 1);

    model.supports_search_tool = true;
    let updated = mount_models_once(
        &server,
        ModelsResponse {
            models: vec![model],
        },
    )
    .await;
    cache.reject_writes.store(/*val*/ true, Ordering::SeqCst);
    let manager = test.thread_manager.get_models_manager();
    manager
        .list_models(RefreshStrategy::Online, test.config.http_client_factory())
        .await;
    let model_config = test.config.to_models_manager_config();
    let before = manager
        .get_model_info(REMOTE_MODEL_SLUG, &model_config)
        .await;
    assert!(before.supports_search_tool);
    assert!(
        !cache
            .entry
            .lock()
            .expect("cache lock")
            .as_ref()
            .expect("older cached catalog")
            .models[0]
            .supports_search_tool
    );

    assert_child_retains_tool_search(&mut test, &server).await?;
    assert_eq!(
        manager
            .get_model_info(REMOTE_MODEL_SLUG, &model_config)
            .await,
        before
    );
    assert_eq!(updated.requests().len(), 1);
    Ok(())
}

async fn assert_child_retains_tool_search(test: &mut TestCodex, server: &MockServer) -> Result<()> {
    let responses = mount_sse_sequence(
        server,
        vec![
            sse(vec![
                ev_response_created("parent-spawn"),
                ev_function_call_with_namespace(
                    "spawn-child",
                    "multi_agent_v1",
                    "spawn_agent",
                    &json!({"message": "Say done."}).to_string(),
                ),
                ev_completed("parent-spawn"),
            ]),
            sse(vec![ev_response_created("done-1"), ev_completed("done-1")]),
            sse(vec![ev_response_created("done-2"), ev_completed("done-2")]),
        ],
    )
    .await;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.submit_turn("Spawn a child.").await?;
    let child_id = timeout(Duration::from_secs(10), created.recv()).await??;
    let child = test.thread_manager.get_thread(child_id).await?;
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    let requests = responses.requests();
    let child_request = requests
        .iter()
        .find(|request| request.header("thread-id") == Some(child_id.to_string()))
        .expect("child's first Responses request");
    for (thread, request) in [("root", &requests[0]), ("child", child_request)] {
        assert_eq!(request.body_json()["model"], REMOTE_MODEL_SLUG);
        assert!(
            request.body_json()["tools"]
                .as_array()
                .expect("request tools array")
                .iter()
                .any(|tool| { tool["type"] == "tool_search" }),
            "{thread} must retain deferred tool search"
        );
    }
    child.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_update_plan_preserves_custom_catalog_instructions() -> Result<()> {
    skip_if_no_network!(Ok(()));
    const INSTRUCTIONS: &str = "## Plan tool\nNever deploy without explicit approval.\n";
    let server = start_mock_server().await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let mut catalog = bundled_models_response()?;
    let model = catalog
        .models
        .iter_mut()
        .find(|model| model.slug == "gpt-5.5")
        .expect("bundled gpt-5.5 model");
    let messages = model
        .model_messages
        .as_mut()
        .expect("model prompt templates");
    messages.instructions_template = Some(INSTRUCTIONS.into());
    let test = test_codex()
        .with_model("gpt-5.5")
        .with_config(move |config| {
            config.update_plan_enabled = false;
            config.model_catalog = Some(catalog);
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_turn("hello").await?;
    let request = response.single_request().body_json();
    assert_eq!(response.single_request().instructions_text(), INSTRUCTIONS);
    assert!(!request["tools"].to_string().contains("update_plan"));
    Ok(())
}

async fn manager_with_omitted_model(
    auth: CodexAuth,
) -> Result<(TempDir, SharedModelsManager, ModelInfo)> {
    let home = TempDir::new()?;
    let provider = ModelProviderInfo::create_openai_provider(/*base_url*/ None);
    let offered = ModelInfo {
        visibility: ModelVisibility::List,
        ..model_info_from_slug("offered")
    };
    let cache = codex_model_provider::test_support::models_cache_entry(
        &provider,
        Some(&auth),
        vec![offered.clone()],
    );
    std::fs::write(
        home.path().join("models_cache.json"),
        serde_json::to_vec(&cache)?,
    )?;
    let manager = codex_core::test_support::models_manager_with_provider(
        home.path().to_path_buf(),
        codex_core::test_support::auth_manager_from_auth(auth),
        provider,
    );
    manager.set_api_key_model_discovery_enabled(/*enabled*/ true);
    manager
        .list_models(
            RefreshStrategy::Offline,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;

    Ok((home, manager, offered))
}

#[test_case(CodexAuth::create_dummy_chatgpt_auth_for_testing(); "chatgpt")]
#[test_case(CodexAuth::from_api_key("test-key"); "api_key")]
#[tokio::test]
async fn omitted_model_uses_bundled_settings_without_rejoining_the_picker(
    auth: CodexAuth,
) -> Result<()> {
    let (_home, manager, offered) = manager_with_omitted_model(auth).await?;
    let config = ModelsManagerConfig::default();
    for bundled in bundled_models_response()?
        .models
        .into_iter()
        .filter(|model| model.supported_in_api)
    {
        assert_eq!(
            manager.get_model_info(&bundled.slug, &config).await,
            CatalogModel {
                model: bundled.into(),
                origin: ModelOrigin::Bundled,
            }
        );
    }
    assert_eq!(manager.get_remote_models().await, vec![offered]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_chatgpt_model_uses_bundled_defaults_and_keeps_its_name() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let (_home, manager, _) = manager_with_omitted_model(auth.clone()).await?;
    let slug = "future-chat-model";
    let config = ModelsManagerConfig::default();
    let default = manager
        .get_model_info(&bundled_default_model_slug(), &config)
        .await;
    assert_eq!(
        manager.get_model_info(slug, &config).await,
        CatalogModel {
            model: ModelInfo {
                slug: slug.to_owned(),
                display_name: slug.to_owned(),
                ..default.model.as_ref().clone()
            }
            .into(),
            origin: ModelOrigin::Synthetic,
        }
    );

    let server = start_mock_server().await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let test = test_codex()
        .with_auth(auth)
        .with_models_manager(manager)
        .with_model(slug)
        .with_config(|config| config.update_plan_enabled = true)
        .build_with_auto_env(&server)
        .await?;
    test.submit_turn("hello").await?;
    let request = response.single_request();
    let body = request.body_json();
    assert_eq!(body["model"], slug);
    assert_eq!(
        request.instructions_text(),
        render_model_instructions(&default)
    );
    assert_eq!(
        request
            .header("x-openai-internal-codex-responses-lite")
            .as_deref(),
        default.use_responses_lite.then_some("true")
    );
    Ok(())
}

#[tokio::test]
async fn unknown_api_key_model_keeps_generic_settings() -> Result<()> {
    let slug = "future-chat-model";
    let (_home, manager, _) =
        manager_with_omitted_model(CodexAuth::from_api_key("test-key")).await?;
    assert_eq!(
        manager
            .get_model_info(slug, &ModelsManagerConfig::default())
            .await,
        CatalogModel {
            model: model_info_from_slug(slug).into(),
            origin: ModelOrigin::Synthetic,
        }
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_model_sends_builtin_instructions() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let mut builder = test_codex()
        .with_model("future-custom-model")
        .with_config(|config| config.update_plan_enabled = true);
    let test = builder.build_with_auto_env(&server).await?;

    test.submit_turn("use fallback model metadata").await?;

    let request = response.single_request();
    assert_eq!(request.instructions_text(), BASE_INSTRUCTIONS);
    let body = request.body_json();
    let tools = body["tools"]
        .as_array()
        .expect("fallback model tools should be present");
    for tool_name in ["exec_command", "write_stdin"] {
        assert!(
            tools
                .iter()
                .any(|tool| tool["name"].as_str() == Some(tool_name)),
            "fallback model should expose {tool_name}: {tools:?}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_models_get_model_info_uses_longest_matching_prefix() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::start().await;
    let generic = test_remote_model_with_policy(
        "gpt-5.3",
        ModelVisibility::List,
        /*priority*/ 1_000,
        TruncationPolicyConfig::bytes(/*limit*/ 10_000),
    );
    let specific = test_remote_model_with_policy(
        "gpt-5.3-codex",
        ModelVisibility::List,
        /*priority*/ 1_000,
        TruncationPolicyConfig::bytes(/*limit*/ 10_000),
    );
    let specific = ModelInfo {
        display_name: "GPT 5.3 Codex".to_string(),
        model_messages: Some(ModelMessages {
            instructions_template: Some("use specific prefix".into()),
            ..Default::default()
        }),
        ..specific
    };
    let generic = ModelInfo {
        display_name: "GPT 5.3".to_string(),
        model_messages: Some(ModelMessages {
            instructions_template: Some("use generic prefix".into()),
            ..Default::default()
        }),
        ..generic
    };
    mount_models_once(
        &server,
        ModelsResponse {
            models: vec![generic.clone(), specific.clone()],
        },
    )
    .await;

    let codex_home = TempDir::new()?;
    let config = load_default_config_for_test(&codex_home).await;

    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let provider = ModelProviderInfo {
        base_url: Some(format!("{}/v1", server.uri())),
        ..built_in_model_providers(/* openai_base_url */ /*openai_base_url*/ None)["openai"].clone()
    };
    let manager = codex_core::test_support::models_manager_with_provider(
        codex_home.path().to_path_buf(),
        codex_core::test_support::auth_manager_from_auth(auth),
        provider,
    );

    manager
        .list_models(
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;

    let model_info = manager
        .get_model_info("gpt-5.3-codex-test", &config.to_models_manager_config())
        .await;

    assert_eq!(model_info.slug, "gpt-5.3-codex-test");
    assert_eq!(
        render_model_instructions(&model_info),
        render_model_instructions(&specific)
    );

    Ok(())
}

/// Scenario: the model advertises a default 273k context window and a 400k max
/// context window, and the user explicitly configures 1M. This verifies the
/// runtime turn clamps the override to the advertised max window.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_models_config_context_window_override_clamps_to_max_context_window() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::start().await;
    let requested_model = "gpt-5.4-test";
    let mut remote_model =
        test_remote_model("gpt-5.4", ModelVisibility::List, /*priority*/ 1_000);
    remote_model.context_window = Some(273_000);
    remote_model.max_context_window = Some(400_000);
    remote_model.effective_context_window_percent = 100;
    mount_models_once(
        &server,
        ModelsResponse {
            models: vec![remote_model],
        },
    )
    .await;
    mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;

    let TestCodex { codex, .. } = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(|config| {
            config.model = Some(requested_model.to_string());
            config.model_context_window = Some(1_000_000);
        })
        .build(&server)
        .await?;

    codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "check context window".into(),
            text_elements: Vec::new(),
        }]))
        .await?;

    let turn_started_event = wait_for_event(&codex, |event| {
        matches!(
            event,
            EventMsg::TurnStarted(started)
                if started.model_context_window == Some(400_000)
        )
    })
    .await;
    let EventMsg::TurnStarted(turn_started) = turn_started_event else {
        unreachable!("wait_for_event returned unexpected event");
    };

    assert_eq!(turn_started.model_context_window, Some(400_000));

    Ok(())
}

/// Scenario: the user explicitly configures a context window above the model's
/// max_context_window. This verifies the runtime window is clamped to the max
/// instead of using the oversized config value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_models_config_override_above_max_uses_max_context_window() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::start().await;
    let requested_model = "gpt-5.4-test";
    let mut remote_model =
        test_remote_model("gpt-5.4", ModelVisibility::List, /*priority*/ 1_000);
    remote_model.context_window = Some(273_000);
    remote_model.max_context_window = Some(400_000);
    remote_model.effective_context_window_percent = 100;
    mount_models_once(
        &server,
        ModelsResponse {
            models: vec![remote_model],
        },
    )
    .await;
    mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;

    let TestCodex { codex, .. } = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(|config| {
            config.model = Some(requested_model.to_string());
            config.model_context_window = Some(500_000);
        })
        .build(&server)
        .await?;

    codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "check context window".into(),
            text_elements: Vec::new(),
        }]))
        .await?;

    let turn_started_event = wait_for_event(&codex, |event| {
        matches!(
            event,
            EventMsg::TurnStarted(started)
                if started.model_context_window == Some(400_000)
        )
    })
    .await;
    let EventMsg::TurnStarted(turn_started) = turn_started_event else {
        unreachable!("wait_for_event returned unexpected event");
    };

    assert_eq!(turn_started.model_context_window, Some(400_000));

    Ok(())
}

/// Scenario: model metadata includes both context_window and max_context_window,
/// but the user did not configure an override. This verifies the runtime keeps
/// using the model's default context_window in the no-override path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_models_use_context_window_when_config_override_is_absent() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::start().await;
    let requested_model = "gpt-5.4-test";
    let mut remote_model =
        test_remote_model("gpt-5.4", ModelVisibility::List, /*priority*/ 1_000);
    remote_model.context_window = Some(273_000);
    remote_model.max_context_window = Some(400_000);
    remote_model.effective_context_window_percent = 100;
    mount_models_once(
        &server,
        ModelsResponse {
            models: vec![remote_model],
        },
    )
    .await;
    mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;

    let TestCodex { codex, .. } = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(|config| {
            config.model = Some(requested_model.to_string());
        })
        .build(&server)
        .await?;

    codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "check context window".into(),
            text_elements: Vec::new(),
        }]))
        .await?;

    let turn_started_event = wait_for_event(&codex, |event| {
        matches!(
            event,
            EventMsg::TurnStarted(started)
                if started.model_context_window == Some(273_000)
        )
    })
    .await;
    let EventMsg::TurnStarted(turn_started) = turn_started_event else {
        unreachable!("wait_for_event returned unexpected event");
    };

    assert_eq!(turn_started.model_context_window, Some(273_000));

    Ok(())
}

#[test_case(ReasoningEffort::Custom("future".to_string()), "future", Some("Catalog follow-up instructions."); "custom")]
#[test_case(ReasoningEffort::Persistent, "disabled", None; "persistent")]
#[test_case(ReasoningEffort::Persistent, "disabled", Some("Catalog follow-up instructions."); "persistent override")]
#[test_case(ReasoningEffort::Persistent, "disabled", Some(""); "empty persistent override")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_models_long_model_slug_is_sent_with_supported_reasoning(
    effort: ReasoningEffort,
    expected_wire_effort: &str,
    catalog_instructions: Option<&str>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::start().await;
    let requested_model = "gpt-5.3-codex-test";
    let prefix_model = "gpt-5.3-codex";
    let base_instructions = "Keep the catalog base instructions.";
    let developer_instructions = "Keep the configured developer instructions.";
    let mut remote_model = test_remote_model_with_policy(
        prefix_model,
        ModelVisibility::List,
        /*priority*/ 1_000,
        TruncationPolicyConfig::bytes(/*limit*/ 10_000),
    );
    remote_model.default_reasoning_level = Some(effort.clone());
    remote_model.supported_reasoning_levels = vec![
        ReasoningEffortPreset {
            effort: ReasoningEffort::Medium,
            description: ReasoningEffort::Medium.to_string(),
        },
        ReasoningEffortPreset {
            effort: effort.clone(),
            description: effort.to_string(),
        },
    ];
    remote_model.default_reasoning_summary = ReasoningSummary::Detailed;
    remote_model.model_messages = Some(ModelMessages {
        persistent_instructions: catalog_instructions.map(Into::into),
        instructions_template: Some(base_instructions.into()),
        ..Default::default()
    });
    mount_models_once(
        &server,
        ModelsResponse {
            models: vec![remote_model],
        },
    )
    .await;

    let response_mock = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;

    let TestCodex { codex, .. } = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(|config| {
            config.model = Some(requested_model.to_string());
            config.developer_instructions = Some(developer_instructions.to_string());
        })
        .build_with_auto_env(&server)
        .await?;

    codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "check model slug".into(),
            text_elements: Vec::new(),
        }]))
        .await?;

    wait_for_event(&codex, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let request = response_mock.single_request();
    let body = request.body_json();
    let reasoning_effort = body
        .get("reasoning")
        .and_then(|reasoning| reasoning.get("effort"))
        .and_then(|value| value.as_str());
    let reasoning_summary = body
        .get("reasoning")
        .and_then(|reasoning| reasoning.get("summary"))
        .and_then(|value| value.as_str());
    assert_eq!(body["model"].as_str(), Some(requested_model));
    assert_eq!(reasoning_effort, Some(expected_wire_effort));
    assert_eq!(reasoning_summary, Some("detailed"));
    assert_eq!(request.instructions_text(), base_instructions);
    assert!(
        request
            .message_input_texts("developer")
            .iter()
            .any(|text| text.contains(developer_instructions))
    );

    let persistent_instructions = request
        .message_input_texts("developer")
        .into_iter()
        .filter(|text| text.starts_with("<persistent_mode>"))
        .collect::<Vec<_>>();
    if effort != ReasoningEffort::Persistent || catalog_instructions == Some("") {
        assert!(persistent_instructions.is_empty());
    } else if let Some(instructions) = catalog_instructions {
        assert_eq!(
            persistent_instructions,
            vec![format!(
                "<persistent_mode>\n{instructions}\n</persistent_mode>"
            )]
        );
    } else {
        assert_eq!(persistent_instructions.len(), 1);
        assert!(persistent_instructions[0].starts_with(
            "<persistent_mode>\n## Proactivity\n\nAfter you've completed the user task and delivered the final answer,"
        ));
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn namespaced_model_slug_uses_catalog_metadata_without_fallback_warning() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::start().await;
    let requested_model = "custom/gpt-5.5-codex";
    let response_mock = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;

    let TestCodex { codex, .. } = test_codex()
        .with_model(requested_model)
        .build(&server)
        .await?;

    codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "check namespaced model metadata".into(),
            text_elements: Vec::new(),
        }]))
        .await?;

    let mut fallback_warning_count = 0;
    loop {
        let event = wait_for_event(&codex, |_| true).await;
        match event {
            EventMsg::Warning(warning)
                if warning.message.contains("Defaulting to fallback metadata") =>
            {
                fallback_warning_count += 1;
            }
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }

    let body = response_mock.single_request().body_json();
    assert_eq!(body["model"].as_str(), Some(requested_model));
    assert_eq!(fallback_warning_count, 0);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_models_remote_model_uses_unified_exec() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::builder()
        .body_print_limit(BodyPrintLimit::Limited(80_000))
        .start()
        .await;

    let remote_model = ModelInfo {
        slug: REMOTE_MODEL_SLUG.to_string(),
        display_name: "Remote Test".to_string(),
        description: Some("A remote model that requires the test shell".to_string()),
        default_reasoning_level: Some(ReasoningEffort::Medium),
        supported_reasoning_levels: vec![ReasoningEffortPreset {
            effort: ReasoningEffort::Medium,
            description: ReasoningEffort::Medium.to_string(),
        }],
        shell_type: ConfigShellToolType::UnifiedExec,
        visibility: ModelVisibility::List,
        supported_in_api: true,
        input_modalities: default_input_modalities(),
        supports_search_tool: false,
        deferred_message_user_tools: false,
        defer_environment_context: false,
        supports_experimental_context: false,
        use_responses_lite: false,
        supports_reasoning_effort_updates: false,
        guardian: None,
        node_repl_auto_review_required: false,
        node_repl_disabled: false,
        auto_review_model_override: None,
        model_specialty: None,
        tool_mode: None,
        multi_agent_version: None,
        multi_agent_reasoning_effort: None,
        multi_agent_tools_in_code_mode: None,
        code_mode_all_tools_schema: None,
        compress_skill_paths: None,
        model_etag: None,
        pathless_host_skills: None,
        injected_additional_context_keys: None,
        priority: 1,
        additional_speed_tiers: Vec::new(),
        service_tiers: Vec::new(),
        default_service_tier: None,
        available_access_programs: None,
        upgrade: None,
        model_messages: None,
        skill_catalog_layout: None,
        defer_skill_tools: None,
        short_skill_tool_descriptions: None,
        include_skills_usage_instructions: false,
        include_plugin_usage_instructions: false,
        include_apps_usage_instructions: false,
        supports_reasoning_summary_parameter: true,
        default_reasoning_summary: ReasoningSummary::Auto,
        support_verbosity: false,
        default_verbosity: None,
        availability_nux: None,
        apply_patch_tool_type: None,
        web_search_tool_type: Default::default(),
        truncation_policy: TruncationPolicyConfig::bytes(/*limit*/ 10_000),
        supports_image_detail_original: false,
        context_window: Some(272_000),
        max_context_window: None,
        auto_compact_token_limit: None,
        comp_hash: None,
        effective_context_window_percent: 95,
        experimental_supported_tools: Vec::new(),
    };

    let mut models_response = serde_json::to_value(ModelsResponse {
        models: vec![remote_model],
    })?;
    models_response["models"][0]["shell_type"] = json!("shell_command");
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(models_response))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;

    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(|config| {
            config.model = Some("gpt-5.4".to_string());
        });
    let TestCodex {
        codex,
        cwd,
        config,
        thread_manager,
        ..
    } = builder.build(&server).await?;

    let models_manager = thread_manager.get_models_manager();
    let available_model = wait_for_model_available(&models_manager, REMOTE_MODEL_SLUG).await;

    assert_eq!(available_model.model, REMOTE_MODEL_SLUG);

    let model_info = models_manager
        .get_model_info(REMOTE_MODEL_SLUG, &config.to_models_manager_config())
        .await;
    assert_eq!(model_info.shell_type, ConfigShellToolType::UnifiedExec);

    core_test_support::submit_thread_settings(
        &codex,
        ThreadSettingsOverrides {
            model: Some(REMOTE_MODEL_SLUG.to_string()),
            ..Default::default()
        },
    )
    .await?;

    let call_id = "call";
    let args = json!({
        "cmd": "/bin/echo call",
        "yield_time_ms": 250,
    });
    let responses = vec![
        sse(vec![
            ev_response_created("resp-1"),
            ev_function_call(call_id, "exec_command", &serde_json::to_string(&args)?),
            ev_completed("resp-1"),
        ]),
        sse(vec![
            ev_response_created("resp-2"),
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-2"),
        ]),
    ];
    let response_mock = mount_sse_sequence(&server, responses).await;

    let cwd_path = cwd.abs();
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, cwd_path.as_path());
    codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "run call".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(local_requests(cwd_path)),
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                summary: Some(ReasoningSummary::Auto),
                ..Default::default()
            }),
        )
        .await?;

    let begin_event = wait_for_event_match(&codex, |msg| match msg {
        EventMsg::ExecCommandBegin(event) if event.call_id == call_id => Some(event.clone()),
        _ => None,
    })
    .await;

    assert_eq!(begin_event.source, ExecCommandSource::UnifiedExecStartup);

    wait_for_event(&codex, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let request = response_mock
        .requests()
        .into_iter()
        .next()
        .expect("remote model should receive an inference request");
    let body = request.body_json();
    let tools = body["tools"]
        .as_array()
        .expect("remote model tools should be present");
    for tool_name in ["exec_command", "write_stdin"] {
        assert!(
            tools
                .iter()
                .any(|tool| tool["name"].as_str() == Some(tool_name)),
            "legacy remote model metadata should expose {tool_name}: {tools:?}"
        );
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_models_truncation_policy_without_override_preserves_remote() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::builder()
        .body_print_limit(BodyPrintLimit::Limited(80_000))
        .start()
        .await;

    let slug = "codex-test-truncation-policy";
    let remote_model = test_remote_model_with_policy(
        slug,
        ModelVisibility::List,
        /*priority*/ 1,
        TruncationPolicyConfig::bytes(/*limit*/ 12_000),
    );
    mount_models_once(
        &server,
        ModelsResponse {
            models: vec![remote_model],
        },
    )
    .await;

    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(|config| {
            config.model = Some("gpt-5.4".to_string());
        });
    let test = builder.build(&server).await?;

    let models_manager = test.thread_manager.get_models_manager();
    wait_for_model_available(&models_manager, slug).await;

    let model_info = models_manager
        .get_model_info(slug, &test.config.to_models_manager_config())
        .await;
    assert_eq!(
        model_info.truncation_policy,
        TruncationPolicyConfig::bytes(/*limit*/ 12_000)
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_models_truncation_policy_with_tool_output_override() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::builder()
        .body_print_limit(BodyPrintLimit::Limited(80_000))
        .start()
        .await;

    let slug = "codex-test-truncation-override";
    let remote_model = test_remote_model_with_policy(
        slug,
        ModelVisibility::List,
        /*priority*/ 1,
        TruncationPolicyConfig::bytes(/*limit*/ 10_000),
    );
    mount_models_once(
        &server,
        ModelsResponse {
            models: vec![remote_model],
        },
    )
    .await;

    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(|config| {
            config.model = Some("gpt-5.4".to_string());
            config.tool_output_token_limit = Some(50);
        });
    let test = builder.build(&server).await?;

    let models_manager = test.thread_manager.get_models_manager();
    wait_for_model_available(&models_manager, slug).await;

    let model_info = models_manager
        .get_model_info(slug, &test.config.to_models_manager_config())
        .await;
    assert_eq!(
        model_info.truncation_policy,
        TruncationPolicyConfig::bytes(/*limit*/ 200)
    );

    Ok(())
}

#[test_case(CodexAuth::create_dummy_chatgpt_auth_for_testing(); "chatgpt")]
#[test_case(CodexAuth::from_api_key("test-api-key"); "api key")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_models_apply_legacy_instructions(auth: CodexAuth) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::builder()
        .body_print_limit(BodyPrintLimit::Limited(80_000))
        .start()
        .await;

    let model = "test-gpt-5-remote";

    let remote_instructions = "Use the remote instructions template only.";
    let remote_model = ModelInfo {
        slug: model.to_string(),
        display_name: "Parallel Remote".to_string(),
        description: Some("A remote model with custom instructions".to_string()),
        default_reasoning_level: Some(ReasoningEffort::Medium),
        supported_reasoning_levels: vec![ReasoningEffortPreset {
            effort: ReasoningEffort::Medium,
            description: ReasoningEffort::Medium.to_string(),
        }],
        shell_type: ConfigShellToolType::UnifiedExec,
        visibility: ModelVisibility::List,
        supported_in_api: true,
        input_modalities: default_input_modalities(),
        supports_search_tool: false,
        deferred_message_user_tools: false,
        defer_environment_context: false,
        supports_experimental_context: false,
        use_responses_lite: false,
        supports_reasoning_effort_updates: false,
        guardian: None,
        node_repl_auto_review_required: false,
        node_repl_disabled: false,
        auto_review_model_override: None,
        model_specialty: None,
        tool_mode: None,
        multi_agent_version: None,
        multi_agent_reasoning_effort: None,
        multi_agent_tools_in_code_mode: None,
        code_mode_all_tools_schema: None,
        compress_skill_paths: None,
        model_etag: None,
        pathless_host_skills: None,
        injected_additional_context_keys: None,
        priority: 1,
        additional_speed_tiers: Vec::new(),
        service_tiers: Vec::new(),
        default_service_tier: None,
        available_access_programs: None,
        upgrade: None,
        model_messages: Some(ModelMessages {
            instructions_template: Some(remote_instructions.into()),
            ..Default::default()
        }),
        skill_catalog_layout: None,
        defer_skill_tools: None,
        short_skill_tool_descriptions: None,
        include_skills_usage_instructions: false,
        include_plugin_usage_instructions: false,
        include_apps_usage_instructions: false,
        supports_reasoning_summary_parameter: true,
        default_reasoning_summary: ReasoningSummary::Auto,
        support_verbosity: false,
        default_verbosity: None,
        availability_nux: None,
        apply_patch_tool_type: None,
        web_search_tool_type: Default::default(),
        truncation_policy: TruncationPolicyConfig::bytes(/*limit*/ 10_000),
        supports_image_detail_original: false,
        context_window: Some(272_000),
        max_context_window: None,
        auto_compact_token_limit: None,
        comp_hash: None,
        effective_context_window_percent: 95,
        experimental_supported_tools: Vec::new(),
    };
    let mut models_response = serde_json::to_value(ModelsResponse {
        models: vec![remote_model],
    })?;
    models_response["models"][0]
        .as_object_mut()
        .expect("model should serialize as an object")
        .remove("model_messages");
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(models_response))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    let response_mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_assistant_message("msg-1", "done"),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "done"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    let mut builder = test_codex().with_auth(auth).with_config(|config| {
        config
            .features
            .enable(Feature::ApiKeyModelDiscovery)
            .expect("enable API-key model discovery");
        config.model_provider.model_catalog_url = config
            .model_provider
            .base_url
            .as_ref()
            .map(|base_url| format!("{base_url}/models").into());
        config.update_plan_enabled = true;
        config.model = Some("gpt-5.2".to_string());
    });
    let TestCodex {
        codex,
        cwd,
        config,
        thread_manager,
        home: _home,
        ..
    } = builder.build(&server).await?;

    let models_manager = thread_manager.get_models_manager();
    wait_for_model_available(&models_manager, model).await;

    let cwd_path = cwd.abs();
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, cwd_path.as_path());
    codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "hello base".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(local_requests(cwd_path.clone())),
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                summary: Some(ReasoningSummary::Auto),
                ..Default::default()
            }),
        )
        .await?;

    wait_for_event(&codex, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    core_test_support::submit_thread_settings(
        &codex,
        ThreadSettingsOverrides {
            model: Some(model.to_string()),
            ..Default::default()
        },
    )
    .await?;

    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, cwd_path.as_path());
    codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "hello remote".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(local_requests(cwd_path)),
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                summary: Some(ReasoningSummary::Auto),
                ..Default::default()
            }),
        )
        .await?;

    wait_for_event(&codex, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let base_model_info = models_manager
        .get_model_info("gpt-5.2", &config.to_models_manager_config())
        .await;
    let requests = response_mock.requests();
    assert_eq!(requests.len(), 2, "expected two model requests");
    let request = requests.last().expect("expected second model request");
    assert_eq!(
        request.instructions_text(),
        render_model_instructions(&base_model_info)
    );
    assert!(
        request
            .message_input_texts("developer")
            .iter()
            .any(|text| text.contains(remote_instructions)),
        "expected the model switch message to contain the remote instructions template"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_models_do_not_append_removed_builtin_presets() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::start().await;
    let remote_model =
        test_remote_model("remote-alpha", ModelVisibility::List, /*priority*/ 0);
    let models_mock = mount_models_once(
        &server,
        ModelsResponse {
            models: vec![remote_model.clone()],
        },
    )
    .await;

    let codex_home = TempDir::new()?;

    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let provider = ModelProviderInfo {
        base_url: Some(format!("{}/v1", server.uri())),
        ..built_in_model_providers(/* openai_base_url */ /*openai_base_url*/ None)["openai"].clone()
    };
    let manager = codex_core::test_support::models_manager_with_provider(
        codex_home.path().to_path_buf(),
        codex_core::test_support::auth_manager_from_auth(auth),
        provider,
    );

    let available = manager
        .list_models(
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;
    let remote = available
        .iter()
        .find(|model| model.model == "remote-alpha")
        .expect("remote model should be listed");
    let mut expected_remote: ModelPreset = remote_model.into();
    expected_remote.is_default = remote.is_default;
    assert_eq!(*remote, expected_remote);
    let default_model = available
        .iter()
        .find(|model| model.show_in_picker)
        .expect("default model should be set");
    assert!(default_model.is_default);
    assert_eq!(
        available.iter().filter(|model| model.is_default).count(),
        1,
        "expected a single default model"
    );
    assert_eq!(
        models_mock.requests().len(),
        1,
        "expected a single /models request"
    );
    // Keep the mock server alive until after async assertions complete.
    drop(server);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_models_merge_adds_new_high_priority_first() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::start().await;
    let remote_model = test_remote_model(
        "remote-top",
        ModelVisibility::List,
        /*priority*/ -10_000,
    );
    let models_mock = mount_models_once(
        &server,
        ModelsResponse {
            models: vec![remote_model],
        },
    )
    .await;

    let codex_home = TempDir::new()?;

    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let provider = ModelProviderInfo {
        base_url: Some(format!("{}/v1", server.uri())),
        ..built_in_model_providers(/* openai_base_url */ /*openai_base_url*/ None)["openai"].clone()
    };
    let manager = codex_core::test_support::models_manager_with_provider(
        codex_home.path().to_path_buf(),
        codex_core::test_support::auth_manager_from_auth(auth),
        provider,
    );

    let available = manager
        .list_models(
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;
    assert_eq!(
        available.first().map(|model| model.model.as_str()),
        Some("remote-top")
    );
    assert_eq!(
        models_mock.requests().len(),
        1,
        "expected a single /models request"
    );
    // Keep the mock server alive until after async assertions complete.
    drop(server);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_models_merge_replaces_overlapping_model() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::start().await;
    let slug = bundled_model_slug();
    let mut remote_model = test_remote_model(&slug, ModelVisibility::List, /*priority*/ 0);
    remote_model.display_name = "Overridden".to_string();
    remote_model.description = Some("Overridden description".to_string());
    let models_mock = mount_models_once(
        &server,
        ModelsResponse {
            models: vec![remote_model.clone()],
        },
    )
    .await;

    let codex_home = TempDir::new()?;

    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let provider = ModelProviderInfo {
        base_url: Some(format!("{}/v1", server.uri())),
        ..built_in_model_providers(/* openai_base_url */ /*openai_base_url*/ None)["openai"].clone()
    };
    let manager = codex_core::test_support::models_manager_with_provider(
        codex_home.path().to_path_buf(),
        codex_core::test_support::auth_manager_from_auth(auth),
        provider,
    );

    let available = manager
        .list_models(
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;
    let overridden = available
        .iter()
        .find(|model| model.model == slug)
        .expect("overlapping model should be listed");
    assert_eq!(overridden.display_name, remote_model.display_name);
    assert_eq!(
        overridden.description,
        remote_model
            .description
            .expect("remote model should include description")
    );
    assert_eq!(
        models_mock.requests().len(),
        1,
        "expected a single /models request"
    );
    // Keep the mock server alive until after async assertions complete.
    drop(server);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_models_merge_preserves_bundled_models_on_empty_response() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::start().await;
    let _models_mock = mount_models_once(&server, ModelsResponse { models: Vec::new() }).await;

    let codex_home = TempDir::new()?;

    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let provider = ModelProviderInfo {
        base_url: Some(format!("{}/v1", server.uri())),
        ..built_in_model_providers(/* openai_base_url */ /*openai_base_url*/ None)["openai"].clone()
    };
    let manager = codex_core::test_support::models_manager_with_provider(
        codex_home.path().to_path_buf(),
        codex_core::test_support::auth_manager_from_auth(auth),
        provider,
    );

    let available = manager
        .list_models(
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;
    let bundled_slug = bundled_model_slug();
    assert!(
        available.iter().any(|model| model.model == bundled_slug),
        "bundled models should remain available after empty remote response"
    );
    // Keep the mock server alive until after async assertions complete.
    drop(server);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_models_request_times_out_after_5s() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::start().await;
    let remote_model =
        test_remote_model("remote-timeout", ModelVisibility::List, /*priority*/ 0);
    let models_mock = mount_models_once_with_delay(
        &server,
        ModelsResponse {
            models: vec![remote_model],
        },
        Duration::from_secs(6),
    )
    .await;

    let codex_home = TempDir::new()?;

    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let provider = ModelProviderInfo {
        base_url: Some(format!("{}/v1", server.uri())),
        ..built_in_model_providers(/* openai_base_url */ /*openai_base_url*/ None)["openai"].clone()
    };
    let manager = codex_core::test_support::models_manager_with_provider(
        codex_home.path().to_path_buf(),
        codex_core::test_support::auth_manager_from_auth(auth),
        provider,
    );

    let start = Instant::now();
    let model = timeout(
        Duration::from_secs(7),
        manager.get_default_model(
            &None,
            /*allow_provider_model_fallback*/ false,
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        ),
    )
    .await;
    let elapsed = start.elapsed();
    // get_model should return a default model even when refresh times out
    let default_model = model.expect("get_model should finish and return default model");
    let expected_default = bundled_default_model_slug();
    assert!(
        default_model == expected_default,
        "get_model should return default model when refresh times out, got: {default_model}"
    );
    let _ = server
        .received_requests()
        .await
        .expect("mock server should capture requests")
        .iter()
        .map(|req| format!("{} {}", req.method, req.url.path()))
        .collect::<Vec<String>>();
    assert!(
        elapsed >= Duration::from_millis(4_500),
        "expected models call to block near the timeout; took {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(5_800),
        "expected models call to time out before the delayed response; took {elapsed:?}"
    );
    assert_eq!(
        models_mock.requests().len(),
        1,
        "expected a single /models request"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_models_hide_picker_only_models() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = MockServer::start().await;
    let remote_model = test_remote_model(
        "codex-auto-balanced",
        ModelVisibility::Hide,
        /*priority*/ 0,
    );
    let models_mock = mount_models_once(
        &server,
        ModelsResponse {
            models: vec![remote_model],
        },
    )
    .await;

    let codex_home = TempDir::new()?;

    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let provider = ModelProviderInfo {
        base_url: Some(format!("{}/v1", server.uri())),
        ..built_in_model_providers(/* openai_base_url */ /*openai_base_url*/ None)["openai"].clone()
    };
    let manager = codex_core::test_support::models_manager_with_provider(
        codex_home.path().to_path_buf(),
        codex_core::test_support::auth_manager_from_auth(auth),
        provider,
    );

    let selected = manager
        .get_default_model(
            &None,
            /*allow_provider_model_fallback*/ false,
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;
    assert_eq!(selected, bundled_default_model_slug());

    let available = manager
        .list_models(
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;
    let hidden = available
        .iter()
        .find(|model| model.model == "codex-auto-balanced")
        .expect("hidden remote model should be listed");
    assert!(!hidden.show_in_picker, "hidden models should remain hidden");
    assert_eq!(
        models_mock.requests().len(),
        1,
        "expected a single /models request"
    );
    // Keep the mock server alive until after async assertions complete.
    drop(server);

    Ok(())
}

async fn wait_for_model_available(manager: &SharedModelsManager, slug: &str) -> ModelPreset {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(model) = {
            let guard = manager
                .list_models(
                    RefreshStrategy::OnlineIfUncached,
                    codex_core::test_support::default_http_client_factory(),
                )
                .await;
            guard.iter().find(|model| model.model == slug).cloned()
        } {
            return model;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for the remote model {slug} to appear");
        }
        sleep(Duration::from_millis(25)).await;
    }
}

fn bundled_model_slug() -> String {
    let response = bundled_models_response().expect("bundled models.json should parse");
    response
        .models
        .first()
        .expect("bundled models.json should include at least one model")
        .slug
        .clone()
}

fn bundled_default_model_slug() -> String {
    codex_core::test_support::all_model_presets()
        .iter()
        .find(|preset| preset.is_default)
        .expect("bundled models should include a default")
        .model
        .clone()
}

fn test_remote_model(slug: &str, visibility: ModelVisibility, priority: i32) -> ModelInfo {
    test_remote_model_with_policy(
        slug,
        visibility,
        priority,
        TruncationPolicyConfig::bytes(/*limit*/ 10_000),
    )
}

fn test_remote_model_with_policy(
    slug: &str,
    visibility: ModelVisibility,
    priority: i32,
    truncation_policy: TruncationPolicyConfig,
) -> ModelInfo {
    ModelInfo {
        slug: slug.to_string(),
        display_name: format!("{slug} display"),
        description: Some(format!("{slug} description")),
        default_reasoning_level: Some(ReasoningEffort::Medium),
        supported_reasoning_levels: vec![ReasoningEffortPreset {
            effort: ReasoningEffort::Medium,
            description: ReasoningEffort::Medium.to_string(),
        }],
        shell_type: ConfigShellToolType::UnifiedExec,
        visibility,
        supported_in_api: true,
        input_modalities: default_input_modalities(),
        supports_search_tool: false,
        deferred_message_user_tools: false,
        defer_environment_context: false,
        supports_experimental_context: false,
        use_responses_lite: false,
        supports_reasoning_effort_updates: false,
        guardian: None,
        node_repl_auto_review_required: false,
        node_repl_disabled: false,
        auto_review_model_override: None,
        model_specialty: None,
        tool_mode: None,
        multi_agent_version: None,
        multi_agent_reasoning_effort: None,
        multi_agent_tools_in_code_mode: None,
        code_mode_all_tools_schema: None,
        compress_skill_paths: None,
        model_etag: None,
        pathless_host_skills: None,
        injected_additional_context_keys: None,
        priority,
        additional_speed_tiers: Vec::new(),
        service_tiers: Vec::new(),
        default_service_tier: None,
        available_access_programs: None,
        upgrade: None,
        model_messages: None,
        skill_catalog_layout: None,
        defer_skill_tools: None,
        short_skill_tool_descriptions: None,
        include_skills_usage_instructions: false,
        include_plugin_usage_instructions: false,
        include_apps_usage_instructions: false,
        supports_reasoning_summary_parameter: true,
        default_reasoning_summary: ReasoningSummary::Auto,
        support_verbosity: false,
        default_verbosity: None,
        availability_nux: None,
        apply_patch_tool_type: None,
        web_search_tool_type: Default::default(),
        truncation_policy,
        supports_image_detail_original: false,
        context_window: Some(272_000),
        max_context_window: None,
        auto_compact_token_limit: None,
        comp_hash: None,
        effective_context_window_percent: 95,
        experimental_supported_tools: Vec::new(),
    }
}

#[test_case(None; "without explicit model")]
#[test_case(Some("gateway-conversation"); "with explicit model")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_model_catalog_requires_explicit_model(configured_model: Option<&str>) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(ModelsResponse::default()))
        .expect(1)
        .mount(&server)
        .await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let catalog_url = format!("{}/codex/models", server.uri());
    let model = configured_model.map(str::to_string);
    let result = test_codex()
        .with_auth(CodexAuth::from_api_key("gateway-api-key"))
        .with_config(move |config| {
            config.model = model;
            config.model_provider.model_catalog_url = Some(catalog_url.into());
            config
                .features
                .enable(Feature::ApiKeyModelDiscovery)
                .expect("enable API-key discovery");
        })
        .build_with_auto_env(&server)
        .await;
    if let Some(model) = configured_model {
        let test = result?;
        test.submit_turn("hello").await?;
        assert_eq!(response.single_request().body_json()["model"], model);
    } else {
        let error = result.err().expect("startup requires a model");
        assert_eq!(
            error.to_string(),
            "No models are available. Set `model` explicitly or check your model catalog configuration."
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_catalog_url_supplies_conversation_model_and_instructions() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = MockServer::start().await;
    let instructions = "Use the gateway's reviewed conversation instructions.";
    let mut model = codex_models_manager::model_info::model_info_from_slug("gateway-conversation");
    model.visibility = ModelVisibility::List;
    model.supported_in_api = true;
    model.support_verbosity = false;

    model
        .model_messages
        .as_mut()
        .expect("fallback instructions")
        .instructions_template = Some(instructions.into());
    let catalog = ModelsResponse {
        models: vec![model],
    };
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(&catalog))
        .expect(1)
        .mount(&server)
        .await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let catalog_url = format!("{}/codex/models", server.uri());
    let test = test_codex()
        .with_auth(CodexAuth::from_api_key("gateway-api-key"))
        .with_model("gateway-conversation")
        .with_config(move |config| {
            config.model_provider.name = "Gateway".to_string();
            config.model_provider.model_catalog_url = Some(catalog_url.into());
            config
                .features
                .enable(Feature::ApiKeyModelDiscovery)
                .expect("enable API-key discovery");
            config.model_verbosity = Some(codex_protocol::config_types::Verbosity::High);
        })
        .build_with_auto_env(&server)
        .await?;
    let received = test
        .thread_manager
        .get_models_manager()
        .raw_model_catalog(
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;
    assert_eq!(received.models, catalog.models);
    test.submit_turn("hello").await?;
    let request = response.single_request().body_json();
    assert_eq!(request["model"], "gateway-conversation");
    assert_eq!(response.single_request().instructions_text(), instructions);
    assert_eq!(request["text"].get("verbosity"), None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_catalog_refresh_preserves_tool_search_on_the_next_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = MockServer::start().await;
    let mut model = codex_models_manager::model_info::model_info_from_slug("gateway-model");
    model.visibility = ModelVisibility::List;
    model.supports_search_tool = true;

    let catalog = ModelsResponse {
        models: vec![model],
    };
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&catalog))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_response_created("first"), ev_completed("first")]),
            sse(vec![ev_response_created("second"), ev_completed("second")]),
        ],
    )
    .await;
    let catalog_url = format!("{}/codex/models", server.uri());
    let test = test_codex()
        .with_auth(CodexAuth::from_api_key("gateway-api-key"))
        .with_model("gateway-model")
        .with_config(move |config| {
            config.model_provider.model_catalog_url = Some(catalog_url.into());
            config
                .features
                .enable(Feature::ApiKeyModelDiscovery)
                .unwrap();
            config.features.enable(Feature::Collab).unwrap();
            config.features.disable(Feature::MultiAgentV2).unwrap();
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_turn("first turn").await?;
    let first_tools = responses.single_request().body_json()["tools"].clone();
    assert!(
        first_tools
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["type"] == "tool_search"),
        "the initial catalog must enable deferred tool search"
    );

    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1..)
        .mount(&server)
        .await;
    let manager = test.thread_manager.get_models_manager();
    manager
        .refresh_if_new_etag(
            EtagHint::Catalog("changed-etag".into()),
            codex_core::test_support::default_http_client_factory(),
        )
        .await;
    assert_eq!(manager.get_remote_models().await, catalog.models);

    test.submit_turn("second turn").await?;
    let requests = responses.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].body_json()["tools"], first_tools);
    assert_eq!(
        requests[1].instructions_text(),
        requests[0].instructions_text()
    );
    Ok(())
}
