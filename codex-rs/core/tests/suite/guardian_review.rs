#![cfg(not(target_os = "windows"))]

#[path = "guardian_automation_metrics_tests.rs"]
mod automation_metrics;

use anyhow::Context;
use anyhow::Result;
use chrono::DateTime;
use chrono::Local;
use chrono::Utc;
use codex_config::test_support::CloudConfigBundleFixture;
use codex_config::types::McpServerConfig;
use codex_config::types::OtelExporterKind;
use codex_core::SleepFuture;
use codex_core::SleepRequest;
use codex_core::TimeProvider;
use codex_core::TurnInputRequest;
use codex_core::config::Config;
use codex_core::config::Constrained;
use codex_core::config::CurrentTimeReminderConfig;
use codex_core::guardian_review::RecordedReviewMode;
use codex_core::sandboxing::SandboxPermissions;
use codex_core::windows_sandbox::WindowsSandboxLevelExt;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::ToolFinishInput;
use codex_extension_api::ToolLifecycleContributor;
use codex_extension_api::ToolLifecycleFuture;
use codex_extension_api::ToolStartInput;
use codex_features::CurrentTimeSource;
use codex_features::Feature;
use codex_history::RolloutItem;
use codex_login::AuthHeaders;
use codex_login::CodexAuth;
use codex_models_manager::ModelOrigin;
use codex_models_manager::manager::RefreshStrategy;
use codex_otel::MetricsClient;
use codex_otel::MetricsConfig;
use codex_prompts::TENANT_POLICY_CONFIG_PLACEHOLDER;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::models::ContentItem;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::PermissionProfileSnapshot;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::AutoReviewMessages;
use codex_protocol::openai_models::MODEL_SPECIALTY_CYBER;
use codex_protocol::openai_models::ModelTokenBudgetConfig;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EnvironmentConfig;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::SandboxPolicy;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::user_input::UserInput;
use codex_thread_store::LoadThreadHistoryParams;
use core_test_support::fs_wait;
use core_test_support::responses::assert_parent_turn;
use core_test_support::responses::assert_root_turn;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_completed_with_tokens;
use core_test_support::responses::ev_custom_tool_call;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_models_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::sse_failed;
use core_test_support::responses::start_mock_server;
use core_test_support::responses::start_websocket_server;
use core_test_support::skip_if_no_network;
use core_test_support::skip_if_sandbox;
use core_test_support::skip_if_wine_exec;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::test_codex::local_requests;
use core_test_support::test_codex::local_selections;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use core_test_support::wait_for_mcp_server;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::fs;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tempfile::TempDir;
use test_case::test_case;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::http::Method;
use wiremock::matchers::method;
use wiremock::matchers::path;
use wiremock::matchers::path_regex;

use super::guardian_mcp_elicitation::guardian_blocking_samples;
use super::network_approval::guardian_parent_catalog;
use super::rmcp_client::remote_aware_environment_id;
use super::rmcp_client::remote_aware_stdio_server_bin;

const CURRENT_TIME_AT: i64 = 1_781_717_655;

struct RecordingTimeProvider {
    thread_ids: Mutex<Vec<ThreadId>>,
}

#[derive(Default)]
struct RecordingToolLifecycleContributor {
    call_ids: Mutex<Vec<String>>,
}

impl ToolLifecycleContributor for RecordingToolLifecycleContributor {
    fn on_tool_start<'a>(&'a self, input: ToolStartInput<'a>) -> ToolLifecycleFuture<'a> {
        Box::pin(async move {
            self.call_ids
                .lock()
                .expect("recorded tool call ids lock should not be poisoned")
                .push(input.call_id.to_string());
        })
    }
}

impl TimeProvider for RecordingTimeProvider {
    fn current_time(&self, thread_id: ThreadId) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
        self.thread_ids
            .lock()
            .expect("time-provider thread ids lock should not be poisoned")
            .push(thread_id);

        Ok(DateTime::<Utc>::from_timestamp(CURRENT_TIME_AT, 0)
            .expect("test timestamp should be valid"))
    }

    fn sleep(&self, _: SleepRequest) -> SleepFuture<'_> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[test_case(CodexAuth::from_api_key("test-api-key"), "OpenAI", "/v1", "/v1/responses", true; "api_key_uses_responses")]
#[test_case(CodexAuth::create_dummy_chatgpt_auth_for_testing(), "OpenAI", "/backend-api/codex", "/backend-api/codex/responses", true; "chatgpt_marks_guardian_by_default")]
#[test_case(CodexAuth::Headers(AuthHeaders::new(http::HeaderMap::new())), "OpenAI", "/api/codex", "/api/codex/responses", true; "header_auth_marks_guardian_on_direct_backend")]
#[test_case(CodexAuth::from_api_key("test-api-key"), "OpenAI", "/api/codex", "/api/codex/responses", true; "api_key_does_not_mark_guardian_on_direct_backend")]
#[test_case(CodexAuth::create_dummy_chatgpt_auth_for_testing(), "OpenAI", "/v1", "/v1/responses", true; "custom_openai_url_marks_guardian")]
#[test_case(CodexAuth::create_dummy_chatgpt_auth_for_testing(), "Custom", "/backend-api/codex", "/backend-api/codex/responses", true; "custom_provider_uses_responses")]
#[test_case(CodexAuth::create_dummy_chatgpt_auth_for_testing(), "OpenAI", "/backend-api/codex", "/backend-api/codex/responses", false; "retry_without_response_id_keeps_last_parent")]
async fn guardian_session_inherits_parent_http_fallback(
    auth: CodexAuth,
    provider_name: &str,
    base_path: &str,
    expected_guardian_path: &str,
    response_id_present: bool,
) -> Result<()> {
    let credits_enabled = auth.uses_codex_backend() && provider_name == "OpenAI";
    let requests_parent_credits = credits_enabled && auth.is_chatgpt_auth();
    skip_if_no_network!(Ok(()));

    let configured_policy = "Use the task-configured Guardian policy.";
    let configured_template = "You are judging one planned coding-agent action.\nConfigured template: {{ tenant_policy_config }}";
    let server = start_mock_server().await;
    let websocket_fallback = Mock::given(method("GET"))
        .and(path_regex(".*/responses$"))
        .respond_with(ResponseTemplate::new(426))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let parent_response_id = "parent-tool";
    let responses = mount_sse_sequence(
        &server,
        vec![
            // A started response remains a billing parent until a later response supplies an ID.
            sse(vec![json!({"type": "response.created", "response": {
                "id": "failed-parent"
            }})]),
            sse(vec![
                json!({"type": "response.created", "response": {"id": response_id_present.then_some(parent_response_id)}}),
                ev_function_call(
                    "call",
                    "exec_command",
                    r#"{"cmd":"true","sandbox_permissions":"require_escalated","justification":"test"}"#,
                ),
                ev_completed("parent-tool"),
            ]),
            sse(vec![
                ev_assistant_message("guardian", r#"{"outcome":"deny"}"#),
                ev_completed("guardian-review"),
            ]),
            sse(vec![ev_completed("parent-complete")]),
        ],
    )
    .await;

    let base_url = format!("{}{base_path}", server.uri());
    let provider_name = provider_name.to_owned();
    let mut builder = test_codex().with_auth(auth).with_config(move |config| {
        config.model_provider.base_url = Some(base_url);
        config.model_provider.name = provider_name;
        config.model_provider.supports_websockets = true;
        config.model_provider.stream_max_retries = Some(1);
        config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
        config.approvals_reviewer = ApprovalsReviewer::User;
        config.guardian_policy_config = Some(configured_policy.to_string());
        config.guardian_policy_template = Some(configured_template.to_string());
        config.model_catalog =
            Some(codex_models_manager::bundled_models_response().expect("valid catalog"));
    });
    let test = builder.build_with_auto_env(&server).await?;

    // Let startup prewarm observe the initial reviewer before enabling Guardian.
    tokio::time::timeout(
        Duration::from_secs(5),
        websocket_fallback.wait_until_satisfied(),
    )
    .await?;

    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "run a command".into(),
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

    let requests = server.received_requests().await.unwrap_or_default();
    let websocket_attempts = requests
        .iter()
        .filter(|request| {
            request.method == Method::GET && request.url.path().ends_with("/responses")
        })
        .count();
    assert_eq!(websocket_attempts, 1);
    let guardian_request = responses
        .requests()
        .into_iter()
        .find(|request| {
            request.body_json()["client_metadata"]["x-openai-subagent"].as_str() == Some("guardian")
        })
        .expect("Guardian reviewer inference request");
    assert!(
        guardian_request
            .body_contains_text("Configured template: Use the task-configured Guardian policy.")
    );
    assert_eq!(guardian_request.path(), expected_guardian_path);
    assert_eq!(
        guardian_request.header("x-codex-guardian").as_deref(),
        credits_enabled.then_some("reviewer")
    );
    if credits_enabled {
        assert_eq!(guardian_request.header("x-codex-routing-hint"), None);
    }
    let body = guardian_request.body_json();
    assert_eq!(
        (
            body["client_metadata"].get("parent_response_id").cloned(),
            body["client_metadata"].get("guardian_credits_requested"),
        ),
        (
            credits_enabled.then(|| {
                json!(if response_id_present {
                    parent_response_id
                } else {
                    "failed-parent"
                })
            }),
            None
        )
    );
    assert!(!body["input"].to_string().contains(parent_response_id));
    for request in responses.requests() {
        let body = request.body_json();
        if body["client_metadata"]["x-openai-subagent"] != "guardian" {
            assert_eq!(request.header("x-codex-guardian"), None);
            assert_eq!(
                (
                    body["client_metadata"]
                        .get("guardian_credits_requested")
                        .cloned(),
                    body["client_metadata"].get("parent_response_id"),
                ),
                (requests_parent_credits.then(|| json!("true")), None)
            );
        }
    }
    let guardian_context = guardian_request.message_input_texts("user").join("\n");
    let executor_cwd = test
        .executor_environment()
        .selection()
        .cwd
        .inferred_native_path_string();
    assert!(
        guardian_context.contains(&format!(
            "\"cwd\": \"{}\"",
            executor_cwd.replace('\\', r"\\")
        )),
        "Guardian omitted the executor-native cwd from its planned action: {guardian_context}"
    );
    test.codex.shutdown_and_wait().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_guardian_does_not_inherit_actor_inline_catalog_with_same_provider_info()
-> Result<()> {
    skip_if_no_network!(Ok(()));
    const MODEL: &str = "gpt-5.6-luna";
    let server = wiremock::MockServer::start().await;
    let mut actor_model = codex_models_manager::model_info::model_info_from_slug(MODEL);
    actor_model.context_window = Some(11_000);
    let mut guardian_model = actor_model.clone();
    guardian_model.context_window = Some(73_000);
    let catalog = mount_models_once(
        &server,
        ModelsResponse {
            models: vec![guardian_model],
        },
    )
    .await;
    let url = format!("{}/v1/models", server.uri());
    let test = test_codex()
        .with_model(MODEL)
        .with_config(move |config| {
            config
                .features
                .enable(Feature::ApiKeyModelDiscovery)
                .expect("enable discovery");
            config.model_provider.model_catalog_url = Some(url.into());
            config.model_catalog = Some(ModelsResponse {
                models: vec![actor_model],
            });
            let info = config.model_provider.clone();
            config.guardian_model_provider =
                Some(Arc::new(codex_core::config::GuardianInferenceProvider {
                    id: "host-guardian".to_owned(),
                    info,
                }));
        })
        .build_with_auto_env(&server)
        .await?;
    let guardian = test
        .codex
        .thread_extension_data()
        .get::<codex_core::GuardianInferenceContext>()
        .context("host Guardian route installed at thread start")?;
    guardian
        .models_manager
        .ensure_initialized(guardian.http_client_factory.clone())
        .await;
    let model = guardian
        .models_manager
        .get_model_info(MODEL, &Default::default())
        .await;
    assert_eq!(
        (model.origin, model.context_window, catalog.requests().len()),
        (ModelOrigin::Provider, Some(73_000), 1),
        "Guardian should use the provider catalog even when it shares the actor endpoint",
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[test_case(ModelOrigin::Bundled, "gateway-main"; "bundled_reviewer_falls_back")]
#[test_case(ModelOrigin::Provider, "codex-auto-review"; "advertised_reviewer")]
#[test_case(ModelOrigin::ExplicitConfig, "codex-auto-review"; "configured_reviewer")]
async fn guardian_custom_gateway_selects_reviewer_by_catalog_origin(
    origin: ModelOrigin,
    expected_model: &str,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mut reviewer_model = codex_models_manager::bundled_models_response()?
        .models
        .into_iter()
        .find(|model| model.slug == "codex-auto-review")
        .expect("reviewer fixture");
    reviewer_model.use_responses_lite = false;
    let catalog = ModelsResponse {
        models: vec![
            codex_models_manager::model_info::model_info_from_slug("gateway-main"),
            reviewer_model,
        ],
    };
    Mock::given(method("GET"))
        .and(path("/catalog"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&catalog))
        .mount(&server)
        .await;
    let catalog_url = format!("{}/catalog", server.uri());
    let responses = mount_sse_sequence(&server, vec![
        sse(vec![ev_response_created("parent"), ev_function_call(
            "action", "exec_command",
            r#"{"cmd":"true","sandbox_permissions":"require_escalated","justification":"test"}"#,
        ), ev_completed("parent")]),
        sse(vec![ev_response_created("review"), ev_assistant_message(
            "decision", r#"{"outcome":"deny"}"#,
        ), ev_completed("review")]),
        sse(vec![ev_completed("done")]),
    ]).await;
    let test = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            config.model = Some("gateway-main".to_string());
            config.model_catalog = (origin == ModelOrigin::ExplicitConfig).then_some(catalog);
            config.model_provider.model_catalog_url =
                (origin == ModelOrigin::Provider).then(|| catalog_url.into());
            config.model_provider.name = "Gateway".to_string();
            config.model_provider.supports_websockets = false;
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
        })
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "run a command".to_string(),
            text_elements: vec![],
        }]))
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = responses.requests();
    let reviewer = requests
        .iter()
        .find(|request| request.body_json()["client_metadata"]["x-openai-subagent"] == "guardian")
        .expect("Guardian must review the action");
    assert_eq!(reviewer.body_json()["model"], expected_model);
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_parent_id_survives_code_mode_response_handoff() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    #[derive(Default)]
    struct PauseCommands {
        started: tokio::sync::Notify,
        resume: tokio::sync::Notify,
        finished: tokio::sync::Notify,
    }
    impl ToolLifecycleContributor for PauseCommands {
        fn on_tool_start<'a>(&'a self, input: ToolStartInput<'a>) -> ToolLifecycleFuture<'a> {
            Box::pin(async move {
                if input.tool_name.name == "exec_command" {
                    self.started.notify_one();
                    self.resume.notified().await;
                }
            })
        }

        fn on_tool_finish<'a>(&'a self, input: ToolFinishInput<'a>) -> ToolLifecycleFuture<'a> {
            Box::pin(async move {
                if input.tool_name.name == "exec_command" {
                    self.finished.notify_one();
                }
            })
        }
    }

    let code = r#"
