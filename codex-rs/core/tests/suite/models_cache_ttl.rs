use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use core_test_support::test_codex::local_requests;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use chrono::DateTime;
use chrono::TimeZone;
use chrono::Utc;
use codex_core::config::Constrained;
use codex_login::CodexAuth;
use codex_models_manager::client_version_to_whole;
use codex_models_manager::manager::ModelCatalogSettings;
use codex_models_manager::manager::RefreshStrategy;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::config_types::Settings;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ConfigShellToolType;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelMessages;
use codex_protocol::openai_models::ModelVisibility;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use codex_protocol::openai_models::TruncationPolicyConfig;
use codex_protocol::openai_models::default_input_modalities;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InternalSessionSource;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::sse_response;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path_regex;

const ETAG: &str = "\"models-etag-ttl\"";
const CACHE_FILE: &str = "models_cache.json";
const REMOTE_MODEL: &str = "codex-test-ttl";
const VERSIONED_MODEL: &str = "codex-test-versioned";
const MISSING_VERSION_MODEL: &str = "codex-test-missing-version";
const DIFFERENT_VERSION_MODEL: &str = "codex-test-different-version";

#[test_case::test_case(true; "expired_cache")]
#[test_case::test_case(false; "disabled_cache")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_reused_reviewer_avoids_stale_catalog_lookup(with_cache: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = MockServer::start().await;
    let websocket_fallback = Mock::given(method("GET"))
        .and(path_regex(".*/responses$"))
        .respond_with(ResponseTemplate::new(426))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let bundled = codex_models_manager::bundled_models_response()?;
    let catalog = ModelsResponse {
        models: bundled
            .models
            .into_iter()
            .filter(|model| ["gpt-5.5", "codex-auto-review"].contains(&model.slug.as_str()))
            .collect(),
    };
    assert_eq!(catalog.models.len(), 2);
    let initial_models =
        responses::mount_models_once_with_etag(&server, catalog.clone(), ETAG).await;

    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model("gpt-5.5");
    builder = builder.with_config(|config| {
        config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
        config.approvals_reviewer = ApprovalsReviewer::User;
        config.model_provider.request_max_retries = Some(0);
        config.model_provider.supports_websockets = true;
    });
    if !with_cache {
        builder = builder.with_model_catalog_settings(ModelCatalogSettings::default());
    }
    let test = builder.build_with_auto_env(&server).await?;
    assert_eq!(initial_models.requests().len(), 1);
    // Complete the parent's fallback before Guardian can prewarm its own session.
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        websocket_fallback.wait_until_satisfied(),
    )
    .await?;
    if with_cache {
        rewrite_cache_timestamp(
            &test.config.codex_home.join(CACHE_FILE),
            Utc::now() - chrono::Duration::hours(1),
        )
        .await?;
    } else {
        assert!(!test.config.codex_home.join(CACHE_FILE).exists());
    }
    let repeat_models = responses::mount_models_once_with_etag(&server, catalog, ETAG).await;
    let deny = r#"{"risk_level":"high","user_authorization":"low","outcome":"deny"}"#;
    let mut sequence = Vec::new();
    for index in 1..=2 {
        let parent = format!("parent-{index}");
        let guardian = format!("guardian-{index}");
        sequence.push(sse(vec![
            ev_response_created(&parent),
            ev_function_call(
                &format!("call-{index}"),
                "exec_command",
                r#"{"cmd":"true","sandbox_permissions":"require_escalated","justification":"Check an action before running it."}"#,
            ),
            ev_completed(&parent),
        ]));
        sequence.push(sse(vec![
            ev_response_created(&guardian),
            ev_assistant_message(&guardian, deny),
            ev_completed(&guardian),
        ]));
    }
    sequence.push(sse(vec![
        ev_response_created("parent-done"),
        ev_assistant_message("parent-done", "finished"),
        ev_completed("parent-done"),
    ]));
    let response_mock = mount_sse_sequence(&server, sequence).await;
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "Review both shell requests.".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
                ..Default::default()
            }),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = response_mock.requests();
    assert_eq!(
        requests.len(),
        5,
        "both reviews and the parent turn must finish"
    );
    let guardian_requests = requests
        .iter()
        .filter(|request| {
            request.body_json()["client_metadata"]["x-openai-subagent"].as_str() == Some("guardian")
        })
        .collect::<Vec<_>>();
    assert_eq!(guardian_requests.len(), 2);
    for request in &guardian_requests {
        assert_eq!(
            request.body_json()["model"].as_str(),
            Some("codex-auto-review")
        );
    }
    let guardian_thread = guardian_requests[0].body_json()["client_metadata"]["thread_id"]
        .as_str()
        .expect("Guardian reviewer thread id")
        .to_string();
    assert_eq!(
        guardian_requests[1].body_json()["client_metadata"]["thread_id"].as_str(),
        Some(guardian_thread.as_str()),
        "the second approval must reuse the Guardian reviewer"
    );

    // Parallel reviewers inherit HTTP fallback as well as Guardian's retry overrides.
    let fork_reviewer = || async {
        let mut config = test.config.clone();
        config.model_provider.request_max_retries = Some(1);
        config.model_provider.stream_max_retries = Some(1);
        config.model_provider.supports_websockets = false;
        test.thread_manager
            .fork_internal_session(
                test.session_configured.session_id.into(),
                StartThreadOptions {
                    session_source: Some(SessionSource::Internal(InternalSessionSource::Guardian)),
                    ..StartThreadOptions::new(config)
                },
                Vec::new(),
            )
            .await
    };
    let (first, second) = tokio::try_join!(fork_reviewer(), fork_reviewer())?;
    assert_ne!(first.thread_id, second.thread_id);
    assert_eq!(repeat_models.requests().len(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_etag_mismatch_refreshes_the_catalog_before_turn_completion() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = MockServer::start().await;
    let mut model = test_remote_model(REMOTE_MODEL, /*priority*/ 1);
    model.model_etag = Some("old".into());
    let initial = responses::mount_models_once(
        &server,
        ModelsResponse {
            models: vec![model.clone()],
        },
    )
    .await;
    let test = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model(REMOTE_MODEL)
        .build_with_auto_env(&server)
        .await?;
    assert_eq!(initial.requests().len(), 1);

    let manager = test.thread_manager.get_models_manager();
    model.model_etag = Some("new".into());
    let refreshed = responses::mount_models_once(
        &server,
        ModelsResponse {
            models: vec![model.clone()],
        },
    )
    .await;
    let response = sse(vec![
        ev_response_created("resp-1"),
        ev_assistant_message("msg-1", "done"),
        ev_completed("resp-1"),
    ]);
    responses::mount_response_once(
        &server,
        sse_response(response).insert_header("X-Model-Etag", "new"),
    )
    .await;

    test.submit_text_turn("hi").await?;
    assert_eq!(refreshed.requests().len(), 1);
    assert_eq!(
        manager.refreshed_model_catalog().as_deref(),
        Some([model].as_slice())
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renews_cache_ttl_on_matching_models_etag() -> Result<()> {
    let server = MockServer::start().await;

    let remote_model = test_remote_model(REMOTE_MODEL, /*priority*/ 1);
    let models_mock = responses::mount_models_once_with_etag(
        &server,
        ModelsResponse {
            models: vec![remote_model.clone()],
        },
        ETAG,
    )
    .await;

    let mut builder = test_codex().with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    builder = builder.with_config(|config| {
        config.model = Some("gpt-5.2".to_string());
        config.model_provider.request_max_retries = Some(0);
        config.model_provider.stream_max_retries = Some(1);
    });

    let test = builder.build(&server).await?;
    let codex = Arc::clone(&test.codex);
    let config = test.config.clone();

    // Populate cache via initial refresh.
    let models_manager = test.thread_manager.get_models_manager();
    let _ = models_manager
        .list_models(
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;

    let cache_path = config.codex_home.join(CACHE_FILE);
    let stale_time = Utc.timestamp_opt(0, 0).single().expect("valid epoch");
    rewrite_cache_timestamp(&cache_path, stale_time).await?;

    // Trigger responses with matching ETag, which should renew the cache TTL without another /models.
    let response_body = sse(vec![
        ev_response_created("resp-1"),
        ev_assistant_message("msg-1", "done"),
        ev_completed("resp-1"),
    ]);
    let _responses_mock = responses::mount_response_once(
        &server,
        sse_response(response_body).insert_header("X-Models-Etag", ETAG),
    )
    .await;
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, test.cwd_path());

    codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "hi".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(local_requests(test.config.cwd.clone())),
                approval_policy: Some(codex_protocol::protocol::AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                collaboration_mode: Some(CollaborationMode {
                    mode: ModeKind::Default,
                    settings: Settings {
                        model: test.session_configured.model.clone(),
                        reasoning_effort: None,
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            }),
        )
        .await?;

    let _ = wait_for_event(&codex, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let refreshed_cache = read_cache(&cache_path).await?;
    assert!(
        refreshed_cache.fetched_at > stale_time,
        "cache TTL should be renewed"
    );
    assert_eq!(
        models_mock.requests().len(),
        1,
        "/models should not refetch on matching etag"
    );

    // Cached models remain usable offline.
    let offline_models = test
        .thread_manager
        .list_models(
            RefreshStrategy::Offline,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;
    assert!(
        offline_models
            .iter()
            .any(|preset| preset.model == REMOTE_MODEL),
        "offline listing should use renewed cache"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matching_models_etag_does_not_rewrite_recent_cache() -> Result<()> {
    let server = MockServer::start().await;
    let models_mock = responses::mount_models_once_with_etag(
        &server,
        ModelsResponse {
            models: vec![test_remote_model(REMOTE_MODEL, /*priority*/ 1)],
        },
        ETAG,
    )
    .await;

    let mut builder = test_codex().with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    builder = builder.with_config(|config| {
        config.model = Some("gpt-5.2".to_string());
        config.model_provider.request_max_retries = Some(0);
        config.model_provider.stream_max_retries = Some(1);
    });
    let test = builder.build_with_auto_env(&server).await?;

    let models_manager = test.thread_manager.get_models_manager();
    let _ = models_manager
        .list_models(
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;

    let cache_path = test.config.codex_home.join(CACHE_FILE);
    rewrite_cache_timestamp(&cache_path, Utc::now() - chrono::Duration::seconds(60)).await?;
    let original_contents = tokio::fs::read(&cache_path).await?;
    let original_modified = tokio::fs::metadata(&cache_path).await?.modified()?;

    let response_body = sse(vec![
        ev_response_created("resp-1"),
        ev_assistant_message("msg-1", "done"),
        ev_completed("resp-1"),
    ]);
    let _responses_mock = responses::mount_response_once(
        &server,
        sse_response(response_body).insert_header("X-Models-Etag", ETAG),
    )
    .await;

    test.submit_turn("hi").await?;

    assert_eq!(tokio::fs::read(&cache_path).await?, original_contents);
    assert_eq!(
        tokio::fs::metadata(&cache_path).await?.modified()?,
        original_modified
    );
    assert_eq!(
        models_mock.requests().len(),
        1,
        "/models should not refetch on matching etag"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matching_models_etag_renews_cache_after_half_its_lifetime() -> Result<()> {
    let server = MockServer::start().await;
    let models_mock = responses::mount_models_once_with_etag(
        &server,
        ModelsResponse {
            models: vec![test_remote_model(REMOTE_MODEL, /*priority*/ 1)],
        },
        ETAG,
    )
    .await;

    let mut builder = test_codex().with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    builder = builder.with_config(|config| {
        config.model = Some("gpt-5.2".to_string());
        config.model_provider.request_max_retries = Some(0);
        config.model_provider.stream_max_retries = Some(1);
    });
    let test = builder.build_with_auto_env(&server).await?;

    let models_manager = test.thread_manager.get_models_manager();
    let _ = models_manager
        .list_models(
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;

    let cache_path = test.config.codex_home.join(CACHE_FILE);
    let fetched_at = Utc::now() - chrono::Duration::seconds(180);
    rewrite_cache_timestamp(&cache_path, fetched_at).await?;

    let response_body = sse(vec![
        ev_response_created("resp-1"),
        ev_assistant_message("msg-1", "done"),
        ev_completed("resp-1"),
    ]);
    let _responses_mock = responses::mount_response_once(
        &server,
        sse_response(response_body).insert_header("X-Models-Etag", ETAG),
    )
    .await;

    test.submit_turn("hi").await?;

    assert!(read_cache(&cache_path).await?.fetched_at > fetched_at);
    assert_eq!(
        models_mock.requests().len(),
        1,
        "/models should not refetch on matching etag"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uses_cache_when_version_matches() -> Result<()> {
    let server = MockServer::start().await;
    let cached_model = test_remote_model(VERSIONED_MODEL, /*priority*/ 1);
    let response = responses::mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let models_mock = responses::mount_models_once(
        &server,
        ModelsResponse {
            models: vec![test_remote_model("remote", /*priority*/ 2)],
        },
    )
    .await;

    let mut builder = test_codex().with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    let identity = codex_model_provider::test_support::models_cache_entry(
        &codex_model_provider_info::ModelProviderInfo::create_openai_provider(Some(format!(
            "{}/v1",
            server.uri()
        ))),
        Some(&CodexAuth::create_dummy_chatgpt_auth_for_testing()),
        Vec::new(),
    )
    .identity;
    builder = builder
        .with_pre_build_hook(move |home| {
            let mut cache = serde_json::to_value(ModelsCache {
                identity,
                fetched_at: Utc::now(),
                etag: None,
                client_version: Some(client_version_to_whole()),
                models: vec![cached_model],
            })
            .expect("serialize cache");
            let cached_model = cache["models"][0]
                .as_object_mut()
                .expect("cached model should serialize as an object");
            cached_model.remove("model_messages");
            cached_model.insert("base_instructions".to_string(), json!("base instructions"));
            std::fs::write(
                home.join(CACHE_FILE),
                serde_json::to_vec_pretty(&cache).expect("serialize legacy cache"),
            )
            .expect("write legacy cache");
        })
        .with_config(|config| {
            config.model = Some(VERSIONED_MODEL.to_string());
            config.model_provider.request_max_retries = Some(0);
        });

    let test = builder.build_with_auto_env(&server).await?;
    let models_manager = test.thread_manager.get_models_manager();
    let models = models_manager
        .list_models(
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;

    assert!(
        models.iter().any(|preset| preset.model == VERSIONED_MODEL),
        "expected cached model"
    );
    assert_eq!(
        models_mock.requests().len(),
        0,
        "/models should not be called when cache version matches"
    );
    test.submit_turn("use cached model").await?;
    assert_eq!(
        response.single_request().instructions_text(),
        "base instructions"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refreshes_when_cache_version_missing() -> Result<()> {
    let server = MockServer::start().await;
    let cached_model = test_remote_model(MISSING_VERSION_MODEL, /*priority*/ 1);
    let models_mock = responses::mount_models_once(
        &server,
        ModelsResponse {
            models: vec![test_remote_model("remote-missing", /*priority*/ 2)],
        },
    )
    .await;

    let mut builder = test_codex().with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    let identity = codex_model_provider::test_support::models_cache_entry(
        &codex_model_provider_info::ModelProviderInfo::create_openai_provider(Some(format!(
            "{}/v1",
            server.uri()
        ))),
        Some(&CodexAuth::create_dummy_chatgpt_auth_for_testing()),
        Vec::new(),
    )
    .identity;
    builder = builder
        .with_pre_build_hook(move |home| {
            let cache = ModelsCache {
                identity,
                fetched_at: Utc::now(),
                etag: None,
                client_version: None,
                models: vec![cached_model],
            };
            let cache_path = home.join(CACHE_FILE);
            write_cache_sync(&cache_path, &cache).expect("write cache");
        })
        .with_config(|config| {
            config.model_provider.request_max_retries = Some(0);
        });

    let test = builder.build(&server).await?;
    let models_manager = test.thread_manager.get_models_manager();
    let models = models_manager
        .list_models(
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;

    assert!(
        models.iter().any(|preset| preset.model == "remote-missing"),
        "expected refreshed models"
    );
    assert_eq!(
        models_mock.requests().len(),
        1,
        "/models should be called when cache version is missing"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refreshes_when_cache_version_differs() -> Result<()> {
    let server = MockServer::start().await;
    let cached_model = test_remote_model(DIFFERENT_VERSION_MODEL, /*priority*/ 1);
    let models_response = ModelsResponse {
        models: vec![test_remote_model("remote-different", /*priority*/ 2)],
    };
    let mut models_mocks = Vec::new();
    for _ in 0..3 {
        models_mocks.push(responses::mount_models_once(&server, models_response.clone()).await);
    }

    let mut builder = test_codex().with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    let identity = codex_model_provider::test_support::models_cache_entry(
        &codex_model_provider_info::ModelProviderInfo::create_openai_provider(Some(format!(
            "{}/v1",
            server.uri()
        ))),
        Some(&CodexAuth::create_dummy_chatgpt_auth_for_testing()),
        Vec::new(),
    )
    .identity;
    builder = builder
        .with_pre_build_hook(move |home| {
            let client_version = client_version_to_whole();
            let cache = ModelsCache {
                identity,
                fetched_at: Utc::now(),
                etag: None,
                client_version: Some(format!("{client_version}-diff")),
                models: vec![cached_model],
            };
            let cache_path = home.join(CACHE_FILE);
            write_cache_sync(&cache_path, &cache).expect("write cache");
        })
        .with_config(|config| {
            config.model_provider.request_max_retries = Some(0);
        });

    let test = builder.build(&server).await?;
    let models_manager = test.thread_manager.get_models_manager();
    let models = models_manager
        .list_models(
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;

    assert!(
        models
            .iter()
            .any(|preset| preset.model == "remote-different"),
        "expected refreshed models"
    );
    let models_request_count: usize = models_mocks.iter().map(|mock| mock.requests().len()).sum();
    assert!(
        models_request_count >= 1,
        "/models should be called when cache version differs"
    );

    Ok(())
}

async fn rewrite_cache_timestamp(path: &Path, fetched_at: DateTime<Utc>) -> Result<()> {
    let mut cache = read_cache(path).await?;
    cache.fetched_at = fetched_at;
    write_cache(path, &cache).await?;
    Ok(())
}

async fn read_cache(path: &Path) -> Result<ModelsCache> {
    let contents = tokio::fs::read(path).await?;
    let cache = serde_json::from_slice(&contents)?;
    Ok(cache)
}

async fn write_cache(path: &Path, cache: &ModelsCache) -> Result<()> {
    let contents = serde_json::to_vec_pretty(cache)?;
    tokio::fs::write(path, contents).await?;
    Ok(())
}

fn write_cache_sync(path: &Path, cache: &ModelsCache) -> Result<()> {
    let contents = serde_json::to_vec_pretty(cache)?;
    std::fs::write(path, contents)?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModelsCache {
    #[serde(default)]
    identity: Option<String>,
    fetched_at: DateTime<Utc>,
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    client_version: Option<String>,
    models: Vec<ModelInfo>,
}

fn test_remote_model(slug: &str, priority: i32) -> ModelInfo {
    ModelInfo {
        slug: slug.to_string(),
        display_name: "Remote Test".to_string(),
        description: Some("remote model".to_string()),
        default_reasoning_level: Some(ReasoningEffort::Medium),
        supported_reasoning_levels: vec![
            ReasoningEffortPreset {
                effort: ReasoningEffort::Low,
                description: "low".to_string(),
            },
            ReasoningEffortPreset {
                effort: ReasoningEffort::Medium,
                description: "medium".to_string(),
            },
        ],
        shell_type: ConfigShellToolType::UnifiedExec,
        visibility: ModelVisibility::List,
        supported_in_api: true,
        priority,
        additional_speed_tiers: Vec::new(),
        service_tiers: Vec::new(),
        default_service_tier: None,
        available_access_programs: None,
        upgrade: None,
        model_messages: Some(ModelMessages {
            apps: None,
            plugins: None,
            async_compaction: None,
            content_filter_guidance: None,
            persistent_instructions: None,
            persistent_turn_budget: None,
            persistent_cost_budget: None,
            tools: None,
            instructions_template: Some("base instructions".into()),
            approvals: None,
            collaboration_modes: None,
            auto_review: None,
            permissions: None,
            multi_agent: None,
            token_budget: None,
            confirmation_policies: None,
            guardian_v2: None,
            intelligent_ui_instructions: None,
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
    }
}