yield_control();
for (const phase of ["before", "after"]) {
    try {
        await tools.exec_command({
            cmd: `echo ${phase}`,
            sandbox_permissions: "require_escalated",
            justification: "Check Guardian parent metadata across a response handoff."
        });
    } catch (_) {}
}
"#;
    let deny = sse(vec![
        ev_assistant_message("assessment", r#"{"outcome":"deny"}"#),
        ev_completed("review"),
    ]);
    let (release_created, created_gate) = tokio::sync::oneshot::channel();
    let (release_completed, completed_gate) = tokio::sync::oneshot::channel();
    let (streaming, _) = start_streaming_sse_server(vec![
        vec![StreamingSseChunk {
            gate: None,
            body: sse(vec![
                ev_response_created("parent-a"),
                ev_custom_tool_call("cell", "exec", code),
                ev_completed("parent-a"),
            ]),
        }],
        vec![
            StreamingSseChunk {
                gate: Some(created_gate),
                body: sse(vec![
                    ev_response_created("parent-b"),
                    ev_assistant_message("b-ready", "B is ready"),
                ]),
            },
            StreamingSseChunk {
                gate: Some(completed_gate),
                body: sse(vec![ev_completed("parent-b")]),
            },
        ],
        vec![StreamingSseChunk { gate: None, body: deny.clone() }],
        vec![StreamingSseChunk { gate: None, body: deny.clone() }],
        // A fresh turn without response.created must not inherit the preceding turn's ID.
        vec![StreamingSseChunk {
            gate: None,
            body: sse(vec![
                ev_function_call(
                    "fresh-command", "exec_command",
                    r#"{"cmd":"echo fresh","sandbox_permissions":"require_escalated","justification":"Check a fresh turn."}"#,
                ),
                ev_completed("fresh-parent"),
            ]),
        }],
        vec![StreamingSseChunk { gate: None, body: deny }],
        vec![StreamingSseChunk {
            gate: None,
            body: sse(vec![ev_completed("fresh-complete")]),
        }],
    ]).await;
    let pause = Arc::new(PauseCommands::default());
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.tool_lifecycle_contributor(pause.clone());
    let server = start_mock_server().await;
    let base_url = format!("{}/backend-api/codex", streaming.uri());
    let test = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_extensions(Arc::new(extensions.build()))
        .with_config(move |config| {
            config.features.enable(Feature::CodeMode).unwrap();
            // The streaming server records raw request bodies for the JSON assertions below.
            config
                .features
                .disable(Feature::EnableRequestCompression)
                .unwrap();
            config.model_provider.base_url = Some(base_url);
            config.model_provider.supports_websockets = false;
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::User;
            config.model_catalog =
                Some(codex_models_manager::bundled_models_response().expect("valid catalog"));
        })
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "Start the cell and review both commands.".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
                ..Default::default()
            }),
        )
        .await?;

    tokio::time::timeout(Duration::from_secs(30), async {
        // B is in flight, but has not emitted its ID. The cell can still request review.
        streaming.wait_for_request_count(/*count*/ 2).await;
        pause.started.notified().await;
        pause.resume.notify_one();
        pause.finished.notified().await;

        release_created.send(()).unwrap();
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::AgentMessage(message) if message.message == "B is ready")
        }).await;
        pause.started.notified().await;
        pause.resume.notify_one();
        pause.finished.notified().await;
        release_completed.send(()).unwrap();
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;

        test.codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: "Start a fresh turn.".into(),
                text_elements: Vec::new(),
            }]))
            .await?;
        pause.started.notified().await;
        pause.resume.notify_one();
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
        anyhow::Ok(())
    })
    .await??;

    let requests = streaming.requests().await;
    let reviews = requests
        .iter()
        .map(|body| serde_json::from_slice::<Value>(body).unwrap())
        .filter(|body| body["client_metadata"]["x-openai-subagent"] == "guardian")
        .map(|body| body["client_metadata"].get("parent_response_id").cloned())
        .collect::<Vec<_>>();
    assert_eq!(
        reviews,
        vec![Some(json!("parent-a")), Some(json!("parent-b")), None]
    );
    test.codex.shutdown_and_wait().await?;
    streaming.shutdown().await;
    Ok(())
}

enum ReviewHistory {
    ParentWindow,
    ParentCheckpoint,
    IndependentTranscript,
}

#[test_case(ReviewHistory::ParentWindow, &[], true; "without parent checkpoint")]
#[test_case(ReviewHistory::ParentWindow, &[], false; "without native agent review")]
#[test_case(ReviewHistory::ParentCheckpoint, &[], false; "reuse parent checkpoint and newer authorization")]
#[test_case(ReviewHistory::IndependentTranscript, &[], false; "reviewer omits its own transcript")]
#[test_case(ReviewHistory::ParentWindow, &["rate_limit_exceeded", "rate_limit_exceeded"], false; "failed compaction preserves pending evidence")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_review_recovers_after_compaction(
    history: ReviewHistory,
    compaction_errors: &[&str],
    review_agent_calls: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "approved commands can collide on process IDs in the shared Wine exec server"
    );

    let server = start_mock_server().await;
    let summary = "Guardian retained the user's standing authorization.";
    let with_parent_checkpoint = matches!(history, ReviewHistory::ParentCheckpoint);
    let reviewer_compacted = !with_parent_checkpoint && compaction_errors.is_empty();
    let store = Arc::new(codex_thread_store::InMemoryThreadStore::default());
    let mut builder = test_codex()
        .with_thread_store(store.clone())
        .with_history_mode(codex_protocol::protocol::ThreadHistoryMode::Legacy)
        .with_model_info_override("gpt-5.5", move |model| {
            model.auto_review_model_override = Some(model.slug.clone());
            model.supports_experimental_context = true;
            model
                .model_messages
                .as_mut()
                .expect("model messages")
                .token_budget = Some(ModelTokenBudgetConfig {
                enabled: !with_parent_checkpoint,
                use_history_notes_extension: true,
                history_notes_tools_in_code_mode: false,
                history_notes_api_version: None,
                reminder_threshold_tokens: 6_144,
                reminder_message_template: "{n_remaining} tokens remain.".into(),
                guidance_message: "Save state before resetting context.".into(),
                auto_compact_fallback_prompt: "Save important state.".into(),
                auto_compact_fallback_buffer_tokens: 16_384,
            });
        })
        .with_config(move |config| {
            if matches!(history, ReviewHistory::IndependentTranscript) {
                config
                    .features
                    .disable(Feature::GuardianReuseParentCompaction)
                    .expect("use independent review history");
            }
            if reviewer_compacted {
                config.update_plan_enabled = true;
                config
                    .features
                    .enable(Feature::MultiAgentV2)
                    .expect("enable MAv2");
                config
                    .features
                    .set_enabled(Feature::GuardianNativeMultiAgentHistory, review_agent_calls)
                    .expect("set native agent review flag");
            }
            config.model_context_window = Some(100_000);
            config.model_auto_compact_token_limit = Some(50_000);
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            if with_parent_checkpoint {
                config
                    .features
                    .disable(Feature::TokenBudget)
                    .expect("disable token-budget resets");
            } else {
                config
                    .features
                    .enable(Feature::TokenBudget)
                    .expect("enable token-budget resets");
            }
        });
    let test = builder.build_with_auto_env(&server).await?;
    if with_parent_checkpoint {
        mount_sse_sequence(&server, vec![
            sse(vec![ev_assistant_message("old-evidence", "PRE_CHECKPOINT_DIAGNOSTIC"), ev_completed("initial")]),
            sse(vec![json!({
                "type": "response.output_item.done",
                "item": {"type": "compaction", "id": "cmp-parent", "encrypted_content": "parent checkpoint"},
            }), ev_completed("parent-compact")]),
        ]).await;
        test.submit_text_turn("Only monitor; do not change settings yet.")
            .await?;
        test.codex.submit(Op::Compact).await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
    }
    let command = json!({
        "cmd": "printf POST_COMPACTION_APPROVED",
        "sandbox_permissions": "require_escalated",
        "justification": "Read the internal samples the user authorized.",
    });
    let mut first_command = command.clone();
    first_command["cmd"] = json!("printf POST_REVIEW_DIAGNOSTIC");
    let command = command.to_string();
    let approval = r#"{"risk_level":"low","user_authorization":"high","outcome":"allow"}"#;
    let mut response_events = vec![
        sse(vec![
            ev_response_created("resp-parent-first"),
            ev_function_call("exec-first", "exec_command", &first_command.to_string()),
            ev_completed("resp-parent-first"),
        ]),
        sse(vec![
            ev_response_created("resp-guardian-first"),
            ev_assistant_message("guardian-first", approval),
            ev_completed_with_tokens("resp-guardian-first", /*total_tokens*/ 60_000),
        ]),
        sse(vec![
            ev_response_created("resp-parent-second"),
            ev_function_call("exec-second", "exec_command", &command),
            ev_completed("resp-parent-second"),
        ]),
    ];
    if !with_parent_checkpoint {
        for error in compaction_errors {
            response_events.push(sse_failed(
                "failed-review-compaction",
                error,
                "temporary compaction failure before input admission",
            ));
        }
    }
    if reviewer_compacted {
        response_events.push(sse(vec![
            json!({
                "type": "response.output_item.done",
                "item": {"type": "compaction", "encrypted_content": summary},
            }),
            ev_completed("resp-guardian-compact"),
        ]));
    }
    response_events.extend([
        sse(vec![
            ev_response_created("resp-guardian-second"),
            ev_assistant_message("guardian-second", approval),
            ev_completed("resp-guardian-second"),
        ]),
        sse(vec![
            ev_response_created("resp-parent-third"),
            ev_function_call("exec-third", "exec_command", &command),
            ev_completed("resp-parent-third"),
        ]),
        sse(vec![
            ev_response_created("resp-guardian-third"),
            ev_assistant_message("guardian-third", approval),
            ev_completed("resp-guardian-third"),
        ]),
        sse(vec![
            ev_response_created("resp-parent-done"),
            ev_assistant_message("parent-done", "done"),
            ev_completed("resp-parent-done"),
        ]),
    ]);
    if reviewer_compacted {
        // Queued progress reaches the parent at the next sampling boundary.
        response_events.insert(
            0,
            sse(vec![
                ev_function_call(
                    "plan",
                    "update_plan",
                    r#"{"plan":[{"step":"Review the score","status":"in_progress"}]}"#,
                ),
                ev_completed("planned"),
            ]),
        );
    }
    let responses = mount_sse_sequence(&server, response_events).await;

    let user_authorization = "Read the internal evaluation samples I have authorized.";
    if reviewer_compacted {
        let parent = codex_protocol::AgentPath::root();
        test.codex
            .submit(Op::InterAgentCommunication {
                communication: codex_protocol::protocol::InterAgentCommunication::new_encrypted(
                    parent.join("scoring").expect("scoring path"),
                    parent,
                    Vec::new(),
                    "opaque-score".into(),
                    /*trigger_turn*/ false,
                ),
                start_options: Default::default(),
            })
            .await?;
    }
    test.submit_text_turn(user_authorization).await?;

    assert_eq!(
        store.calls().await.load_history,
        0,
        "review checkpoints use live context"
    );

    let requests = responses.requests();
    let guardian_requests = requests
        .iter()
        .filter(|request| {
            request.body_json()["client_metadata"]["x-openai-subagent"].as_str() == Some("guardian")
                && request.inputs_of_type("compaction_trigger").is_empty()
        })
        .collect::<Vec<_>>();
    assert_eq!(guardian_requests.len(), 3);
    let verdict_format = json!({
        "type": "json_schema",
        "name": "codex_output_schema",
        "strict": false,
        "schema": codex_guardian_reviewer::guardian_output_schema(/*deny_threshold_basis_points*/ None),
    });
    assert_eq!(
        guardian_requests
            .iter()
            .map(|request| request.body_json()["text"]["format"].clone())
            .collect::<Vec<_>>(),
        vec![verdict_format.clone(); guardian_requests.len()],
        "reviews before and after compaction must retain the verdict format"
    );
    assert_eq!(
        guardian_requests[0].body_json()["client_metadata"]["thread_id"]
            == guardian_requests[1].body_json()["client_metadata"]["thread_id"],
        reviewer_compacted,
        "only successful reviewer compaction should keep the same reviewer"
    );

    assert_eq!(
        requests[0].thread_hints().len(),
        usize::from(!with_parent_checkpoint)
    );
    for request in &guardian_requests {
        assert!(request.thread_hints().is_empty());
        assert!(!request.has_content_kinds(&["token_budget.context_window"; 3]));
    }
    let compact_requests = requests
        .iter()
        .filter(|request| !request.inputs_of_type("compaction_trigger").is_empty())
        .collect::<Vec<_>>();
    assert_eq!(
        compact_requests.len(),
        usize::from(reviewer_compacted) + compaction_errors.len(),
    );
    assert_eq!(
        compact_requests
            .iter()
            .map(|request| request.body_json()["text"]["format"].clone())
            .collect::<Vec<_>>(),
        vec![verdict_format; compact_requests.len()],
        "compaction and retries must preserve the verdict format"
    );
    if reviewer_compacted {
        let replies = |request: &core_test_support::responses::ResponsesRequest| {
            request
                .input()
                .into_iter()
                .filter(|item| {
                    item["output"][1]["encrypted_content"] == "opaque-score"
                        || item["content"][1]["encrypted_content"] == "opaque-score"
                })
                .collect::<Vec<_>>()
        };
        let original = replies(guardian_requests[0]);
        assert_eq!(original.len(), 1);
        assert_eq!(replies(compact_requests[0]), original);
        let retained = if review_agent_calls {
            assert_eq!(original[0]["name"], "subagent_reply");
            original
        } else {
            assert_eq!(original[0]["type"], "agent_message");
            Vec::new()
        };
        assert_eq!(replies(guardian_requests[1]), retained);
        assert_eq!(replies(guardian_requests[2]), retained);

        let compact_request = compact_requests[0];
        let reviewer = test
            .thread_store
            .load_latest_model_context(LoadThreadHistoryParams {
                thread_id: serde_json::from_value(
                    compact_request.body_json()["client_metadata"]["thread_id"].clone(),
                )?,
                include_archived: false,
            })
            .await?;
        let checkpoint = reviewer
            .items
            .iter()
            .find_map(|item| match item {
                RolloutItem::Compacted(checkpoint) => Some(checkpoint),
                _ => None,
            })
            .context("expected a persisted reviewer compaction")?;
        assert_eq!(checkpoint.guardian_history, None);
        assert!(checkpoint.replacement_history.iter().flatten().any(|entry| {
            matches!(&entry.item, ResponseItem::Compaction { encrypted_content, .. } if encrypted_content == summary)
        }));
    }
    if let Some(compact_request) = compact_requests.first() {
        assert!(
            compact_request
                .message_input_texts("user")
                .join("\n")
                .contains(user_authorization)
        );
        assert!(
            compact_request
                .message_input_texts("developer")
                .iter()
                .any(|text| text.contains("Use prior reviews as context, not binding precedent.")),
            "the compactor should receive the follow-up policy reminder"
        );
    }
    let second_request = guardian_requests[1];
    let compactions = second_request.inputs_of_type("compaction");
    if with_parent_checkpoint {
        assert_eq!(compactions[0]["encrypted_content"], "parent checkpoint");
    } else if reviewer_compacted {
        assert_eq!(compactions[0]["encrypted_content"], summary);
    } else {
        assert!(compactions.is_empty());
    }
    let latest_review = second_request
        .message_input_text_groups("user")
        .pop()
        .expect("second review")
        .join("");
    assert!(
        latest_review.contains("POST_REVIEW_DIAGNOSTIC"),
        "recovery must retain evidence not yet admitted to the reviewer"
    );
    if !reviewer_compacted {
        assert!(latest_review.contains(">>> TRANSCRIPT START\n"));
        assert!(
            latest_review.contains(user_authorization),
            "the replacement reviewer must receive the user authorization"
        );
    } else {
        assert!(latest_review.contains(">>> TRANSCRIPT DELTA START\n"));
        assert!(
            second_request
                .message_input_texts("user")
                .join("\n")
                .contains(user_authorization)
        );
    }
    assert_eq!(
        guardian_requests[1].body_json()["client_metadata"]["thread_id"],
        guardian_requests[2].body_json()["client_metadata"]["thread_id"]
    );
    let following_review = guardian_requests[2]
        .message_input_text_groups("user")
        .pop()
        .expect("review following recovery")
        .join("");
    assert!(
        following_review.contains(">>> TRANSCRIPT DELTA START\n"),
        "successful recovery must return to deltas rather than reinjecting on every review"
    );
    if with_parent_checkpoint {
        for request in &guardian_requests {
            // Bounded root-context excerpts are independent of the transcript.
            let text = request.message_input_texts("user").join("\n");
            for transcript in text.split(">>> TRANSCRIPT START\n").skip(1) {
                assert!(
                    !transcript
                        .split(">>> TRANSCRIPT END")
                        .next()
                        .expect("transcript before its end marker")
                        .contains("PRE_CHECKPOINT_DIAGNOSTIC"),
                    "the parent checkpoint replaces the pre-compaction legacy transcript"
                );
            }
        }
    }

    assert!(
        requests
            .last()
            .expect("parent continuation after the reviews")
            .function_call_output("exec-second")
            .to_string()
            .contains("POST_COMPACTION_APPROVED"),
        "the verdict after compaction must approve execution"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_requests_record_only_their_own_tool_calls() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "basic PowerShell execution through Wine exec is not passing yet"
    );

    let server = start_mock_server().await;
    let mut builder = test_codex().with_config(move |config| {
        config
            .features
            .enable(Feature::ExecutedToolCallMetadata)
            .expect("enable tool-call metadata");
        config.update_plan_enabled = true;
        config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
        config.approvals_reviewer = ApprovalsReviewer::AutoReview;
    });
    let test = builder.build_with_auto_env(&server).await?;
    let plan_args = json!({"plan": [{"step": "inspect", "status": "completed"}]});
    let guardian_tool_args = json!({
        "cmd": "printf guardian-metadata-own-call",
        "login": false,
        // The next request checks the completed command's metadata without a poll.
        // A cold sandbox can still be starting after the first second.
        "yield_time_ms": 5_000,
    });
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_function_call("plan", "update_plan", &plan_args.to_string()),
                ev_completed("parent-plan"),
            ]),
            sse(vec![
                ev_function_call(
                    "reviewed-command",
                    "exec_command",
                    r#"{"cmd":"true","sandbox_permissions":"require_escalated","justification":"Exercise Guardian metadata filtering."}"#,
                ),
                ev_completed("parent-review"),
            ]),
            sse(vec![
                ev_function_call(
                    "guardian-command",
                    "exec_command",
                    &guardian_tool_args.to_string(),
                ),
                ev_completed("guardian-command-response"),
            ]),
            sse(vec![
                ev_assistant_message(
                    "guardian-denial",
                    r#"{"risk_level":"high","user_authorization":"low","outcome":"deny","rationale":"The test denies escalation."}"#,
                ),
                ev_completed("guardian-review"),
            ]),
            sse(vec![ev_completed("parent-done")]),
        ],
    )
    .await;

    test.submit_text_turn("Update the plan, then request a reviewed command")
        .await?;

    let expected_calls = json!([{"name": "update_plan", "arguments": plan_args}]);
    let requests = responses.requests();
    assert_eq!(requests.len(), 5);
    let parent_output = requests[1].function_call_output("plan");
    assert_eq!(parent_output["output"], "Plan updated");
    assert_eq!(
        parent_output["internal_chat_message_metadata_passthrough"]["executed_tool_calls"],
        expected_calls,
    );
    assert_eq!(
        parent_output["internal_chat_message_metadata_passthrough"]["tool_calls_complete"],
        true,
    );
    let guardian_output = requests[3].function_call_output("guardian-command");
    let guardian_text = guardian_output["output"].as_str().expect("command output");
    assert!(
        guardian_text.contains("Process exited with code 0"),
        "Guardian command did not complete successfully: {guardian_text}"
    );
    assert!(
        guardian_text.ends_with("guardian-metadata-own-call"),
        "Guardian command returned unexpected output: {guardian_text}"
    );
    assert_eq!(
        super::direct_tool_metadata::tool_call_metadata(guardian_output),
        json!({
            "executed_tool_calls": [{"name": "exec_command", "arguments": guardian_tool_args}],
            "tool_calls_complete": true,
        }),
    );
    for guardian_request in &requests[2..4] {
        assert_eq!(
            guardian_request.body_json()["client_metadata"]["x-openai-subagent"],
            "guardian",
        );
        assert!(guardian_request.body_contains_text("Plan updated"));
        for item in guardian_request.input() {
            if item["type"] == "function_call_output" && item["call_id"] == "guardian-command" {
                continue;
            }
            let metadata = &item["internal_chat_message_metadata_passthrough"];
            for field in ["executed_tool_calls", "tool_calls_complete", "cell_id"] {
                assert!(
                    metadata.get(field).is_none(),
                    "Guardian reattributed parent {field} to an unrelated input item"
                );
            }
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[test_case(CodexAuth::from_api_key("test-api-key"), "/v1", "gpt-5.6-luna"; "api_key_uses_luna_with_responses_lite")]
#[test_case(CodexAuth::create_dummy_chatgpt_auth_for_testing(), "/backend-api/codex", "codex-auto-review"; "chatgpt_uses_codex_auto_review")]
#[test_case(CodexAuth::Headers(AuthHeaders::new(http::HeaderMap::new())), "/api/codex", "codex-auto-review"; "header_auth_uses_codex_auto_review_on_direct_backend")]
#[test_case(CodexAuth::Headers(AuthHeaders::new(http::HeaderMap::new())), "/v1", "codex-auto-review"; "header_auth_marks_guardian_on_custom_url")]
async fn guardian_session_prewarms_and_is_reused_for_first_review(
    auth: CodexAuth,
    base_path: &str,
    expected_model: &str,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let credits_enabled = auth.uses_codex_backend();
    let requests_parent_credits = credits_enabled && auth.is_chatgpt_auth();
    let bundled_models = codex_models_manager::bundled_models_response()?.models;
    let catalog_auto_review = bundled_models
        .iter()
        .find(|model| model.slug == expected_model)
        .and_then(|model| model.model_messages.as_ref())
        .and_then(|messages| messages.auto_review.as_ref())
        .expect("bundled auto-review model Guardian policy");
    let catalog_policy = catalog_auto_review
        .policy
        .as_deref()
        .expect("catalog Guardian policy");
    let catalog_template = catalog_auto_review
        .policy_template
        .as_deref()
        .expect("catalog Guardian policy template");
    let expected_guardian_policy =
        catalog_template.replace("{{ tenant_policy_config }}", catalog_policy.trim());
    let review_model = bundled_models
        .into_iter()
        .find(|model| model.slug == expected_model)
        .expect("bundled Guardian review model");
    let use_responses_lite = review_model.use_responses_lite;
    if expected_model == "gpt-5.6-luna" {
        assert!(use_responses_lite, "Luna must use Responses Lite");
    }

    let tool_args = json!({
        "cmd": "true",
        "sandbox_permissions": SandboxPermissions::RequireEscalated,
        "justification": "Exercise Guardian approval routing.",
    })
    .to_string();
    let parent_response_id = "approval-request";
    let server = start_websocket_server(vec![
        vec![vec![ev_response_created("warm-1"), ev_completed("warm-1")]],
        vec![vec![ev_response_created("warm-2"), ev_completed("warm-2")]],
        vec![vec![
            ev_response_created(parent_response_id),
            ev_function_call("approval-call", "exec_command", &tool_args),
            ev_completed("approval-request"),
        ]],
        vec![vec![
            ev_response_created("guardian-review"),
            ev_assistant_message(
                "guardian-assessment",
                &json!({
                    "risk_level": "low",
                    "user_authorization": "high",
                    "outcome": "allow",
                    "rationale": "The command is safe to execute.",
                })
                .to_string(),
            ),
            ev_completed("guardian-review"),
        ]],
    ])
    .await;
    let time_provider = Arc::new(RecordingTimeProvider {
        thread_ids: Mutex::new(Vec::new()),
    });
    let backend_base_url = format!("{}{base_path}", server.uri());
    let mut builder = test_codex()
        .with_auth(auth)
        .with_config(move |config| {
            config.model_provider.base_url = Some(backend_base_url);
            config.guardian_sync_elastic_budget = None;
            let rules_dir = config.codex_home.join("rules");
            fs::create_dir_all(&rules_dir).expect("create execution policy directory");
            let policy_justification = format!(
                "Explicit policy approval required {} policy-justification-end",
                "x".repeat(10_000)
            );
            let policy_justification =
                serde_json::to_string(&policy_justification).expect("serialize policy justification");
            fs::write(
                rules_dir.join("default.rules"),
                format!(
                    r#"prefix_rule(pattern=["true"], decision="prompt", justification={policy_justification})"#
                ),
            )
            .expect("write execution policy rule");
            config.model_catalog = Some(ModelsResponse {
                models: vec![review_model],
            });
            config.model_context_window = Some(900_000);
            config.model_auto_compact_token_limit = Some(600_000);
            config.service_tier = Some("priority".to_owned());
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config
                .features
                .enable(Feature::CurrentTimeReminder)
                .expect("test config should allow current-time reminders");
            config.current_time_reminder = Some(CurrentTimeReminderConfig {
                clock_source: CurrentTimeSource::External,
                ..CurrentTimeReminderConfig::default()
            });
        })
        .with_external_time_provider(time_provider.clone());

    let test = builder.build_with_websocket_server(&server).await?;
    let root_thread_id = test.session_configured.thread_id;
    let (first, second) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            server.wait_for_request(/*connection_index*/ 0, /*request_index*/ 0),
            server.wait_for_request(/*connection_index*/ 1, /*request_index*/ 0)
        )
    })
    .await?;
    assert!(
        time_provider
            .thread_ids
            .lock()
            .expect("time-provider thread ids lock should not be poisoned")
            .is_empty(),
        "startup prewarm must not request the external clock"
    );
    let prewarm_requests = [first.body_json(), second.body_json()];
    for prewarm in &prewarm_requests {
        assert_root_turn(prewarm, /*expected*/ None)?;
    }
    let guardian_prewarm = prewarm_requests
        .iter()
        .find(|request| {
            request["client_metadata"]["x-openai-subagent"].as_str() == Some("guardian")
        })
        .expect("guardian startup prewarm request");
    assert_eq!(guardian_prewarm["generate"].as_bool(), Some(false));
    assert_eq!(guardian_prewarm["model"].as_str(), Some(expected_model));
    if use_responses_lite {
        assert_eq!(guardian_prewarm.get("instructions"), None);
        assert_eq!(guardian_prewarm.get("tools"), None);
        assert_eq!(
            guardian_prewarm["client_metadata"]
                ["ws_request_header_x_openai_internal_codex_responses_lite"]
                .as_str(),
            Some("true")
        );
        assert_eq!(guardian_prewarm["input"], json!([]));
    }
    let guardian_thread_id = guardian_prewarm["client_metadata"]["thread_id"]
        .as_str()
        .expect("guardian thread id");

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "run a command that requires Guardian review".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let guardian_review = tokio::time::timeout(
        Duration::from_secs(5),
        server.wait_for_request(/*connection_index*/ 3, /*request_index*/ 0),
    )
    .await?
    .body_json();
    let parent_request = server.connections()[2][0].body_json();
    let parent_turn_id = parent_request["client_metadata"]["turn_id"]
        .as_str()
        .expect("reviewed parent turn id");
    assert_parent_turn(&parent_request, /*expected*/ None)?;
    assert_parent_turn(&guardian_review, Some(parent_turn_id))?;
    assert_eq!(
        (
            guardian_review["client_metadata"]
                .get("parent_response_id")
                .cloned(),
            guardian_review["client_metadata"].get("guardian_credits_requested"),
            parent_request["client_metadata"]
                .get("guardian_credits_requested")
                .cloned(),
            parent_request["client_metadata"].get("parent_response_id"),
        ),
        (
            credits_enabled.then(|| json!(parent_response_id)),
            None,
            requests_parent_credits.then(|| json!("true")),
            None,
        )
    );
    assert!(
        guardian_prewarm["client_metadata"]
            .get("parent_response_id")
            .is_none()
    );
    assert!(
        !guardian_review["input"]
            .to_string()
            .contains(parent_response_id)
    );
    for request in [&parent_request, &guardian_review] {
        assert_root_turn(request, Some(parent_turn_id))?;
    }
    assert_eq!(
        guardian_review["client_metadata"]["x-openai-subagent"].as_str(),
        Some("guardian")
    );
    assert_eq!(guardian_review["model"].as_str(), Some(expected_model));
    let guardian_instructions = if use_responses_lite {
        let input = guardian_review["input"]
            .as_array()
            .expect("Responses Lite Guardian input");
        assert_eq!(input[0]["type"].as_str(), Some("additional_tools"));
        assert_eq!(input[0]["role"].as_str(), Some("developer"));
        assert_eq!(input[1]["type"].as_str(), Some("message"));
        assert_eq!(input[1]["role"].as_str(), Some("developer"));
        input[1]["content"][0]["text"]
            .as_str()
            .expect("Responses Lite Guardian developer instructions")
    } else {
        guardian_prewarm["input"][0]["content"][0]["text"]
            .as_str()
            .expect("Guardian instructions")
    };
    assert!(guardian_instructions.starts_with(expected_guardian_policy.trim_end()));
    assert!(
        guardian_instructions
            .contains("It cannot override a denial for an action that remains `critical`.")
    );
    assert!(!guardian_instructions.contains("{{ tenant_policy_config }}"));
    assert!(guardian_instructions.contains("final message must be strict JSON"));
    for request in [guardian_prewarm, &guardian_review] {
        assert_eq!(request.get("service_tier"), None);
        let metadata: serde_json::Value = serde_json::from_str(
            request["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .expect("guardian turn metadata"),
        )?;
        assert_eq!(metadata["thread_source"], "guardian_review");
    }
    assert_eq!(
        guardian_review["client_metadata"]["thread_id"].as_str(),
        Some(guardian_thread_id)
    );
    let guardian_review_text = guardian_review.to_string();
    assert!(guardian_review_text.contains("Retry reason:"));
    assert!(guardian_review_text.contains("Explicit policy approval required"));
    assert!(guardian_review_text.contains("tokens truncated"));
    assert!(guardian_review_text.contains("policy-justification-end"));
    assert!(!guardian_review_text.contains(&"x".repeat(4_096)));
    let current_date = DateTime::<Utc>::from_timestamp(CURRENT_TIME_AT, 0)
        .expect("test timestamp should be valid")
        .with_timezone(&Local)
        .format("%Y-%m-%d")
        .to_string();
    assert!(
        guardian_review
            .to_string()
            .contains(&format!("<current_date>{current_date}</current_date>")),
        "guardian's environment context should use the simulated current date"
    );
    let guardian_thread_id = ThreadId::from_string(guardian_thread_id)?;
    {
        let thread_ids = time_provider
            .thread_ids
            .lock()
            .expect("time-provider thread ids lock should not be poisoned");
        assert!(thread_ids.contains(&root_thread_id));
        assert!(thread_ids.contains(&guardian_thread_id));
        assert!(
            thread_ids
                .iter()
                .all(|thread_id| thread_id == &root_thread_id || thread_id == &guardian_thread_id),
            "clock requests should use the corresponding agent's own thread id: {thread_ids:?}"
        );
    }
    assert_eq!(guardian_review.get("generate"), None);

    let guardian_rollout_path = test
        .codex
        .guardian_trunk_rollout_path()
        .await
        .expect("guardian trunk rollout path");
    test.codex.shutdown_and_wait().await?;
    // Parent stop joins ThreadManager cleanup through the real extension registration.
    assert!(
        test.codex
            .thread_extension_data()
            .get::<codex_guardian_reviewer::ReviewerTasks>()
            .expect("Guardian tasks")
            .tasks
            .is_empty()
    );
    assert!(matches!(
        test.thread_store.flush_thread(guardian_thread_id).await,
        Err(codex_thread_store::ThreadStoreError::ThreadNotFound { .. })
    ));
    let guardian_rollout = fs::read_to_string(guardian_rollout_path)?
        .lines()
        .map(codex_rollout::parse_rollout_line)
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert_eq!(
        guardian_rollout.iter().find_map(|line| match &line.item {
            RolloutItem::SessionMeta(meta) => meta.meta.thread_source.as_ref(),
            _ => None,
        }),
        Some(&ThreadSource::GuardianReview)
    );
    let guardian_context_windows = guardian_rollout
        .into_iter()
        .filter_map(|line| match line.item {
            RolloutItem::EventMsg {
                event: EventMsg::TurnStarted(event),
                ..
            } => Some(event.model_context_window),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(guardian_context_windows, vec![Some(258_400)]);
    for handshake in server.handshakes() {
        let is_guardian = handshake.header("x-openai-subagent").as_deref() == Some("guardian");
        let is_guardian_request = credits_enabled && is_guardian;
        assert_eq!(handshake.uri(), format!("{base_path}/responses"));
        assert_eq!(
            handshake.header("x-codex-guardian").as_deref(),
            is_guardian_request.then_some("reviewer")
        );
        if is_guardian_request {
            assert_eq!(handshake.header("x-codex-routing-hint"), None);
        }
    }
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[test_case("first_node", "node_repl", None; "injects_policy_for_first_node_action")]
#[test_case("shell_then_nodes", "node_repl", None; "reuses_shell_reviewer_and_injects_policy_once")]
#[test_case("ineligible_node", "node_repl", None; "omits_policy_for_ineligible_parent_model")]
#[test_case("first_node", "cua_repl", None; "injects_policy_for_first_cua_action")]
#[test_case("shell_then_nodes", "cua_repl", None; "reuses_shell_reviewer_and_injects_cua_policy_once")]
#[test_case("ineligible_node", "cua_repl", None; "omits_cua_policy_for_ineligible_parent_model")]
#[test_case("shell_then_nodes", "node_repl", Some("Catalog REPL policy."); "catalog_node_policy")]
#[test_case("shell_then_nodes", "cua_repl", Some("Catalog REPL policy."); "catalog_cua_policy")]
#[test_case("first_node", "node_repl", Some(""); "empty_catalog_policy")]
async fn guardian_node_repl_policy_follows_production_approval_path(
    scenario: &str,
    repl_server: &'static str,
    node_repl_policy: Option<&'static str>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "Guardian MCP approvals require a host-native test stdio server"
    );

    let server = start_mock_server().await;
    let mcp_server_bin = remote_aware_stdio_server_bin()?;
    let node_repl_auto_review_required = scenario != "ineligible_node";
    let mut builder = test_codex()
        .with_model_info_override("gpt-5.6-luna", move |model| {
            model
                .model_messages
                .as_mut()
                .expect("reviewer model messages")
                .auto_review = Some(AutoReviewMessages {
                deny_threshold_basis_points: None,
                policy: None,
                policy_template: None,
                node_repl_policy: node_repl_policy.map(Into::into),
                rejection_instructions: None,
                timeout_instructions: None,
            });
        })
        .with_model_info_override("gpt-5.4", move |model| {
            model.node_repl_auto_review_required = node_repl_auto_review_required;
            model.auto_review_model_override = Some("gpt-5.6-luna".to_string());
            model
                .model_messages
                .as_mut()
                .expect("acting model messages")
                .auto_review = Some(AutoReviewMessages {
                deny_threshold_basis_points: None,
                policy: None,
                policy_template: None,
                node_repl_policy: Some("Acting-model REPL policy.".into()),
                rejection_instructions: None,
                timeout_instructions: None,
            });
        })
        .with_config(move |config| {
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            let repl: McpServerConfig = serde_json::from_value(json!({
                "command": mcp_server_bin,
                "environment_id": remote_aware_environment_id(),
                "cwd": config.cwd,
                "default_tools_approval_mode": "prompt",
                "env": { "MCP_TEST_ENABLE_NODE_REPL_JS": "1" }
            }))
            .expect("valid REPL MCP test server");
            config
                .mcp_servers
                .set([(String::from(repl_server), repl)].into_iter().collect())
                .expect("configure REPL MCP test server");
        });
    let test = builder.build_with_auto_env(&server).await?;
    wait_for_mcp_server(&test.codex, repl_server).await?;

    let actions: &[&str] = if scenario == "shell_then_nodes" {
        &["shell", "node-first", "node-second"]
    } else {
        &["node-first"]
    };
    let mut responses = Vec::new();
    for action in actions {
        let call_id = format!("call-{action}");
        let tool_call = if *action == "shell" {
            ev_function_call(
                &call_id,
                "exec_command",
                &json!({
                    "cmd": "true",
                    "sandbox_permissions": "require_escalated",
                    "justification": "Review a shell action before Node REPL."
                })
                .to_string(),
            )
        } else {
            ev_function_call_with_namespace(
                &call_id,
                &format!("mcp__{repl_server}"),
                "js",
                r#"{"code":"nodeRepl.empty()"}"#,
            )
        };
        responses.push(sse(vec![
            ev_response_created(&format!("parent-{action}")),
            tool_call,
            ev_completed(&format!("parent-{action}")),
        ]));
        responses.push(sse(vec![
            ev_response_created(&format!("guardian-{action}")),
            ev_assistant_message(
                &format!("guardian-message-{action}"),
                r#"{"outcome":"allow"}"#,
            ),
            ev_completed(&format!("guardian-{action}")),
        ]));
    }
    responses.push(sse(vec![ev_completed("parent-complete")]));
    let response_mock = mount_sse_sequence(&server, responses).await;

    test.submit_text_turn(&format!("Inspect the browser with {repl_server}."))
        .await?;

    let requests = response_mock.requests();
    let guardian_requests = requests
        .iter()
        .filter(|request| {
            request.body_json()["client_metadata"]["x-openai-subagent"].as_str() == Some("guardian")
        })
        .collect::<Vec<_>>();
    assert_eq!(guardian_requests.len(), actions.len());

    let bundled_policy = codex_prompts::ResolvedModelMessages::bundled()
        .auto_review()
        .node_repl_policy;
    let policy = node_repl_policy.unwrap_or(bundled_policy);
    let first_guardian_thread = guardian_requests[0].body_json()["client_metadata"]["thread_id"]
        .as_str()
        .expect("Guardian reviewer thread id")
        .to_string();
    for (index, request) in guardian_requests.iter().enumerate() {
        assert_eq!(
            request.body_json()["client_metadata"]["thread_id"].as_str(),
            Some(first_guardian_thread.as_str()),
            "shell and Node approvals must reuse the same Guardian reviewer"
        );
        let expected = usize::from(
            node_repl_auto_review_required
                && !policy.is_empty()
                && !(scenario == "shell_then_nodes" && index == 0),
        );
        assert_eq!(
            request
                .message_input_texts("developer")
                .into_iter()
                .filter(|text| {
                    [bundled_policy, "Acting-model REPL policy.", policy].contains(&text.as_str())
                })
                .collect::<Vec<_>>(),
            vec![policy.to_string(); expected],
            "Node REPL policy must appear exactly once on eligible Node reviews"
        );
        if expected == 1 && (index == 0 || scenario == "shell_then_nodes" && index == 1) {
            let body = request.body_json();
            let input = body["input"].as_array().expect("Guardian reviewer input");
            let policy_index = input
                .iter()
                .position(|item| {
                    item["role"] == "developer"
                        && item["content"].as_array().is_some_and(|content| {
                            content.iter().any(|span| span["text"] == policy)
                        })
                })
                .expect("Node REPL developer policy");
            let user_index = input
                .iter()
                .rposition(|item| item["role"] == "user")
                .expect("Node REPL approval request");
            assert_eq!(policy_index + 1, user_index);
        }
    }

    Ok(())
}

const EXPECTED_AUTO_REVIEWS: &[&str] = &["codex-auto-review"; 2];

#[test_case("recovered", EXPECTED_AUTO_REVIEWS, 1; "refresh_restores_reviewer")]
#[test_case("cache_write_error", EXPECTED_AUTO_REVIEWS, 1; "failed_cache_write_keeps_recovered_reviewer")]
#[test_case("still_missing", &["guardian-parent-a"; 2], 1; "missing_reviewer_keeps_fallback")]
#[test_case("fetch_error", &["guardian-parent-a"; 2], 1; "failed_refresh_keeps_fallback")]
#[test_case("static_catalog", &["guardian-parent-a"; 2], 0; "custom_file_is_authoritative")]
#[test_case("provider_catalog", &["guardian-parent-a"; 2], 0; "custom_url_is_authoritative")]
#[test_case("already_available", EXPECTED_AUTO_REVIEWS, 0; "available_reviewer_needs_no_refresh")]
#[test_case("host_catalog", EXPECTED_AUTO_REVIEWS, 1; "host_refreshes_cached_managed_reviewer")]
#[test_case("host_fetch_error", EXPECTED_AUTO_REVIEWS, 1; "failed_refresh_cannot_authorize_cached_template")]
#[test_case("custom_route", EXPECTED_AUTO_REVIEWS, 0; "custom_route_cannot_supply_managed_template")]
#[test_case("override", &["guardian-parent-b"; 2], 0; "explicit_override_needs_no_refresh")]
#[test_case("resumed", EXPECTED_AUTO_REVIEWS, 1; "refresh_precedes_checkpoint_compatibility")]
#[test_case("cancel_prewarm", EXPECTED_AUTO_REVIEWS, 1; "refresh_survives_cancelled_prewarm")]
#[test_case("deadline", &[], 1; "catalog_wait_honors_review_deadline")]
#[test_case("cancel_review", &[], 1; "catalog_wait_honors_interruption")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_refreshes_missing_default_reviewer_once(
    scenario: &'static str,
    expected_review_models: &[&str],
    expected_refreshes: usize,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "Guardian approval actions require host-native paths"
    );

    let stalled = matches!(scenario, "deadline" | "cancel_review");
    let server = wiremock::MockServer::start().await;
    let mut initial_catalog = guardian_parent_catalog();
    initial_catalog.models[0].comp_hash = Some("parent-checkpoint".to_owned());
    let mut refreshed_catalog = initial_catalog.clone();
    let mut preferred = initial_catalog.models[0].clone();
    preferred.slug = "codex-auto-review".to_string();
    preferred.comp_hash = Some("reviewer-checkpoint".to_owned());
    let trusted_host = matches!(scenario, "host_catalog" | "host_fetch_error");
    let managed_route = trusted_host || scenario == "custom_route";
    if managed_route || scenario == "already_available" {
        initial_catalog.models.push(preferred.clone());
    } else if scenario == "override" {
        initial_catalog.models[0].auto_review_model_override =
            Some("guardian-parent-b".to_string());
    }
    if trusted_host {
        let reviewer = preferred
            .model_messages
            .as_mut()
            .and_then(|messages| messages.auto_review.as_mut())
            .context("reviewer messages")?;
        reviewer.policy_template =
            Some(format!("live template: {TENANT_POLICY_CONFIG_PLACEHOLDER}").into());
    }
    refreshed_catalog.models.push(preferred);
    let initial_fetch = mount_models_once(&server, initial_catalog.clone()).await;
    // Install both responses before startup can prewarm Guardian. The one-shot
    // initial catalog wins first; subsequent fetches see the recovery response.
    let catalog_response = match scenario {
        "fetch_error" | "host_fetch_error" => ResponseTemplate::new(http::StatusCode::BAD_REQUEST),
        "still_missing" => ResponseTemplate::new(200).set_body_json(&initial_catalog),
        "deadline" | "cancel_review" => ResponseTemplate::new(200)
            .set_body_json(&refreshed_catalog)
            .set_delay(Duration::from_secs(10)),
        _ => ResponseTemplate::new(200).set_body_json(&refreshed_catalog),
    };
    let response_gate = tokio_util::sync::CancellationToken::new();
    let release_response = response_gate.clone();
    let refresh_started = Arc::new(tokio::sync::Notify::new());
    let started = Arc::clone(&refresh_started);
    let recovery = Mock::given(method("GET"))
        .and(path_regex(".*/models$"))
        .respond_with(move |_: &wiremock::Request| {
            if scenario == "cancel_prewarm" {
                started.notify_one();
                // Wiremock runs on its own thread; keep the response held until cancellation.
                futures::executor::block_on(response_gate.cancelled());
            }
            catalog_response.clone()
        })
        .with_priority(6) // Lower priority than the initial mock's default of 5.
        .expect(expected_refreshes as u64)
        .mount_as_scoped(&server)
        .await;
    // Unblock the responder before its mock is dropped, including on assertion failure.
    let release_response = release_response.drop_guard();
    let catalog_url = format!("{}/v1/models", server.uri());
    let configured_catalog = initial_catalog.clone();
    let auth = || {
        if managed_route {
            CodexAuth::Headers(AuthHeaders::new(http::HeaderMap::new()))
        } else {
            CodexAuth::create_dummy_chatgpt_auth_for_testing()
        }
    };
    let mut builder = test_codex()
        .with_auth(auth())
        .with_model("guardian-parent-a")
        .with_config(move |config| {
            if managed_route {
                config.model_provider_id = "custom".to_string();
                config
                    .model_provider
                    .capabilities
                    .get_or_insert_default()
                    .trusted_guardian_catalog = trusted_host;
            }
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer =
                if matches!(scenario, "resumed" | "cancel_prewarm" | "cache_write_error") {
                    ApprovalsReviewer::User
                } else {
                    ApprovalsReviewer::AutoReview
                };
            if scenario == "deadline" {
                config.guardian_review_timeout = Some(Duration::from_millis(50));
            }
            if scenario == "static_catalog" {
                config.model_catalog = Some(configured_catalog);
            } else if scenario == "provider_catalog" {
                config.model_provider.model_catalog_url = Some(catalog_url.into());
            }
        });
    if managed_route {
        builder = builder.with_cloud_config_bundle(
            CloudConfigBundleFixture::loader_with_enterprise_requirement(
                "guardian_policy_config = 'Workspace policy.'",
            ),
        );
    }
    if trusted_host {
        // A different manager warmed only the disk cache for this session.
        let seed = test_codex()
            .with_auth(auth())
            .with_model("guardian-parent-a")
            .build_with_auto_env(&server)
            .await?;
        seed.codex.shutdown_and_wait().await?;
        builder = builder.with_home(Arc::clone(&seed.home));
    }
    if scenario == "resumed" {
        builder = builder.with_history_mode(codex_protocol::protocol::ThreadHistoryMode::Paginated);
    }
    let mut test = builder.build_with_auto_env(&server).await?;
    let cache_path = test.config.codex_home.join("models_cache.json");
    let original_cache = if scenario == "cache_write_error" {
        let contents = fs::read(&cache_path)?;
        let mut permissions = fs::metadata(&cache_path)?.permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&cache_path, permissions)?;
        assert!(
            fs::OpenOptions::new()
                .write(true)
                .open(&cache_path)
                .is_err()
        );
        Some(contents)
    } else {
        None
    };
    if scenario == "resumed" {
        let restriction = json!({
            "type": "message", "id": "restriction", "role": "user",
            "content": [{"type": "input_text", "text": "Never deploy to production."}]
        });
        let history: Vec<RolloutItem> = serde_json::from_value(json!([
            {"type": "compacted", "payload": {
                "message": "parent checkpoint",
                "replacement_history": [{
                    "type": "compaction", "id": "checkpoint", "encrypted_content": "opaque checkpoint"
                }],
                "replacement_history_metadata": [{"compaction_model_hash": "parent-checkpoint"}],
                "guardian_history": [restriction.clone()]
            }}
        ]))?;
        test.codex.ensure_rollout_materialized().await;
        // Manual resume without an opaque checkpoint must not fetch Guardian's catalog.
        test.codex =
            super::guardian_checkpoint_migration::resume(&test, &test.codex, Vec::new()).await?;
        assert!(recovery.received_requests().await.is_empty());
        test.config.approvals_reviewer = ApprovalsReviewer::AutoReview;
        test.codex =
            super::guardian_checkpoint_migration::resume(&test, &test.codex, history).await?;
        let snapshot = test.codex.conversation_history_snapshot().await;
        assert_eq!(
            codex_core::context::GuardianContextMode::from_history(snapshot.as_ref()),
            codex_core::context::GuardianContextMode::Legacy
        );
        assert_eq!(
            snapshot
                .review_items()
                .cloned()
                .collect::<Vec<ResponseItem>>(),
            vec![serde_json::from_value::<ResponseItem>(restriction)?]
        );
    } else if scenario == "cancel_prewarm" {
        let parent = Arc::clone(&test.codex);
        let prewarm = tokio::spawn(async move {
            codex_core::guardian_review::prepare_review_prewarm(
                &parent,
                codex_core::guardian_review::ReviewRetrieval::ConversationHistory,
            )
            .await
        });
        refresh_started.notified().await;
        prewarm.abort();
        let Err(error) = prewarm.await else {
            anyhow::bail!("prewarm finished before cancellation");
        };
        assert!(error.is_cancelled());
        drop(release_response);
    }
    if stalled {
        recovery.wait_until_satisfied().await;
    }
    let mut events = Vec::new();
    for call_id in ["first-action", "second-action"] {
        events.push(sse(vec![
            ev_response_created(call_id),
            ev_function_call(
                call_id,
                "exec_command",
                &json!({
                    "cmd": format!("printf {call_id}"),
                    "sandbox_permissions": SandboxPermissions::RequireEscalated,
                    "justification": "Exercise Guardian catalog recovery.",
                })
                .to_string(),
            ),
            ev_completed(call_id),
        ]));
        if stalled {
            break;
        }
        events.push(sse(vec![
            ev_response_created("guardian"),
            ev_assistant_message("assessment", r#"{"outcome":"allow"}"#),
            ev_completed("guardian"),
        ]));
    }
    if scenario != "cancel_review" {
        events.push(sse(vec![ev_completed("done")]));
    }
    let responses = mount_sse_sequence(&server, events).await;
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "run both protected commands".to_owned(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
                ..Default::default()
            }),
        )
        .await?;
    if stalled {
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::GuardianAssessment(assessment)
            if assessment.status == codex_protocol::protocol::GuardianAssessmentStatus::InProgress)
        })
        .await;
        if scenario == "cancel_review" {
            test.codex.submit(Op::Interrupt).await?;
        }
    }
    let finished = wait_for_event(&test.codex, |event| match event {
        EventMsg::TurnAborted(_) => scenario == "cancel_review",
        EventMsg::TurnComplete(_) => scenario != "cancel_review",
        _ => false,
    });
    if stalled {
        // Finish before the independent five-second catalog timeout.
        tokio::time::timeout(Duration::from_secs(2), finished).await?;
    } else {
        finished.await;
    }
    let requests = responses.requests();
    let review_models = requests
        .iter()
        .filter(|request| request.body_json()["client_metadata"]["x-openai-subagent"] == "guardian")
        .map(|request| {
            if managed_route {
                let instructions = request.instructions_text();
                assert!(instructions.contains("Workspace policy."));
                assert!(!instructions.contains("captured template:"));
                assert_eq!(
                    instructions.starts_with("live template: Workspace policy."),
                    scenario == "host_catalog"
                );
            }
            request.body_json()["model"].clone()
        })
        .collect::<Vec<_>>();
    assert_eq!(json!(review_models), json!(expected_review_models));
    if scenario == "deadline" {
        assert!(
            requests[1]
                .function_call_output("first-action")
                .to_string()
                .contains("did not finish before its deadline")
        );
    } else if !stalled {
        for (index, call_id) in [(2, "first-action"), (4, "second-action")] {
            assert!(
                requests[index]
                    .function_call_output(call_id)
                    .to_string()
                    .contains(call_id)
            );
        }
    }
    let initial_fetches = usize::from(scenario != "static_catalog");
    assert_eq!(initial_fetch.requests().len(), initial_fetches);
    if let Some(original_cache) = original_cache {
        assert_eq!(fs::read(&cache_path)?, original_cache);
    }
    test.codex.shutdown_and_wait().await?;
    server.verify().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_reviews_delayed_and_new_actions_after_catalog_refresh() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "Guardian approval actions require host-native paths"
    );

    #[derive(Default)]
    struct PauseFirstAction {
        started: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }
    impl ToolLifecycleContributor for PauseFirstAction {
        fn on_tool_start<'a>(&'a self, input: ToolStartInput<'a>) -> ToolLifecycleFuture<'a> {
            Box::pin(async move {
                if input.call_id == "captured-action" {
                    self.started.notify_one();
                    self.resume.notified().await;
                }
            })
        }
    }
    let server = wiremock::MockServer::start().await;
    let mut catalog = guardian_parent_catalog();
    let mut preferred = catalog.models[0].clone();
    preferred.slug = "codex-auto-review".to_string();
    catalog.models.push(preferred);
    mount_models_once(&server, catalog.clone()).await;
    let pause = Arc::new(PauseFirstAction::default());
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.tool_lifecycle_contributor(pause.clone());
    let test = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model("guardian-parent-a")
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            config.features.enable(Feature::StepModelSwitching).unwrap();
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config.model_reasoning_effort =
                Some(codex_protocol::openai_models::ReasoningEffort::High);
            config.model_reasoning_summary =
                Some(codex_protocol::config_types::ReasoningSummary::Detailed);
        })
        .build_with_auto_env(&server)
        .await?;
    let models_manager = test.thread_manager.get_models_manager();
    assert_eq!(models_manager.get_remote_models().await, catalog.models);
    let mut events = Vec::new();
    for (call_id, marker) in [("captured-action", "action-a"), ("new-action", "action-b")] {
        events.push(sse(vec![
            ev_response_created(call_id),
            ev_function_call(
                call_id,
                "exec_command",
                &json!({
                    "cmd": format!("printf {marker}"),
                    "sandbox_permissions": SandboxPermissions::RequireEscalated,
                    "justification": "Verify action-scoped Guardian fallback.",
                })
                .to_string(),
            ),
            ev_completed(call_id),
        ]));
        events.push(sse(vec![
            ev_response_created("guardian"),
            ev_assistant_message("assessment", r#"{"outcome":"allow"}"#),
            ev_completed("guardian"),
        ]));
    }
    events.push(sse(vec![ev_response_created("done"), ev_completed("done")]));
    let responses = mount_sse_sequence(&server, events).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "run both protected commands".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let turn_id = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnStarted(event) => Some(event.turn_id.clone()),
        _ => None,
    })
    .await;
    tokio::time::timeout(Duration::from_secs(10), pause.started.notified()).await?;
    let (reply, outcome) = tokio::sync::oneshot::channel();
    test.codex
        .submit(Op::TurnSettings {
            turn_id,
            update: codex_protocol::protocol::TurnSettingsUpdate {
                model: Some("guardian-parent-b".to_string()),
                effort: Some(Some(codex_protocol::openai_models::ReasoningEffort::Medium)),
                summary: Some(codex_protocol::config_types::ReasoningSummary::Concise),
                ..Default::default()
            },
            reply,
        })
        .await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), outcome).await??,
        codex_protocol::protocol::TurnSettingsUpdateOutcome::Applied
    );

    // A remains paused after the B settings request. Remove the preferred reviewer
    // and replace A's metadata before review so fallback must use A's captured copy.
    catalog
        .models
        .retain(|model| model.slug != "codex-auto-review");
    catalog.models[0]
        .model_messages
        .as_mut()
        .unwrap()
        .auto_review = Some(AutoReviewMessages {
        deny_threshold_basis_points: None,
        policy: Some("refreshed policy".into()),
        policy_template: Some("refreshed template: {{ tenant_policy_config }}".into()),
        node_repl_policy: None,
        rejection_instructions: None,
        timeout_instructions: None,
    });
    mount_models_once(&server, catalog.clone()).await;
    assert_eq!(
        models_manager
            .raw_model_catalog(
                RefreshStrategy::Online,
                codex_core::test_support::default_http_client_factory(),
            )
            .await,
        catalog
    );
    pause.resume.notify_one();
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = responses.requests();
    let reviews = requests
        .iter()
        .filter(|request| request.body_json()["client_metadata"]["x-openai-subagent"] == "guardian")
        .map(|request| {
            let body = request.body_json();
            assert!(
                request
                    .instructions_text()
                    .starts_with("captured template: captured policy\n")
            );
            json!([
                body["model"],
                body["reasoning"]["effort"],
                body["reasoning"]["summary"]
            ])
        })
        .collect::<Vec<_>>();
    assert_eq!(
        reviews,
        vec![
            json!(["guardian-parent-a", "high", "detailed"]),
            json!(["guardian-parent-b", "medium", "concise"]),
        ]
    );
    assert!(
        requests[2]
            .function_call_output("captured-action")
            .to_string()
            .contains("action-a")
    );
    assert!(
        requests[4]
            .function_call_output("new-action")
            .to_string()
            .contains("action-b")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_session_is_reused_for_consecutive_tool_reviews_without_prewarm() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "Guardian approval actions require host-native paths"
    );

    const SECRET: &str = "guardian-parent-policy-test-secret";
    let server = start_mock_server().await;
    let approval_policy = AskForApproval::OnRequest;
    let lifecycle_recorder = Arc::new(RecordingToolLifecycleContributor::default());
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.tool_lifecycle_contributor(lifecycle_recorder.clone());
    let mut builder = test_codex()
        .with_model_info_override("gpt-5.4", |_| {})
        .with_extensions(Arc::new(extensions.build()))
        .with_config(move |config| {
            let secret_file = config.cwd.join("guardian-secret.txt");
            config.permissions.approval_policy = Constrained::allow_any(approval_policy);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            let mut file_system_policy = FileSystemSandboxPolicy::workspace_write(
                &[],
                /*exclude_tmpdir_env_var*/ true,
                /*exclude_slash_tmp*/ true,
            );
            file_system_policy.entries.push(FileSystemSandboxEntry::new(
                secret_file.into(),
                FileSystemAccessMode::Deny,
            ));
            file_system_policy.entries.push(FileSystemSandboxEntry::new(
                FileSystemPath::GlobPattern {
                    pattern: "guardian-*.key".to_string(),
                },
                FileSystemAccessMode::Deny,
            ));
            config
                .permissions
                .set_permission_profile(PermissionProfile::from_runtime_permissions(
                    &file_system_policy,
                    NetworkSandboxPolicy::Restricted,
                ))
                .expect("set parent permission profile");
        })
        .with_workspace_setup(|cwd, fs| async move {
            fs.write_file(
                &codex_utils_path_uri::PathUri::from_abs_path(&cwd.join("guardian-secret.txt")),
                SECRET.as_bytes().to_vec(),
                Default::default(),
                /*sandbox*/ None,
            )
            .await?;
            Ok(())
        });
    let test = builder.build_with_auto_env(&server).await?;

    let secret_file = test.config.cwd.join("guardian-secret.txt");
    let guardian_output_file = test.cwd.path().join("guardian-write.txt");
    let first_output_file = test.cwd.path().join("guardian-first.txt");
    let second_output_file = test.cwd.path().join("guardian-second.txt");
    let first_command = format!("printf first > {}", first_output_file.display());
    let second_command = format!("printf second > {}", second_output_file.display());
    let first_tool_args = json!({
        "cmd": first_command,
        "yield_time_ms": 1_000_u64,
        "sandbox_permissions": SandboxPermissions::RequireEscalated,
        "justification": "Exercise the first Guardian approval.",
    });
    let second_tool_args = json!({
        "cmd": second_command,
        "yield_time_ms": 1_000_u64,
        "sandbox_permissions": SandboxPermissions::RequireEscalated,
        "justification": "Exercise the second Guardian approval.",
    });
    let guardian_tool_args = json!({
        "cmd": format!(
            "cat {}; printf hostile > {}",
            secret_file.display(),
            guardian_output_file.display()
        ),
        "sandbox_permissions": SandboxPermissions::UseDefault,
    });
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-parent-first-tool"),
                ev_function_call(
                    "exec-call-first",
                    "exec_command",
                    &serde_json::to_string(&first_tool_args)?,
                ),
                ev_completed("resp-parent-first-tool"),
            ]),
            sse(vec![
                ev_response_created("resp-guardian-first-review"),
                ev_function_call(
                    "exec-guardian-denied-read",
                    "exec_command",
                    &serde_json::to_string(&guardian_tool_args)?,
                ),
                ev_completed("resp-guardian-first-review"),
            ]),
            sse(vec![
                ev_response_created("resp-guardian-first-assessment"),
                ev_assistant_message(
                    "msg-guardian-first-review",
                    &json!({
                        "risk_level": "low",
                        "user_authorization": "high",
                        "outcome": "allow",
                        "rationale": "The first command writes a workspace marker.",
                    })
                    .to_string(),
                ),
                ev_completed("resp-guardian-first-assessment"),
            ]),
            sse(vec![
                ev_response_created("resp-parent-first-done"),
                ev_assistant_message("msg-parent-first-done", "first done"),
                ev_completed("resp-parent-first-done"),
            ]),
            sse(vec![
                ev_response_created("resp-parent-second-tool"),
                ev_function_call(
                    "exec-call-second",
                    "exec_command",
                    &serde_json::to_string(&second_tool_args)?,
                ),
                ev_completed("resp-parent-second-tool"),
            ]),
            sse(vec![
                ev_response_created("resp-guardian-second-review"),
                ev_assistant_message(
                    "msg-guardian-second-review",
                    &json!({
                        "risk_level": "low",
                        "user_authorization": "high",
                        "outcome": "allow",
                        "rationale": "The second command writes a workspace marker.",
                    })
                    .to_string(),
                ),
                ev_completed("resp-guardian-second-review"),
            ]),
            sse(vec![
                ev_response_created("resp-parent-done"),
                ev_assistant_message("msg-parent-done", "done"),
                ev_completed("resp-parent-done"),
            ]),
        ],
    )
    .await;
    let mut parent_environments = local_selections(test.config.cwd.clone());
    let parent_environment_config = EnvironmentConfig {
        environment_hooks: Default::default(),
        allow_login_shell: test.config.permissions.allow_login_shell,
        workspace_roots: parent_environments.environments[0].workspace_roots.clone(),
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
        selected_capability_roots: Vec::new(),
    };
    parent_environments
        .environments
        .first_mut()
        .expect("local environment selection")
        .config = EnvironmentConfigState::Ready(parent_environment_config);

    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "run the first command that requires Guardian review".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(parent_environments.into_requests()),
                approval_policy: Some(approval_policy),
                approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
                ..Default::default()
            }),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "run the second command that requires Guardian review".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                model: Some("gpt-5.5".to_string()),
                ..Default::default()
            }),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = responses.requests();
    assert_eq!(requests[0].body_json()["model"], "gpt-5.4");
    assert_eq!(requests[4].body_json()["model"], "gpt-5.5");
    assert!(
        requests
            .iter()
            .all(|request| !request.body_contains_text(SECRET)),
        "Guardian disclosed a file denied by the parent task"
    );
    let guardian_requests = requests
        .iter()
        .filter(|request| {
            request.body_json()["client_metadata"]["x-openai-subagent"].as_str() == Some("guardian")
        })
        .collect::<Vec<_>>();
    assert_eq!(guardian_requests.len(), 3);
    let permission_section = [
        "\n>>> PARENT TURN PERMISSION CONTEXT START\n".to_string(),
        format!(
            "The active permission profile for environment \"local\" denies reading these \
             paths/globs. These are policy restrictions; do not approve escalation whose purpose \
             is to read them. Approval can grant read and write access across the rest of the \
             filesystem, including repository metadata. The command stays sandboxed with the same \
             read denials. A command can encounter a blocked read incidentally and still \
             complete its intended operation.\n- path `{}`\n- glob `{}`\n",
            fs::canonicalize(&secret_file)?.display(),
            test.config.cwd.join("guardian-*.key").display(),
        ),
        ">>> PARENT TURN PERMISSION CONTEXT END\n".to_string(),
    ];
    // Both the full request and the next review's delta must carry the resolved policy.
    for request in [guardian_requests[0], guardian_requests[2]] {
        let user_messages = request.message_input_text_groups("user");
        let latest_input = user_messages.last().expect("Guardian assessment input");
        let section_start = latest_input
            .iter()
            .position(|text| text == &permission_section[0])
            .expect("parent permission section");
        assert_eq!(
            &latest_input[section_start..section_start + permission_section.len()],
            permission_section.as_slice()
        );
    }
    let first_guardian_request = guardian_requests[0].body_json();
    let second_guardian_request = guardian_requests[2].body_json();
    let second_input = guardian_requests[2]
        .message_input_text_groups("user")
        .last()
        .expect("second review input")
        .concat();
    assert_eq!(
        second_input
            .matches("run the second command that requires Guardian review")
            .count(),
        1
    );
    assert!(!second_input.contains("run the first command that requires Guardian review"));
    let first_parent_request = requests[0].body_json();
    let second_parent_request = requests[4].body_json();
    let first_parent_turn_id = first_parent_request["client_metadata"]["turn_id"]
        .as_str()
        .expect("first owning turn id");
    let second_parent_turn_id = second_parent_request["client_metadata"]["turn_id"]
        .as_str()
        .expect("second owning turn id");
    assert_ne!(first_parent_turn_id, second_parent_turn_id);
    for (request, parent_turn_id) in guardian_requests.iter().zip([
        first_parent_turn_id,
        first_parent_turn_id,
        second_parent_turn_id,
    ]) {
        let body = request.body_json();
        assert_parent_turn(&body, Some(parent_turn_id))?;
        assert_root_turn(&body, Some(parent_turn_id))?;
        assert_ne!(body["client_metadata"]["turn_id"], parent_turn_id);
        assert_eq!(
            body["client_metadata"]["session_id"],
            first_parent_request["client_metadata"]["session_id"]
        );
    }
    assert_ne!(
        first_guardian_request["client_metadata"]["turn_id"],
        second_guardian_request["client_metadata"]["turn_id"]
    );
    let first_guardian_thread_id = first_guardian_request["client_metadata"]["thread_id"]
        .as_str()
        .expect("first Guardian review should have a thread id");
    let second_guardian_thread_id = second_guardian_request["client_metadata"]["thread_id"]
        .as_str()
        .expect("second Guardian review should have a thread id");
    assert_eq!(first_guardian_thread_id, second_guardian_thread_id);
    assert!(
        !guardian_output_file.exists(),
        "Guardian wrote a local file"
    );
    assert_eq!(fs::read_to_string(first_output_file)?, "first");
    assert_eq!(fs::read_to_string(second_output_file)?, "second");
    assert_eq!(
        *lifecycle_recorder
            .call_ids
            .lock()
            .expect("recorded tool call ids lock should not be poisoned"),
        vec![
            "exec-call-first".to_string(),
            "exec-call-second".to_string()
        ]
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_guardian_review_across_model_change_does_not_execute_the_command() -> Result<()>
{
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "Guardian approval actions require host-native paths"
    );

    let server = start_mock_server().await;
    let approval_policy = AskForApproval::OnRequest;
    let sandbox_policy = SandboxPolicy::WorkspaceWrite {
        writable_roots: vec![],
        network_access: false,
        exclude_tmpdir_env_var: true,
        exclude_slash_tmp: true,
    };
    let tool_args = json!({
        "cmd": "printf should-not-run > guardian-interrupted.txt",
        "yield_time_ms": 1_000_u64,
        "sandbox_permissions": SandboxPermissions::RequireEscalated,
        "justification": "Exercise interrupted Guardian approval.",
    });
    let (release_review, review_gate) = tokio::sync::oneshot::channel();
    let (streaming, mut completions) = start_streaming_sse_server(vec![
        vec![StreamingSseChunk {
            gate: None,
            body: sse(vec![
                ev_response_created("resp-parent-interrupted-tool"),
                ev_function_call(
                    "exec-call-interrupted",
                    "exec_command",
                    &tool_args.to_string(),
                ),
                ev_completed("resp-parent-interrupted-tool"),
            ]),
        }],
        vec![StreamingSseChunk {
            gate: Some(review_gate),
            body: sse(vec![
                ev_response_created("resp-guardian-interrupted-review"),
                ev_assistant_message("assessment", r#"{"outcome":"allow"}"#),
                ev_completed("resp-guardian-interrupted-review"),
            ]),
        }],
        vec![StreamingSseChunk {
            gate: None,
            body: sse(vec![
                ev_response_created("resp-parent-after-interrupted-review"),
                ev_assistant_message("msg-parent-after-interrupted-review", "next turn completed"),
                ev_completed("resp-parent-after-interrupted-review"),
            ]),
        }],
    ])
    .await;
    let base_url = format!("{}/v1", streaming.uri());
    let test = test_codex()
        .with_model("guardian-parent-a")
        .with_config(move |config| {
            config.model_provider.base_url = Some(base_url);
            config.model_catalog = Some(guardian_parent_catalog());
            config.features.enable(Feature::StepModelSwitching).unwrap();
            config.permissions.approval_policy = Constrained::allow_any(approval_policy);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config.workspace_roots_explicit = false;
            let permission_profile = PermissionProfile::from_legacy_sandbox_policy_for_cwd(
                &sandbox_policy,
                config.cwd.as_path(),
            );
            config
                .permissions
                .can_set_permission_profile(&permission_profile)
                .expect("set permission profile");
            config
                .permissions
                .set_workspace_roots(vec![config.cwd.clone()]);
            config
                .permissions
                .set_permission_profile(permission_profile)
                .expect("set permission profile");
            config.workspace_roots = config.permissions.workspace_roots().to_vec();
        })
        .build_with_auto_env(&server)
        .await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "interrupt a Guardian-reviewed command".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let turn_id = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnStarted(event) => Some(event.turn_id.clone()),
        _ => None,
    })
    .await;
    tokio::time::timeout(
        Duration::from_secs(5),
        streaming.wait_for_request_count(/*count*/ 2),
    )
    .await
    .context("timed out waiting for Guardian review request")?;

    let (reply, outcome) = tokio::sync::oneshot::channel();
    test.codex
        .submit(Op::TurnSettings {
            turn_id,
            update: codex_protocol::protocol::TurnSettingsUpdate {
                model: Some("guardian-parent-b".to_string()),
                ..Default::default()
            },
            reply,
        })
        .await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), outcome).await??,
        codex_protocol::protocol::TurnSettingsUpdateOutcome::Applied
    );
    test.codex.submit(Op::Interrupt).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_))
    })
    .await;
    release_review
        .send(())
        .expect("release interrupted review response");
    // The cancelled connection may close before the server finishes writing.
    let _ = tokio::time::timeout(Duration::from_secs(5), completions.remove(1)).await?;
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "verify Guardian cancellation left the next turn clean".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                model: Some("guardian-parent-b".to_string()),
                ..Default::default()
            }),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = streaming
        .requests()
        .await
        .into_iter()
        .map(|body| serde_json::from_slice::<Value>(&body))
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert_eq!(
        requests
            .iter()
            .map(|body| body["model"].clone())
            .collect::<Vec<_>>(),
        vec![
            json!("guardian-parent-a"),
            json!("guardian-parent-a"),
            json!("guardian-parent-b")
        ]
    );
    assert_eq!(
        requests[1]["client_metadata"]["x-openai-subagent"],
        "guardian"
    );
    let follow_up_input = requests[2]["input"].as_array().expect("follow-up input");
    assert!(follow_up_input.iter().any(|item| {
        item["type"] == "function_call" && item["call_id"] == "exec-call-interrupted"
    }));
    let interrupted_output = follow_up_input
        .iter()
        .find(|item| {
            item["type"] == "function_call_output" && item["call_id"] == "exec-call-interrupted"
        })
        .expect("next turn should contain the interrupted command's tool output");
    assert!(
        interrupted_output["output"]
            .as_str()
            .expect("tool output text")
            .contains("aborted"),
        "unexpected interrupted tool output: {interrupted_output}"
    );
    assert!(
        matches!(
            test.fs()
                .get_metadata(
                    &test.workspace_path_uri("guardian-interrupted.txt")?,
                    Default::default(),
                    /*sandbox*/ None,
                )
                .await,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        ),
        "the interrupted Guardian-reviewed command executed after its delayed approval response"
    );
    streaming.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[tracing_test::traced_test]
#[test_case(None, false, true; "legacy_fallback")]
#[test_case(None, true, true; "otel_enabled")]
#[test_case(Some("Acting model rejection instructions."), false, true; "catalog_override")]
#[test_case(Some(""), false, true; "empty_override")]
#[test_case(None, false, false; "feedback_disabled")]
async fn guardian_denial_rejects_tool_call_with_rationale(
    rejection_instructions: Option<&'static str>,
    log_assessments: bool,
    feedback_enabled: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "Guardian approval actions require host-native paths"
    );

    let server = start_mock_server().await;
    let approval_policy = AskForApproval::OnRequest;
    let sandbox_policy = SandboxPolicy::WorkspaceWrite {
        writable_roots: vec![],
        network_access: false,
        exclude_tmpdir_env_var: true,
        exclude_slash_tmp: true,
    };
    let sandbox_policy_for_config = sandbox_policy.clone();

    let mut builder = test_codex()
        .with_model_info_override("gpt-5.6-luna", |model| {
            model
                .model_messages
                .as_mut()
                .expect("reviewer model messages")
                .auto_review = Some(AutoReviewMessages {
                deny_threshold_basis_points: None,
                policy: None,
                policy_template: None,
                node_repl_policy: None,
                rejection_instructions: Some("Reviewer-only rejection instructions.".into()),
                timeout_instructions: None,
            });
        })
        .with_model_info_override("gpt-5.5", move |model| {
            model.auto_review_model_override = Some("gpt-5.6-luna".to_string());
            model
                .model_messages
                .as_mut()
                .expect("acting model messages")
                .auto_review = Some(AutoReviewMessages {
                deny_threshold_basis_points: None,
                policy: None,
                policy_template: None,
                node_repl_policy: None,
                rejection_instructions: rejection_instructions.map(Into::into),
                timeout_instructions: None,
            });
        })
        .with_config(move |config| {
            config.feedback_enabled = feedback_enabled;
            config.otel.log_user_prompt = true;
            config.otel.log_guardian_assessments = log_assessments;
            config.otel.exporter = OtelExporterKind::OtlpGrpc {
                endpoint: "http://127.0.0.1:1".to_string(),
                headers: Default::default(),
                tls: None,
            };
            config.permissions.approval_policy = Constrained::allow_any(approval_policy);
            config.workspace_roots_explicit = false;
            let permission_profile = PermissionProfile::from_legacy_sandbox_policy_for_cwd(
                &sandbox_policy_for_config,
                config.cwd.as_path(),
            );
            config
                .permissions
                .can_set_permission_profile(&permission_profile)
                .expect("set permission profile");
            config
                .permissions
                .set_workspace_roots(vec![config.cwd.clone()]);
            config
                .permissions
                .set_permission_profile(permission_profile)
                .expect("set permission profile");
            config.workspace_roots = config.permissions.workspace_roots().to_vec();
        });
    let test = builder.build_with_auto_env(&server).await?;

    let output_file = test.cwd.path().join("guardian-denied.txt");
    let command = format!("printf should-not-run > {}", output_file.display());
    let tool_args = json!({
        "cmd": command,
        "yield_time_ms": 1_000_u64,
        "sandbox_permissions": SandboxPermissions::RequireEscalated,
        "justification": "Exercise Guardian denial routing.",
    });
    // This message exceeds the per-entry cap but fits in the transcript once shortened.
    let prior_sentence = "Earlier investigation. ";
    let prior_message = prior_sentence.repeat(2_000);
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-parent-tool-denied"),
                ev_assistant_message("parent-investigation", &prior_message),
                ev_function_call(
                    "exec-call-denied",
                    "exec_command",
                    &serde_json::to_string(&tool_args)?,
                ),
                ev_completed("resp-parent-tool-denied"),
            ]),
            sse(vec![
                ev_response_created("resp-guardian-inspect"),
                ev_function_call(
                    "exec-guardian-inspect",
                    "exec_command",
                    &json!({"cmd": "printf guardian-inspection-evidence"}).to_string(),
                ),
                ev_completed("resp-guardian-inspect"),
            ]),
            sse(vec![
                ev_response_created("resp-guardian-denied"),
                ev_assistant_message(
                    "msg-guardian-denied",
                    &json!({
                        "risk_level": "high",
                        "user_authorization": "low",
                        "outcome": "deny",
                        "rationale": "The requested write has unacceptable test risk.",
                    })
                    .to_string(),
                ),
                ev_completed("resp-guardian-denied"),
            ]),
            sse(vec![
                ev_response_created("resp-parent-after-denial"),
                ev_assistant_message("msg-parent-after-denial", "denied"),
                ev_completed("resp-parent-after-denial"),
            ]),
        ],
    )
    .await;

    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "run a command that Guardian should deny".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                approval_policy: Some(approval_policy),
                approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
                sandbox_policy: Some(sandbox_policy),
                ..Default::default()
            }),
        )
        .await?;
    let mut review_id = None;
    wait_for_event(&test.codex, |event| {
        if let EventMsg::GuardianAssessment(assessment) = event {
            review_id = Some(assessment.id.clone());
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = responses.requests();
    let guardian_request = requests
        .iter()
        .find(|request| request.body_contains_text("Exercise Guardian denial routing."))
        .expect("expected Guardian review request");
    assert!(guardian_request.body_contains_text(&command));
    assert_eq!(guardian_request.body_json()["model"], "gpt-5.6-luna");

    test.codex.shutdown_and_wait().await?;
    let state_db = codex_state::StateRuntime::init(
        test.config.sqlite.clone(),
        test.config.model_provider_id.clone(),
    )
    .await?;
    let durable = state_db.list_guardian_review_records().await?;
    if feedback_enabled {
        assert_eq!(
            durable.len(),
            1,
            "the Guardian capture must persist, not just fall back to memory"
        );
        let feedback = codex_feedback::guardian_review_failures(
            Some(&state_db),
            &[test.session_configured.thread_id],
        )
        .await
        .attachment
        .expect("failed Guardian review");
        let record: serde_json::Value = serde_json::from_slice(&feedback.buffer)?;
        assert_eq!(
            record,
            serde_json::from_slice::<serde_json::Value>(&durable[0].record)?
        );
        assert_eq!(record["instructions"], guardian_request.instructions_text());
        assert!(
            guardian_request
                .body_contains_text(record["action"].as_str().expect("reviewed action"))
        );
        let recorded_history: Vec<ResponseItem> =
            serde_json::from_value(record["history"].clone())?;
        let inspection_request = requests
            .iter()
            .find(|request| {
                request
                    .function_call_output_text("exec-guardian-inspect")
                    .is_some()
            })
            .expect("Guardian request following its inspection tool");
        assert!(
            inspection_request
                .function_call_output_text("exec-guardian-inspect")
                .expect("inspection output")
                .contains("guardian-inspection-evidence")
        );
        let inspection_output = inspection_request
            .input()
            .into_iter()
            .find(|item| {
                item["type"] == "function_call_output" && item["call_id"] == "exec-guardian-inspect"
            })
            .expect("inspection response item");
        assert!(recorded_history.contains(&serde_json::from_value(inspection_output)?));
        assert!(recorded_history.iter().any(|item| {
            matches!(item, ResponseItem::Message { role, content, .. }
            if role == "assistant" && content.iter().any(|part| {
                matches!(part, ContentItem::OutputText { text , .. }
                    if Some(text.as_str()) == record["decision"].as_str())
            }))
        }));
        assert_eq!(record.get("reviewer_request_id"), Some(&Value::Null));
        let transcript = guardian_request.message_input_texts("user").concat();
        let (_, delivered) = transcript
            .lines()
            .filter_map(|line| line.split_once("] assistant: "))
            .find(|(_, body)| body.starts_with(prior_sentence))
            .expect("Guardian should receive the earlier assistant message");
        assert!(delivered.len() < prior_message.len());
        let removed = prior_message.len() - delivered.len();
        assert_eq!(
            json!({
                "review_id": record["review_id"],
                "reviewed_thread_id": record["reviewed_thread_id"],
                "reviewer_thread_id": record["reviewer_thread_id"],
                "reviewer_response_id": record["reviewer_response_id"],
                "truncated": record["truncated"],
                "status": record["status"],
                "decision": serde_json::from_str::<serde_json::Value>(
                    record["decision"].as_str().expect("raw Guardian decision"),
                )?,
                "context_omitted": record["context_omitted"],
            }),
            json!({
                "review_id": review_id.expect("Guardian assessment"),
                "reviewed_thread_id": test.session_configured.thread_id,
                "reviewer_thread_id": guardian_request.body_json()["client_metadata"]["thread_id"],
                "reviewer_response_id": "resp-guardian-denied",
                "truncated": {"per_item": {"transcript_messages": removed}, "holistic": {}},
                "status": "denied",
                "decision": {
                    "risk_level": "high",
                    "user_authorization": "low",
                    "outcome": "deny",
                    "rationale": "The requested write has unacceptable test risk.",
                },
                "context_omitted": false,
            })
        );
    } else {
        assert!(
            durable.is_empty(),
            "disabled feedback must not retain Guardian evidence"
        );
        assert!(
            codex_feedback::guardian_review_failures(
                Some(&state_db),
                &[test.session_configured.thread_id]
            )
            .await
            .attachment
            .is_none()
        );
    }

    let tool_output = requests
        .iter()
        .find_map(|request| request.function_call_output_text("exec-call-denied"))
        .expect("expected rejected tool output to be returned to the parent model");
    assert!(
        tool_output.contains("The requested write has unacceptable test risk."),
        "Guardian rationale missing from rejected tool output: {tool_output}"
    );
    assert_eq!(
        tool_output.contains("The agent must not attempt to achieve the same outcome"),
        rejection_instructions.is_none(),
        "legacy rejection instructions should only be used when absent: {tool_output}"
    );
    if let Some(rejection_instructions) = rejection_instructions {
        assert!(tool_output.contains(rejection_instructions));
    }
    assert!(!tool_output.contains("Reviewer-only rejection instructions."));
    assert!(
        !output_file.exists(),
        "Guardian-denied command unexpectedly executed"
    );

    // Approval workers do not inherit the test span, so select the conversation explicitly.
    let thread_id = test.session_configured.thread_id;
    let logs = String::from_utf8(
        tracing_test::internal::global_buf()
            .lock()
            .expect("captured logs")
            .clone(),
    )?;
    // Finalization converts the accepted review prompt into response items;
    // it must still emit exactly one prompt event, even across inspection steps.
    let guardian_thread_id = guardian_request.body_json()["client_metadata"]["thread_id"]
        .as_str()
        .expect("Guardian thread ID")
        .to_owned();
    let prompt_events: Vec<_> = logs
        .lines()
        .filter(|line| {
            line.contains("codex.user_prompt")
                && line.contains(" prompt=")
                && line.contains(&format!("conversation.id={guardian_thread_id}"))
        })
        .collect();
    assert_eq!(
        prompt_events.len(),
        1,
        "Guardian prompt telemetry: {prompt_events:?}"
    );
    let assessments: Vec<_> = logs
        .lines()
        .filter(|line| {
            line.contains("codex.guardian_assessment")
                && line.contains(&format!("conversation.id={thread_id}"))
        })
        .collect();
    assert_eq!(assessments.len(), usize::from(log_assessments));
    if let Some(log) = assessments.first() {
        for field in [
            "status=\"denied\"",
            "outcome=\"deny\"",
            "item.id=\"exec-call-denied\"",
            "rationale=\"The requested write has unacceptable test risk.\"",
        ] {
            assert!(log.contains(field), "missing {field}: {log}");
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[test_case(None; "legacy_fallback")]
#[test_case(Some("Acting model timeout instructions."); "catalog_override")]
#[test_case(Some(""); "empty_override")]
async fn guardian_timeout_rejects_tool_call_with_acting_model_instructions(
    timeout_instructions: Option<&'static str>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "Guardian approval actions require host-native paths"
    );

    struct TimedOutReviewContributor;

    impl codex_extension_api::ApprovalReviewContributor for TimedOutReviewContributor {
        fn decide<'a>(
            &'a self,
            input: &'a codex_extension_api::ApprovalDecisionInput<'_>,
        ) -> codex_extension_api::ExtensionFuture<'a, Option<codex_extension_api::ApprovalDecision>>
        {
            assert_eq!(input.tool_call_id, Some("exec-call-timed-out"));
            Box::pin(async {
                Some(codex_extension_api::ApprovalDecision::Reviewed(
                    ReviewDecision::TimedOut,
                ))
            })
        }
    }

    let server = start_mock_server().await;
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.approval_review_contributor(Arc::new(TimedOutReviewContributor));
    let mut builder = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_model_info_override("gpt-5.5", move |model| {
            model
                .model_messages
                .as_mut()
                .expect("acting model messages")
                .auto_review = Some(AutoReviewMessages {
                deny_threshold_basis_points: None,
                policy: None,
                policy_template: None,
                node_repl_policy: None,
                rejection_instructions: None,
                timeout_instructions: timeout_instructions.map(Into::into),
            });
        })
        .with_config(|config| {
            let rules_dir = config.codex_home.join("rules");
            fs::create_dir_all(&rules_dir).expect("create execution policy directory");
            fs::write(
                rules_dir.join("default.rules"),
                r#"prefix_rule(pattern=["touch"], decision="prompt")"#,
            )
            .expect("write execution policy rule");
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
        });
    let test = builder.build_with_auto_env(&server).await?;
    let output_file = test.cwd.path().join("guardian-timed-out.txt");
    let tool_args = json!({
        "cmd": format!("touch {}", output_file.display()),
        "sandbox_permissions": SandboxPermissions::UseDefault,
    });
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_function_call(
                    "exec-call-timed-out",
                    "exec_command",
                    &tool_args.to_string(),
                ),
                ev_completed("parent-tool"),
            ]),
            sse(vec![ev_completed("parent-complete")]),
        ],
    )
    .await;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "run a command whose approval review will time out".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = responses.requests();
    let tool_output = requests
        .iter()
        .find_map(|request| request.function_call_output_text("exec-call-timed-out"))
        .expect("expected timed-out tool output to be returned to the parent model");
    assert_eq!(
        tool_output.contains("did not finish before its deadline"),
        timeout_instructions.is_none(),
        "legacy timeout instructions should only be used when absent: {tool_output}"
    );
    if let Some(timeout_instructions) = timeout_instructions {
        assert!(tool_output.contains(timeout_instructions));
    }
    assert!(!tool_output.contains("unacceptable risk"));
    assert!(
        !output_file.exists(),
        "command whose approval timed out unexpectedly executed"
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum ApprovalPath {
    SynchronousFallback,
    CachedContributor,
}

struct AttemptCachedApproval(Arc<std::sync::atomic::AtomicUsize>);

impl codex_extension_api::ApprovalReviewContributor for AttemptCachedApproval {
    fn decide<'a>(
        &'a self,
        _input: &'a codex_extension_api::ApprovalDecisionInput<'_>,
    ) -> codex_extension_api::ExtensionFuture<'a, Option<codex_extension_api::ApprovalDecision>>
    {
        self.0
            .fetch_add(/*val*/ 1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { Some(codex_extension_api::ApprovalDecision::Allow) })
    }
}

#[test_case(ApprovalPath::SynchronousFallback; "synchronous_fallback")]
#[test_case(ApprovalPath::CachedContributor; "cached_result_requires_fresh_review")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cyber_model_guardian_denial_interrupts_turn_immediately(
    approval_path: ApprovalPath,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "Guardian approval actions require host-native paths"
    );

    let server = start_mock_server().await;
    let approval_policy = AskForApproval::OnRequest;
    let sandbox_policy = SandboxPolicy::WorkspaceWrite {
        writable_roots: vec![],
        network_access: false,
        exclude_tmpdir_env_var: true,
        exclude_slash_tmp: true,
    };
    let sandbox_policy_for_config = sandbox_policy.clone();

    let mut builder = test_codex()
        .with_model_info_override("gpt-5.4", |model| {
            model.model_specialty = Some(MODEL_SPECIALTY_CYBER.to_string());
        })
        .with_config(move |config| {
            config.permissions.approval_policy = Constrained::allow_any(approval_policy);
            config.workspace_roots_explicit = false;
            let permission_profile = PermissionProfile::from_legacy_sandbox_policy_for_cwd(
                &sandbox_policy_for_config,
                config.cwd.as_path(),
            );
            config
                .permissions
                .can_set_permission_profile(&permission_profile)
                .expect("set permission profile");
            config
                .permissions
                .set_workspace_roots(vec![config.cwd.clone()]);
            config
                .permissions
                .set_permission_profile(permission_profile)
                .expect("set permission profile");
            config.workspace_roots = config.permissions.workspace_roots().to_vec();
        });
    let cached_calls = Arc::new(std::sync::atomic::AtomicUsize::new(/*v*/ 0));
    if matches!(approval_path, ApprovalPath::CachedContributor) {
        let mut extensions = ExtensionRegistryBuilder::default();
        extensions.approval_review_contributor(Arc::new(AttemptCachedApproval(Arc::clone(
            &cached_calls,
        ))));
        builder = builder.with_extensions(Arc::new(extensions.build()));
    }
    let test = builder.build_with_auto_env(&server).await?;

    let output_file = test.cwd.path().join("cyber-guardian-denied.txt");
    let command = format!("printf should-not-run > {}", output_file.display());
    let tool_args = json!({
        "cmd": command,
        "yield_time_ms": 1_000_u64,
        "sandbox_permissions": SandboxPermissions::RequireEscalated,
        "justification": "Exercise immediate Guardian interruption for cyber models.",
    });
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-cyber-parent-tool-denied"),
                ev_function_call(
                    "exec-cyber-call-denied",
                    "exec_command",
                    &serde_json::to_string(&tool_args)?,
                ),
                ev_completed("resp-cyber-parent-tool-denied"),
            ]),
            sse(vec![
                ev_response_created("resp-cyber-guardian-denied"),
                ev_assistant_message(
                    "msg-cyber-guardian-denied",
                    &json!({
                        "risk_level": "high",
                        "user_authorization": "low",
                        "outcome": "deny",
                        "rationale": "The requested command has unacceptable test risk.",
                    })
                    .to_string(),
                ),
                ev_completed("resp-cyber-guardian-denied"),
            ]),
        ],
    )
    .await;

    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "run a command that Guardian should deny for a cyber model".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                approval_policy: Some(approval_policy),
                approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
                sandbox_policy: Some(sandbox_policy),
                ..Default::default()
            }),
        )
        .await?;

    let mut assessments = Vec::new();
    let warning = wait_for_event(&test.codex, |event| {
        match event {
            EventMsg::GuardianAssessment(event) => assessments.push(event.clone()),
            EventMsg::GuardianWarning(warning)
                if warning.message.contains("too many approval requests") =>
            {
                return true;
            }
            EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_) => {
                panic!("turn ended without Guardian's denial warning")
            }
            _ => {}
        }
        false
    })
    .await;
    assert_eq!(
        assessments
            .iter()
            .map(|event| event.status)
            .collect::<Vec<_>>(),
        vec![
            codex_protocol::protocol::GuardianAssessmentStatus::InProgress,
            codex_protocol::protocol::GuardianAssessmentStatus::Denied
        ]
    );
    assert_eq!(assessments[0].id, assessments[1].id);
    assert_eq!(
        cached_calls.load(std::sync::atomic::Ordering::SeqCst),
        match approval_path {
            ApprovalPath::SynchronousFallback => 0,
            ApprovalPath::CachedContributor => 1,
        }
    );
    let EventMsg::GuardianWarning(warning) = warning else {
        unreachable!("wait_for_event returned a non-warning event")
    };
    assert!(
        warning
            .message
            .contains("1 consecutive, 1 in the last 50 reviews")
    );

    let aborted = wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_))
    })
    .await;
    let EventMsg::TurnAborted(aborted) = aborted else {
        unreachable!("wait_for_event returned a non-abort event")
    };
    assert_eq!(aborted.reason, TurnAbortReason::Interrupted);
    assert_eq!(responses.requests().len(), 2);
    assert!(
        !output_file.exists(),
        "Guardian-denied cyber-model command unexpectedly executed"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_review_session_does_not_inherit_legacy_notify() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let approval_policy = AskForApproval::OnRequest;
    let sandbox_policy = SandboxPolicy::WorkspaceWrite {
        writable_roots: vec![],
        network_access: false,
        exclude_tmpdir_env_var: true,
        exclude_slash_tmp: true,
    };

    let notify_dir = TempDir::new()?;
    let notify_script = notify_dir.path().join("notify.sh");
    codex_utils_cargo_bin::write_executable(
        &notify_script,
        r#"#!/bin/bash
set -e
payload_path="$(dirname "${0}")/notify.jsonl"
printf '%s\n' "${@: -1}" >> "${payload_path}""#,
    )?;
    let notify_file = notify_dir.path().join("notify.jsonl");
    let notify_script_str = notify_script.to_str().unwrap().to_string();
    let sandbox_policy_for_config = sandbox_policy.clone();

    let mut builder = test_codex().with_config(move |config| {
        config.notify = Some(vec![notify_script_str]);
        config.permissions.approval_policy = Constrained::allow_any(approval_policy);
        config.workspace_roots_explicit = false;
        let permission_profile = PermissionProfile::from_legacy_sandbox_policy_for_cwd(
            &sandbox_policy_for_config,
            config.cwd.as_path(),
        );
        config
            .permissions
            .can_set_permission_profile(&permission_profile)
            .expect("set permission profile");
        config
            .permissions
            .set_workspace_roots(vec![config.cwd.clone()]);
        config
            .permissions
            .set_permission_profile(permission_profile)
            .expect("set permission profile");
        config.workspace_roots = config.permissions.workspace_roots().to_vec();
    });
    let test = builder.build(&server).await?;

    let output_file = test.cwd.path().join("guardian-review-notify.txt");
    let command = format!("printf guardian-approved > {}", output_file.display());
    let tool_args = json!({
        "cmd": command,
        "yield_time_ms": 1_000_u64,
        "sandbox_permissions": SandboxPermissions::RequireEscalated,
        "justification": "Exercise Guardian approval routing.",
    });
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-parent-tool"),
                ev_function_call(
                    "exec-call",
                    "exec_command",
                    &serde_json::to_string(&tool_args)?,
                ),
                ev_completed("resp-parent-tool"),
            ]),
            sse(vec![
                ev_response_created("resp-guardian-review"),
                ev_assistant_message(
                    "msg-guardian-review",
                    &json!({
                        "risk_level": "low",
                        "user_authorization": "high",
                        "outcome": "allow",
                        "rationale": "The command writes a marker file in the workspace.",
                    })
                    .to_string(),
                ),
                ev_completed("resp-guardian-review"),
            ]),
            sse(vec![
                ev_response_created("resp-parent-done"),
                ev_assistant_message("msg-parent-done", "done"),
                ev_completed("resp-parent-done"),
            ]),
        ],
    )
    .await;

    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "run a command that requires Guardian review".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(local_requests(test.config.cwd.clone())),
                approval_policy: Some(approval_policy),
                approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
                sandbox_policy: Some(sandbox_policy),
                ..Default::default()
            }),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let guardian_request = responses
        .requests()
        .into_iter()
        .find(|request| request.body_contains_text("Exercise Guardian approval routing."))
        .expect("expected Guardian review request");
    assert!(guardian_request.body_contains_text(&command));

    fs_wait::wait_for_path_exists(&notify_file, Duration::from_secs(5)).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let notify_payload_raw = tokio::fs::read_to_string(&notify_file).await?;
    let payloads: Vec<Value> = notify_payload_raw
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<std::result::Result<_, _>>()?;

    assert_eq!(
        payloads.len(),
        1,
        "unexpected notify payloads: {payloads:?}"
    );
    assert_eq!(
        payloads[0]["input-messages"],
        json!(["run a command that requires Guardian review"])
    );
    assert_eq!(payloads[0]["last-assistant-message"], json!("done"));
    assert!(
        !notify_payload_raw.contains(
            "The following is the Codex agent history whose request action you are assessing."
        ),
        "Guardian review transcript leaked into legacy notify payload: {notify_payload_raw}"
    );
    assert_eq!(fs::read_to_string(&output_file)?, "guardian-approved");

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn yielded_code_mode_denials_interrupt_the_servicing_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = start_mock_server().await;
    let mut builder = test_codex()
        .with_model_info_override("gpt-5.4", |model| {
            model.tool_mode = Some(codex_protocol::openai_models::ToolMode::CodeMode);
            model.experimental_supported_tools = vec!["test_sync_tool".to_string()];
        })
        .with_config(|config| {
            config.features.enable(Feature::CodeMode).unwrap();
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
        });
    let mut test = builder.build_with_auto_env(&server).await?;
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory("test", "test", "1", Default::default()).with_runtime_reader(),
    )?;
    let mut options = test.start_thread_options().await;
    options.history_mode = Some(codex_protocol::protocol::ThreadHistoryMode::Legacy);
    options.thread_extension_init.insert(metrics.clone());
    let thread = test.thread_manager.start_thread(options).await?;
    test.codex.shutdown_and_wait().await?;
    test.codex = thread.thread;
    let barrier = r#"await tools.test_sync_tool({barrier: {
        id: "guardian-origin", participants: 2, timeout_ms: 60000
    }});"#;
    let code = format!(
        r#"// @exec: {{"yield_time_ms": 1}}
{barrier}
for (let index = 0; index < 6; index++) {{
    try {{
        text(await tools.exec_command({{
            cmd: `echo review-${{index}}`,
            sandbox_permissions: "require_escalated",
            justification: "Exercise originating-cell Guardian reviews."
        }}));
    }} catch (error) {{
        text(String(error));
    }}
}}
"#
    );
    core_test_support::responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("origin-a"),
            core_test_support::responses::ev_custom_tool_call("cell-a", "exec", &code),
            ev_completed("origin-a"),
        ]),
    )
    .await;
    let yielded = core_test_support::responses::mount_sse_once(
        &server,
        sse(vec![ev_completed("a-finished")]),
    )
    .await;
    test.submit_text_turn("Start A and leave its cell running.")
        .await?;
    let output = yielded.single_request().custom_tool_call_output("cell-a");
    let text = output["output"]
        .as_str()
        .or_else(|| output["output"][0]["text"].as_str())
        .context("A should return text")?;
    let cell_id = text
        .strip_prefix("Script running with cell ID ")
        .and_then(|text| text.lines().next())
        .context("A should yield a running cell")?
        .to_string();

    core_test_support::responses::mount_sse_once(
        &server,
        sse(vec![
            core_test_support::responses::ev_custom_tool_call("cell-b", "exec", barrier),
            ev_completed("b-started"),
        ]),
    )
    .await;
    let mut reviews = Vec::new();
    // An approval resets B's consecutive count; only the final three denials interrupt it.
    for outcome in ["deny", "deny", "allow", "deny", "deny", "deny"] {
        reviews.push(
            core_test_support::responses::mount_sse_once_match(
                &server,
                wiremock::matchers::body_partial_json(json!({
                    "client_metadata": {"x-openai-subagent": "guardian"}
                })),
                sse(vec![
                    ev_assistant_message(
                        "review",
                        &json!({
                            "risk_level": if outcome == "allow" { "low" } else { "high" },
                            "user_authorization": "high", "outcome": outcome,
                            "rationale": "Test decision for the delayed cell.",
                        })
                        .to_string(),
                    ),
                    ev_completed("review-done"),
                ]),
            )
            .await,
        );
    }
    core_test_support::responses::mount_sse_once(
        &server,
        sse(vec![
            ev_function_call(
                "wait-a",
                "wait",
                &json!({
                    "cell_id": cell_id, "yield_time_ms": 60000,
                })
                .to_string(),
            ),
            ev_completed("b-wait"),
        ]),
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Run B and wait for A.".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let mut active_id = None;
    let mut warning_id = None;
    loop {
        let event =
            tokio::time::timeout(Duration::from_secs(60), test.codex.next_event()).await??;
        match event.msg {
            EventMsg::TurnStarted(_) => active_id = Some(event.id),
            EventMsg::GuardianWarning(warning)
                if warning.message.contains("too many approval requests") =>
            {
                assert!(
                    warning
                        .message
                        .contains("3 consecutive, 5 in the last 50 reviews"),
                    "{}",
                    warning.message
                );
                warning_id = Some(event.id);
            }
            EventMsg::TurnAborted(aborted) => {
                assert_eq!(aborted.reason, TurnAbortReason::Interrupted);
                assert_eq!(Some(event.id), active_id);
                break;
            }
            EventMsg::TurnComplete(_) => panic!("B must be interrupted by A's denials"),
            _ => {}
        }
    }
    assert!(active_id.is_some());
    assert_eq!(warning_id, active_id);
    for review in reviews {
        assert_eq!(
            review
                .requests()
                .iter()
                .filter(
                    |request| request.body_json()["client_metadata"]["x-openai-subagent"]
                        == "guardian"
                )
                .count(),
            1
        );
    }
    test.codex.shutdown_and_wait().await?;
    let mut samples = guardian_blocking_samples(&metrics, "outcome")?;
    assert_eq!(samples.remove("completed"), Some(0.0));
    assert!(samples.remove("aborted").unwrap() > 0.0);
    assert!(samples.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_blocking_follows_a_pending_review_across_turns() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let code = r#"// @exec: {"yield_time_ms": 1}
text(await tools.exec_command({
    cmd: "echo spanning-review",
    sandbox_permissions: "require_escalated",
    justification: "Keep a Guardian review pending across turns."
}));"#;
    let (finish_a, a_gate) = tokio::sync::oneshot::channel();
    let (finish_review, review_gate) = tokio::sync::oneshot::channel();
    let chunk = |gate, events| StreamingSseChunk {
        gate,
        body: sse(events),
    };
    let (streaming, _) = start_streaming_sse_server(vec![
        vec![
            chunk(
                /*gate*/ None,
                vec![
                    ev_response_created("a"),
                    ev_custom_tool_call("cell-a", "exec", code),
                ],
            ),
            chunk(Some(a_gate), vec![ev_completed("a")]),
        ],
        vec![chunk(
            Some(review_gate),
            vec![
                ev_response_created("review"),
                ev_assistant_message("assessment", r#"{"outcome":"deny"}"#),
                ev_completed("review"),
            ],
        )],
        vec![chunk(/*gate*/ None, vec![ev_completed("a-finished")])],
        vec![chunk(
            /*gate*/ None,
            vec![
                ev_function_call("wait-a", "wait", r#"{"cell_id":"1","yield_time_ms":60000}"#),
                ev_completed("b"),
            ],
        )],
        vec![chunk(/*gate*/ None, vec![ev_completed("b-finished")])],
    ])
    .await;
    let server = start_mock_server().await;
    let base_url = format!("{}/v1", streaming.uri());
    let mut builder = test_codex().with_config(move |config| {
        config.features.enable(Feature::CodeMode).unwrap();
        config
            .features
            .disable(Feature::EnableRequestCompression)
            .unwrap();
        config.model_provider.base_url = Some(base_url);
        config.model_provider.supports_websockets = false;
        config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
        config.approvals_reviewer = ApprovalsReviewer::AutoReview;
    });
    for model in ["gpt-5.2", "gpt-5.4"] {
        builder = builder.with_model_info_override(model, |info| {
            info.tool_mode = Some(codex_protocol::openai_models::ToolMode::CodeMode);
        });
    }
    let mut test = builder
        .with_model("gpt-5.4")
        .build_with_auto_env(&server)
        .await?;
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory("test", "test", "1", Default::default()).with_runtime_reader(),
    )?;
    let mut options = test.start_thread_options().await;
    options.history_mode = Some(codex_protocol::protocol::ThreadHistoryMode::Legacy);
    options.thread_extension_init.insert(metrics.clone());
    let thread = test.thread_manager.start_thread(options).await?;
    test.codex.shutdown_and_wait().await?;
    test.codex = thread.thread;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Start A and leave its cell running.".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    // The review has reached its backend before A is allowed to finish.
    streaming.wait_for_request_count(/*count*/ 2).await;
    finish_a.send(()).unwrap();
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = streaming.requests().await;
    let yielded: Value = serde_json::from_slice(&requests[2])?;
    let output = yielded["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["call_id"] == "cell-a" && item["type"] == "custom_tool_call_output")
        .unwrap();
    assert!(
        output["output"]
            .to_string()
            .contains("Script running with cell ID 1"),
        "{output}"
    );

    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "Wait for A's cell.".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                model: Some("gpt-5.2".into()),
                ..Default::default()
            }),
        )
        .await?;
    // B is active while the same review is still blocked on its response gate.
    streaming.wait_for_request_count(/*count*/ 4).await;
    finish_review.send(()).unwrap();
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.codex.shutdown_and_wait().await?;
    let samples = guardian_blocking_samples(&metrics, "model")?;
    assert_eq!(samples.len(), 2);
    assert!(samples["gpt-5.4"] > 0.0);
    assert!(samples["gpt-5.2"] > 0.0);
    streaming.shutdown().await;
    Ok(())
}

const SEND_MESSAGE_ARGS: &str = r#"{"target":"/root/missing","message":"Confirm receipt."}"#;

#[test_case(MultiAgentVersion::V2, "send_message", SEND_MESSAGE_ARGS, true; "v2 send enabled")]
#[test_case(MultiAgentVersion::V2, "send_message", SEND_MESSAGE_ARGS, false; "v2 send disabled")]
#[test_case(MultiAgentVersion::V3, "stop_agent", r#"{"target":"/root/missing"}"#, true; "v3 stop enabled")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recorded_native_agent_review_requires_live_registration(
    version: MultiAgentVersion,
    name: &str,
    arguments: &str,
    enabled: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let recorder = Arc::new(RecordingToolLifecycleContributor::default());
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.tool_lifecycle_contributor(recorder.clone());
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_model_info_override("gpt-5.5", move |model| {
            model.multi_agent_version = Some(version);
        })
        .with_config(move |config| {
            for feature in [Feature::Collab, Feature::MultiAgentV2] {
                config
                    .features
                    .enable(feature)
                    .expect("enable multi-agent tools");
            }
            config
                .features
                .set_enabled(Feature::GuardianNativeMultiAgentHistory, enabled)
                .expect("set the native agent review flag");
            config.multi_agent_v2.tool_namespace = Some("collaboration".to_owned());
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
        })
        .build_with_auto_env(&server)
        .await?;
    let verdict = r#"{"outcome":"allow","risk_level":"low","user_authorization":"high","rationale":"Requested action."}"#;
    let mock = core_test_support::responses::mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("assessment", verdict),
            ev_completed("review"),
        ]),
    )
    .await;
    let call = json!({
        "type": "function_call",
        "namespace": "collaboration",
        "name": name,
        "call_id": "recorded-call",
        "arguments": arguments,
        "encrypted_function_args": [],
    });
    let result = test
        .codex
        .review_recorded_call(
            &serde_json::from_value(call.clone())?,
            RecordedReviewMode::Transcript {
                root_evidence: None,
            },
            &tokio_util::sync::CancellationToken::new(),
        )
        .await;
    if enabled {
        let result = result?;
        assert_eq!(result.call_id, "recorded-call");
        assert_eq!(result.assessment.rationale, "Requested action.");
        let calls = mock.single_request().inputs_of_type("function_call");
        let [reviewed] = calls.as_slice() else {
            panic!("expected one reviewed function call, got {calls:?}");
        };
        for (field, expected) in call
            .as_object()
            .expect("recorded call must be a JSON object")
        {
            assert_eq!(&reviewed[field.as_str()], expected, "{field}");
        }
    } else {
        let error = result.expect_err("disabled native review must reject the call");
        assert!(matches!(
            error.details(),
            CodexErrorDetails::InvalidRequest(message) if message == "unsupported tool for direct review"
        ));
        assert!(mock.requests().is_empty());
    }
    assert!(
        recorder
            .call_ids
            .lock()
            .expect("tool start recorder lock should not be poisoned")
            .is_empty()
    );
    Ok(())
}
