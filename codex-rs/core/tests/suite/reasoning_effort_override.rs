//! Trusted reasoning-effort updates follow surviving history and the next turn's selected settings.

use codex_config::test_support::CloudConfigBundleFixture;
use codex_core::ForkSnapshot;
use codex_core::RecoverTurnRequest;
use codex_core::RequestCountry;
use codex_core::StartIfIdleSubmission;
use codex_core::StartThreadOptions;
use codex_core::SuspendTurnOutcome;
use codex_core::TurnInput;
use codex_core::TurnInputRequest;
use codex_core::TurnInputSubmission;
use codex_core::config::Config;
use codex_features::Feature;
use codex_history::ResponseItemEnvelope;
use codex_history::RolloutItem;
use codex_login::CodexAuth;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InternalSessionSource;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::responses::ResponsesRequest;
use core_test_support::skip_if_no_network;
use core_test_support::submit_thread_settings;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use test_case::test_case;
use wiremock::ResponseTemplate;

pub(super) fn override_builder() -> TestCodexBuilder {
    test_codex()
        .with_model_info_override("gpt-5.4", |model| {
            model.use_responses_lite = true;
            model.supports_reasoning_effort_updates = true;
        })
        .with_config(|config| {
            config.model_reasoning_effort = Some(ReasoningEffort::Medium);
        })
}

fn effort_updates(request: &ResponsesRequest) -> Vec<Value> {
    request
        .input()
        .into_iter()
        .filter(|item| item["type"] == "configuration_update")
        .collect()
}

pub(super) fn effort_update(effort: ReasoningEffort) -> Value {
    serde_json::json!({
        "type": "configuration_update",
        "reasoning": {"effort": effort},
    })
}

fn message(role: &str, text: &str) -> Value {
    serde_json::json!({
        "type": "message",
        "role": role,
        "content": [{"type": "input_text", "text": text}],
    })
}

pub(super) async fn prediction_fork_requests() -> anyhow::Result<Vec<ResponsesRequest>> {
    let server = responses::start_mock_server().await;
    let mut mocks = Vec::new();
    for id in ["parent-high", "parent-low", "child-medium", "parent-medium"] {
        mocks.push(
            responses::mount_sse_once(
                &server,
                responses::sse(vec![
                    responses::ev_reasoning_item(
                        &format!("reasoning-{id}"),
                        &["Keep the existing context."],
                        &["Continue from the previous response."],
                    ),
                    responses::ev_assistant_message(&format!("answer-{id}"), "Ready to continue."),
                    responses::ev_completed(id),
                ]),
            )
            .await,
        );
    }
    let mut test = override_builder()
        .with_config(|config| {
            config.workspace_roots = vec![config.cwd.clone()];
            config.model_reasoning_effort = Some(ReasoningEffort::High);
            // The child's first turn must preserve the pin even without startup prewarm.
            config.model_provider.supports_websockets = false;
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("first parent turn").await?;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::Low)),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("second parent turn").await?;
    let parent = Arc::clone(&test.codex);
    parent.flush_rollout().await?;
    let (mut options, settings) = test
        .thread_manager
        .fork_options_from_parent(test.session_configured.thread_id)
        .await?;
    options.config.ephemeral = true;
    options.thread_source = Some(ThreadSource::Feature("composer_predictions".to_string()));
    let child = test
        .thread_manager
        .fork_legacy_thread(
            ForkSnapshot::Interrupted,
            options,
            parent.rollout_path().expect("parent rollout path"),
        )
        .await?;
    child.thread.restore_thread_settings(settings).await?;
    assert_eq!(
        child.thread.config_snapshot().await.collaboration_mode,
        parent.config_snapshot().await.collaboration_mode,
    );
    for thread in [child.thread, parent] {
        test.codex = thread;
        submit_thread_settings(
            &test.codex,
            ThreadSettingsOverrides {
                effort: Some(Some(ReasoningEffort::Medium)),
                ..Default::default()
            },
        )
        .await?;
        test.submit_text_turn("continue identically").await?;
    }
    let requests = mocks
        .iter()
        .map(responses::ResponseMock::single_request)
        .collect::<Vec<_>>();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.body_json()["reasoning"]["effort"].clone())
            .collect::<Vec<_>>(),
        vec![Value::from("high"); 4],
    );
    assert_eq!(
        effort_updates(&requests[2]),
        vec![
            effort_update(ReasoningEffort::High),
            effort_update(ReasoningEffort::Low),
            effort_update(ReasoningEffort::Medium),
        ],
    );
    let comparable = |index: usize| {
        let mut body = requests[index].body_json();
        body.as_object_mut()
            .expect("request body")
            .remove("client_metadata");
        responses::strip_response_item_ids_from_json(responses::strip_metadata_from_json(body))
    };
    assert_eq!(comparable(2), comparable(3));
    Ok(requests)
}

#[test_case(Some(ReasoningEffort::Low); "selected effort")]
#[test_case(None; "model default")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prediction_fork_pins_effort_from_parent_with_overrides_disabled(
    parent_effort: Option<ReasoningEffort>,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let mock = responses::mount_sse_sequence(
        &server,
        ["parent-high", "parent-low", "child-medium"]
            .into_iter()
            .map(|id| responses::sse(vec![responses::ev_completed(id)]))
            .collect(),
    )
    .await;
    let mut test = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model_info_override("gpt-5.4", |model| {
            model.use_responses_lite = true;
            model.supports_reasoning_effort_updates = true;
            model.default_reasoning_level = Some(ReasoningEffort::Low);
        })
        .with_request_country(RequestCountry::from_iso_code("US")?)
        .with_config(|config| {
            config
                .features
                .disable(Feature::ReasoningEffortOverride)
                .expect("disable reasoning effort overrides");
            config.model_reasoning_effort = Some(ReasoningEffort::High);
            config.model_provider.supports_websockets = false;
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("first parent turn").await?;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            effort: Some(parent_effort),
            request_country: Some(RequestCountry::from_iso_code("DE")?),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("second parent turn").await?;
    test.codex.flush_rollout().await?;
    let (mut options, settings) = test
        .thread_manager
        .fork_options_from_parent(test.session_configured.thread_id)
        .await?;
    options.config.ephemeral = true;
    options
        .config
        .features
        .enable(Feature::ReasoningEffortOverride)?;
    options.thread_source = Some(ThreadSource::Feature("composer_predictions".to_string()));
    let child = test
        .thread_manager
        .fork_legacy_thread(
            ForkSnapshot::Interrupted,
            options,
            test.codex.rollout_path().expect("parent rollout path"),
        )
        .await?;
    child.thread.restore_thread_settings(settings).await?;
    test.codex = child.thread;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::Medium)),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("child turn").await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests
            .iter()
            .map(|request| request.body_json().get("request_country").cloned())
            .collect::<Vec<_>>(),
        vec![
            Some(Value::from("US")),
            Some(Value::from("DE")),
            Some(Value::from("DE"))
        ]
    );
    assert_eq!(requests[0].body_json()["reasoning"]["effort"], "high");
    assert_eq!(requests[1].body_json()["reasoning"]["effort"], "low");
    assert!(effort_updates(&requests[1]).is_empty());
    assert_eq!(
        effort_updates(&requests[2]),
        vec![effort_update(ReasoningEffort::Medium)],
    );
    let comparable = |index: usize| {
        let mut body = requests[index].body_json();
        body.as_object_mut()
            .expect("request body")
            .remove("client_metadata");
        responses::strip_response_item_ids_from_json(responses::strip_metadata_from_json(body))
    };
    let parent = comparable(1);
    let mut child = comparable(2);
    let child_input = child["input"].as_array_mut().expect("child input");
    assert_eq!(
        child_input.pop(),
        Some(effort_update(ReasoningEffort::Medium))
    );
    assert_eq!(child_input.pop(), Some(message("user", "child turn")));
    assert_eq!(child, parent);
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkerOverrides {
    Enabled,
    Disabled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkerHistory {
    Persisted,
    Ephemeral,
}

#[test_case(SessionSource::Internal(InternalSessionSource::Guardian), ThreadSource::GuardianReview, WorkerHistory::Persisted, WorkerOverrides::Disabled; "internal guardian")]
#[test_case(SessionSource::SubAgent(SubAgentSource::Other("guardian".to_string())), ThreadSource::GuardianReview, WorkerHistory::Persisted, WorkerOverrides::Disabled; "legacy guardian")]
#[test_case(SessionSource::Internal(InternalSessionSource::MemoryConsolidation), ThreadSource::MemoryConsolidation, WorkerHistory::Persisted, WorkerOverrides::Disabled; "memory consolidation")]
#[test_case(SessionSource::SubAgent(SubAgentSource::MemoryConsolidation), ThreadSource::MemoryConsolidation, WorkerHistory::Persisted, WorkerOverrides::Disabled; "legacy memory consolidation")]
#[test_case(SessionSource::Cli, ThreadSource::Feature("thread_title".to_string()), WorkerHistory::Ephemeral, WorkerOverrides::Disabled; "ephemeral thread title")]
#[test_case(SessionSource::Cli, ThreadSource::Feature("thread_title".to_string()), WorkerHistory::Persisted, WorkerOverrides::Enabled; "persisted thread title")]
#[test_case(SessionSource::Cli, ThreadSource::Feature("system".to_string()), WorkerHistory::Ephemeral, WorkerOverrides::Enabled; "other ephemeral thread")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_reasoning_overrides_follow_effective_client_policy(
    session_source: SessionSource,
    thread_source: ThreadSource,
    history: WorkerHistory,
    overrides: WorkerOverrides,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let mut mocks = Vec::new();
    for id in ["parent-medium", "parent-high", "worker-low", "worker-high"] {
        mocks.push(
            responses::mount_sse_once(&server, responses::sse(vec![responses::ev_completed(id)]))
                .await,
        );
    }
    let mut test = override_builder()
        .with_cloud_config_bundle(
            CloudConfigBundleFixture::loader_with_enterprise_requirement(
                "[features]\nreasoning_effort_override = true\n",
            ),
        )
        .with_config(|config| config.model_provider.supports_websockets = false)
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("first parent turn").await?;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::High)),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("second parent turn").await?;
    let parent = Arc::clone(&test.codex);
    parent.shutdown_and_wait().await?;

    // Fork real parent history while managed requirements keep the feature enabled.
    let mut config = test.config.clone();
    config.ephemeral = history == WorkerHistory::Ephemeral;
    assert!(config.features.enabled(Feature::ReasoningEffortOverride));
    let mut options = StartThreadOptions::new(config);
    options.session_source = Some(session_source);
    options.thread_source = Some(thread_source);
    let forked = test
        .thread_manager
        .fork_legacy_thread(
            ForkSnapshot::Interrupted,
            options,
            parent.rollout_path().expect("parent rollout path"),
        )
        .await?;
    test.codex = forked.thread;
    test.session_configured = forked.session_configured;
    for effort in [ReasoningEffort::Low, ReasoningEffort::High] {
        submit_thread_settings(
            &test.codex,
            ThreadSettingsOverrides {
                effort: Some(Some(effort)),
                ..Default::default()
            },
        )
        .await?;
        test.submit_text_turn("perform the worker task").await?;
    }
    test.codex.shutdown_and_wait().await?;

    let requests = mocks
        .iter()
        .map(responses::ResponseMock::single_request)
        .collect::<Vec<_>>();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.body_json()["reasoning"]["effort"].clone())
            .collect::<Vec<_>>(),
        vec![
            Value::from("medium"),
            Value::from("medium"),
            Value::from("low"),
            Value::from(if overrides == WorkerOverrides::Enabled {
                "low"
            } else {
                "high"
            }),
        ],
    );
    let inherited_updates = vec![
        effort_update(ReasoningEffort::Medium),
        effort_update(ReasoningEffort::High),
    ];
    let mut worker_updates = inherited_updates.clone();
    let expected_worker_requests = if overrides == WorkerOverrides::Enabled {
        worker_updates.push(effort_update(ReasoningEffort::Low));
        let first = worker_updates.clone();
        worker_updates.push(effort_update(ReasoningEffort::High));
        vec![first, worker_updates.clone()]
    } else {
        vec![vec![], vec![]]
    };
    assert_eq!(
        requests.iter().map(effort_updates).collect::<Vec<_>>(),
        [
            vec![
                vec![effort_update(ReasoningEffort::Medium)],
                inherited_updates.clone(),
            ],
            expected_worker_requests
        ]
        .concat(),
    );
    // Fixed-effort workers neither append updates nor erase inherited live or durable history.
    for (thread, expected) in [(&parent, inherited_updates), (&test.codex, worker_updates)] {
        let context_updates = thread
            .conversation_history_snapshot()
            .await
            .items()
            .filter(|item| matches!(item, ResponseItem::ConfigurationUpdate { .. }))
            .map(|item| serde_json::to_value(item).expect("serialize context update"))
            .collect::<Vec<_>>();
        assert_eq!(context_updates, expected);
        if thread.config_snapshot().await.ephemeral {
            continue;
        }
        let saved_updates = thread
            .load_history(/*include_archived*/ false)
            .await?
            .items
            .into_iter()
            .filter_map(|item| match item {
                RolloutItem::ResponseItem(ResponseItemEnvelope {
                    item: item @ ResponseItem::ConfigurationUpdate { .. },
                    ..
                }) => Some(serde_json::to_value(item).expect("serialize saved update")),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(saved_updates, expected);
    }
    Ok(())
}

#[test_case(ReasoningEffort::High; "same effort")]
#[test_case(ReasoningEffort::Medium; "changed effort")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_effort_override_recovery_sends_latest_tail_update(
    effort: ReasoningEffort,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    // Keep the turn active without allowing any model output after the update.
    responses::mount_response_once(
        &server,
        responses::sse_response(responses::sse(vec![responses::ev_completed("suspended")]))
            .set_delay(Duration::from_secs(/*secs*/ 60)),
    )
    .await;
    let builder = || {
        override_builder().with_config(|config| {
            config.model_reasoning_effort = Some(ReasoningEffort::High);
            // Recovery must work without a prewarm establishing a runtime pin.
            config.model_provider.supports_websockets = false;
        })
    };
    let test = builder().build_with_auto_env(&server).await?;
    let submission = test
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "recover this turn".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let TurnInputSubmission::Started { turn_id, .. } = submission else {
        panic!("expected a new turn");
    };
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::RawResponseItem(raw)
            if matches!(&raw.item, ResponseItem::ConfigurationUpdate { .. }))
    })
    .await;
    let thread_settings = test.codex.restorable_thread_settings().await;
    assert_eq!(
        test.codex.suspend_turn_and_shutdown().await?,
        SuspendTurnOutcome::Suspended {
            turn_id: turn_id.clone(),
        },
    );
    let rollout_path = test.codex.rollout_path().expect("rollout path");
    test.thread_manager
        .remove_thread(&test.session_configured.thread_id)
        .await
        .expect("unload suspended thread");

    let recovery_server = responses::start_mock_server().await;
    let mock = responses::mount_sse_once(
        &recovery_server,
        responses::sse(vec![responses::ev_completed("recovered")]),
    )
    .await;
    let cwd = test.config.cwd.clone();
    let mut resume_builder = builder().with_config(move |config| config.cwd = cwd);
    if let Some(url) = test.executor_environment().exec_server_url() {
        resume_builder = resume_builder.with_exec_server_url(url);
    }
    let resumed = resume_builder
        .resume(&recovery_server, Arc::clone(&test.home), rollout_path)
        .await?;
    resumed
        .codex
        .restore_thread_settings(thread_settings)
        .await?;
    assert_eq!(
        resumed
            .codex
            .recover_turn_if_idle(RecoverTurnRequest {
                turn_id: turn_id.clone(),
                thread_settings: ThreadSettingsOverrides {
                    effort: Some(Some(effort.clone())),
                    ..Default::default()
                },
                trace: None,
                prompt_cache_ttl: None,
                cyber_access_program: None,
            })
            .await?,
        StartIfIdleSubmission::Started {
            root_turn_id: turn_id.clone(),
            turn_id
        },
    );
    wait_for_event(&resumed.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let history_efforts = resumed
        .codex
        .conversation_history_snapshot()
        .await
        .items()
        .filter_map(|item| match item {
            ResponseItem::ConfigurationUpdate { reasoning } => Some(reasoning.effort.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut expected_history_efforts = vec![ReasoningEffort::High];
    if effort != ReasoningEffort::High {
        expected_history_efforts.push(effort.clone());
    }
    assert_eq!(history_efforts, expected_history_efforts);

    let request = mock.single_request();
    assert_eq!(
        effort_updates(&request),
        vec![effort_update(effort.clone())]
    );
    assert_eq!(request.input().last(), Some(&effort_update(effort.clone())));
    assert_eq!(
        request.body_json()["reasoning"]["effort"],
        serde_json::to_value(effort)?
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_effort_override_capacity_retry_keeps_latest_adjacent_update()
-> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let first = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("first")]),
    )
    .await;
    let failed = responses::mount_response_once(
        &server,
        ResponseTemplate::new(503)
            .set_body_json(serde_json::json!({"error": {"code": "server_is_overloaded"}})),
    )
    .await;
    let retried = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("retried")]),
    )
    .await;
    let test = override_builder()
        .with_config(|config| {
            config.model_provider.supports_websockets = false;
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(0);
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("establish medium").await?;
    assert_eq!(
        effort_updates(&first.single_request()),
        [effort_update(ReasoningEffort::Medium)]
    );
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "try high".to_string(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                effort: Some(Some(ReasoningEffort::High)),
                ..Default::default()
            }),
        )
        .await?;
    let completed = wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let EventMsg::TurnComplete(completed) = completed else {
        unreachable!("waited for turn completion");
    };
    assert_eq!(
        completed.error.and_then(|error| error.codex_error_info),
        Some(CodexErrorInfo::ServerOverloaded)
    );

    // The app's capacity Retry action uses current settings without adding a user message.
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(Vec::new()).with_thread_settings(
                ThreadSettingsOverrides {
                    effort: Some(Some(ReasoningEffort::Medium)),
                    ..Default::default()
                },
            ),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let request = retried.single_request();
    let mut expected = failed.single_request().input();
    assert_eq!(expected.pop(), Some(effort_update(ReasoningEffort::High)));
    expected.push(effort_update(ReasoningEffort::Medium));
    assert_eq!(request.input(), expected);
    assert_eq!(request.body_json()["reasoning"]["effort"], "medium");
    assert_eq!(
        effort_updates(&request),
        vec![effort_update(ReasoningEffort::Medium); 2]
    );
    let saved_updates = test
        .codex
        .load_history(/*include_archived*/ false)
        .await?
        .items
        .into_iter()
        .filter_map(|item| match item {
            RolloutItem::ResponseItem(ResponseItemEnvelope {
                item: item @ ResponseItem::ConfigurationUpdate { .. },
                ..
            }) => Some(serde_json::to_value(item).expect("serialize saved update")),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        saved_updates,
        [
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::Medium
        ]
        .map(effort_update)
    );
    Ok(())
}

#[test_case(None, vec![], Ok(None); "model without reasoning")]
#[test_case(
    Some(ReasoningEffort::Persistent),
    vec![ReasoningEffort::Persistent, ReasoningEffort::High],
    Ok(Some("high")); "only high available"
)]
#[test_case(
    Some(ReasoningEffort::Persistent),
    vec![ReasoningEffort::High, ReasoningEffort::Medium, ReasoningEffort::Persistent],
    Ok(Some("medium")); "prefer medium"
)]
#[test_case(
    Some(ReasoningEffort::Persistent),
    vec![ReasoningEffort::Persistent],
    Err("no non-persistent reasoning effort"); "only persistent available"
)]
#[tokio::test]
async fn side_chat_resolves_unset_effort_from_model(
    default: Option<ReasoningEffort>,
    supported: Vec<ReasoningEffort>,
    expected: Result<Option<&str>, &str>,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let mut test = test_codex()
        .with_model_info_override("side-test", move |model| {
            model.default_reasoning_level = default;
            model.supports_reasoning_effort_updates = false;
            model.supported_reasoning_levels = supported
                .into_iter()
                .map(|effort| ReasoningEffortPreset {
                    effort,
                    description: String::new(),
                })
                .collect();
        })
        .with_config(|config| config.model_reasoning_effort = None)
        .build_with_auto_env(&server)
        .await?;
    responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("parent")]),
    )
    .await;
    test.submit_text_turn("Parent").await?;
    test.codex.flush_rollout().await?;
    let mut options = test.start_thread_options().await;
    options.thread_source = Some(ThreadSource::Feature(
        ThreadSource::TUI_SIDE_CHAT.to_string(),
    ));
    let fork = test
        .thread_manager
        .fork_legacy_thread(
            ForkSnapshot::Interrupted,
            options,
            test.codex.rollout_path().expect("parent rollout"),
        )
        .await;
    let expected_effort = match expected {
        Ok(effort) => effort,
        Err(message) => {
            let error = fork
                .err()
                .expect("side chat should reject a Persistent-only model");
            assert!(error.to_string().contains(message), "{error}");
            return Ok(());
        }
    };
    test.codex = fork?.thread;
    let mock = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("child")]),
    )
    .await;
    test.submit_text_turn("Side question").await?;
    let body = mock.single_request().body_json();
    assert_eq!(
        body["reasoning"].get("effort"),
        expected_effort.map(Value::from).as_ref()
    );
    Ok(())
}

#[test_case(ThreadSource::Feature(ThreadSource::TUI_SIDE_CHAT.to_string()), "medium"; "side chat")]
#[test_case(ThreadSource::User, "low"; "ordinary fork")]
#[tokio::test]
async fn fork_request_effort_after_switching_to_persistent(
    source: ThreadSource,
    expected_effort: &str,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let mock = responses::mount_sse_sequence(
        &server,
        ["initial", "persistent", "fork"]
            .into_iter()
            .map(|id| responses::sse(vec![responses::ev_completed(id)]))
            .collect(),
    )
    .await;
    let mut test = override_builder().build_with_auto_env(&server).await?;
    test.submit_text_turn("Start at medium").await?;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::Persistent)),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("Continue in persistent mode").await?;
    test.codex.flush_rollout().await?;

    let mut options = test.start_thread_options().await;
    options.thread_source = Some(source);
    options.config.model_reasoning_effort = Some(ReasoningEffort::Low);
    let fork = test
        .thread_manager
        .fork_legacy_thread(
            ForkSnapshot::Interrupted,
            options,
            test.codex.rollout_path().expect("parent rollout"),
        )
        .await?;
    test.codex = fork.thread;
    test.submit_text_turn("Quick question").await?;

    let requests = mock.requests();
    let child = &requests[2];
    assert_eq!(child.body_json()["reasoning"]["effort"], expected_effort);
    let mut expected_updates = effort_updates(&requests[1]);
    expected_updates.push(effort_update(ReasoningEffort::Low));
    assert_eq!(effort_updates(child), expected_updates);
    Ok(())
}

#[test_case(ReasoningEffort::High; "high to persistent and back")]
#[test_case(ReasoningEffort::Persistent; "persistent to high and back")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_effort_override_persistent_transitions(
    initial_effort: ReasoningEffort,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let mut mocks = Vec::new();
    for id in ["first", "changed", "unchanged", "restored"] {
        mocks.push(
            responses::mount_sse_once(&server, responses::sse(vec![responses::ev_completed(id)]))
                .await,
        );
    }
    let high = effort_update(ReasoningEffort::High);
    let disabled = effort_update(ReasoningEffort::Custom("disabled".to_string()));
    let (changed_effort, initial_update, changed_update) =
        if initial_effort == ReasoningEffort::Persistent {
            (ReasoningEffort::High, disabled, high)
        } else {
            (ReasoningEffort::Persistent, high, disabled)
        };
    let test = override_builder().build_with_auto_env(&server).await?;
    for effort in [
        initial_effort.clone(),
        changed_effort.clone(),
        changed_effort,
        initial_effort,
    ] {
        submit_thread_settings(
            &test.codex,
            ThreadSettingsOverrides {
                effort: Some(Some(effort)),
                ..Default::default()
            },
        )
        .await?;
        test.submit_text_turn("continue").await?;
    }
    let requests = mocks
        .iter()
        .map(responses::ResponseMock::single_request)
        .collect::<Vec<_>>();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.body_json()["reasoning"]["effort"].clone())
            .collect::<Vec<_>>(),
        vec![initial_update["reasoning"]["effort"].clone(); requests.len()],
    );
    assert_eq!(
        requests.iter().map(effort_updates).collect::<Vec<_>>(),
        vec![
            vec![initial_update.clone()],
            vec![initial_update.clone(), changed_update.clone()],
            vec![initial_update.clone(), changed_update.clone()],
            vec![initial_update.clone(), changed_update, initial_update],
        ],
    );
    Ok(())
}

#[test_case(true; "responses lite")]
#[test_case(false; "ordinary responses")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_effort_override_preserves_prefix_and_only_appends_on_change(
    use_responses_lite: bool,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let mut mocks = Vec::new();
    for id in ["first", "changed", "unchanged", "lowered"] {
        mocks.push(
            responses::mount_sse_once(&server, responses::sse(vec![responses::ev_completed(id)]))
                .await,
        );
    }
    let test = override_builder()
        .with_model_info_override("gpt-5.4", move |model| {
            model.use_responses_lite = use_responses_lite;
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("first message").await?;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::High)),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("second message").await?;
    test.submit_text_turn("third message").await?;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::Low)),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("fourth message").await?;

    let requests = mocks
        .iter()
        .map(responses::ResponseMock::single_request)
        .collect::<Vec<_>>();
    let inputs = requests
        .iter()
        .map(|request| {
            responses::strip_response_item_ids_from_json(responses::strip_metadata_from_json(
                Value::Array(request.input()),
            ))
            .as_array()
            .expect("input array")
            .clone()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.body_json()["reasoning"]["effort"].clone())
            .collect::<Vec<_>>(),
        vec![Value::from("medium"); requests.len()],
    );
    let cache_keys = requests
        .iter()
        .map(|request| request.body_json()["prompt_cache_key"].clone())
        .collect::<Vec<_>>();
    assert_eq!(cache_keys, vec![cache_keys[0].clone(); requests.len()]);
    assert_eq!(
        inputs[0][inputs[0].len() - 2..],
        [
            message("user", "first message"),
            effort_update(ReasoningEffort::Medium)
        ],
    );
    let mut expected = inputs[0].clone();
    expected.extend([
        message("user", "second message"),
        effort_update(ReasoningEffort::High),
    ]);
    assert_eq!(inputs[1], expected);
    expected.push(message("user", "third message"));
    assert_eq!(inputs[2], expected);
    expected.extend([
        message("user", "fourth message"),
        effort_update(ReasoningEffort::Low),
    ]);
    assert_eq!(inputs[3], expected);
    Ok(())
}

#[test_case(ReasoningEffort::High; "model maps ultra to high")]
#[test_case(ReasoningEffort::Max; "model maps ultra to max")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_effort_override_normalizes_ultra_before_comparing_updates(
    resolved_effort: ReasoningEffort,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let first = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("first")]),
    )
    .await;
    let second = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("second")]),
    )
    .await;
    let model_effort = resolved_effort.clone();
    let test = override_builder()
        .with_model_info_override("gpt-5.4", move |model| {
            model.multi_agent_reasoning_effort = Some(model_effort.clone());
            model.supported_reasoning_levels = vec![ReasoningEffortPreset {
                effort: model_effort,
                description: "Model effort".to_string(),
            }];
        })
        .with_config(|config| config.model_reasoning_effort = Some(ReasoningEffort::Ultra))
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("ultra selection").await?;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            effort: Some(Some(resolved_effort.clone())),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("equivalent explicit effort").await?;
    let requests = [first.single_request(), second.single_request()];
    assert_eq!(
        requests.each_ref().map(effort_updates),
        [
            vec![effort_update(resolved_effort.clone())],
            vec![effort_update(resolved_effort.clone())],
        ]
    );
    assert_eq!(
        requests.map(|request| request.body_json()["reasoning"]["effort"].clone()),
        [
            serde_json::to_value(&resolved_effort)?,
            serde_json::to_value(&resolved_effort)?
        ]
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum PrewarmStartup {
    New,
    Resume,
    Fork,
}

#[test_case(true, PrewarmStartup::New; "new thread feature enabled")]
#[test_case(false, PrewarmStartup::New; "new thread feature disabled")]
#[test_case(true, PrewarmStartup::Resume; "resumed thread feature enabled")]
#[test_case(false, PrewarmStartup::Resume; "resumed thread feature disabled")]
#[test_case(true, PrewarmStartup::Fork; "forked thread feature enabled")]
#[test_case(false, PrewarmStartup::Fork; "forked thread feature disabled")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_effort_override_websocket_prewarm_preserves_baseline(
    feature_enabled: bool,
    startup: PrewarmStartup,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let websocket = responses::start_websocket_server(vec![vec![
        vec![
            responses::ev_response_created("warmup"),
            responses::ev_completed("warmup"),
        ],
        vec![
            responses::ev_response_created("first"),
            responses::ev_completed("first"),
        ],
    ]])
    .await;
    let base_url = format!("{}/v1", websocket.uri());
    let configure_prewarm = move |config: &mut Config| {
        config.model_provider.base_url = Some(base_url.clone());
        config.model_provider.supports_websockets = true;
        config
            .features
            .set_enabled(Feature::ReasoningEffortOverride, feature_enabled)
            .expect("configure reasoning effort overrides");
    };
    let mut builder = override_builder().with_config(configure_prewarm.clone());
    let test = if !matches!(startup, PrewarmStartup::New) {
        let previous_mock = responses::mount_sse_once(
            &server,
            responses::sse(vec![responses::ev_completed("previous")]),
        )
        .await;
        let mut previous = override_builder()
            .with_config(|config| {
                config
                    .features
                    .disable(Feature::ReasoningEffortOverride)
                    .expect("disable reasoning effort overrides for source history");
                config.model_provider.supports_websockets = false;
            })
            .build_with_auto_env(&server)
            .await?;
        previous.submit_text_turn("previous turn").await?;
        assert_eq!(
            previous_mock
                .single_request()
                .message_input_texts("user")
                .last()
                .map(String::as_str),
            Some("previous turn"),
        );
        if matches!(startup, PrewarmStartup::Fork) {
            previous.codex.shutdown_and_wait().await?;
            let mut config = previous.config.clone();
            configure_prewarm(&mut config);
            let forked = previous
                .thread_manager
                .fork_legacy_thread(
                    ForkSnapshot::Interrupted,
                    codex_core::StartThreadOptions::new(config.clone()),
                    previous.codex.rollout_path().expect("rollout path"),
                )
                .await?;
            previous.codex = forked.thread;
            previous.session_configured = forked.session_configured;
            previous.config = config;
            previous
        } else {
            builder.restart(&server, &previous).await?
        }
    } else {
        builder.build_with_auto_env(&server).await?
    };
    let warmup = tokio::time::timeout(
        std::time::Duration::from_secs(/*secs*/ 10),
        websocket.wait_for_request(/*connection_index*/ 0, /*request_index*/ 0),
    )
    .await?;
    assert_eq!(warmup.body_json()["generate"], false);
    assert_eq!(warmup.body_json()["reasoning"]["effort"], "medium");
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::High)),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("first message after changing effort")
        .await?;

    let connection = websocket.single_connection();
    assert_eq!(connection.len(), 2);
    let first = connection[1].body_json();
    let updates = first["input"]
        .as_array()
        .expect("first turn input")
        .iter()
        .filter(|item| item["type"] == "configuration_update")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        (first["reasoning"]["effort"].clone(), updates),
        if feature_enabled {
            (
                Value::from("medium"),
                vec![effort_update(ReasoningEffort::High)],
            )
        } else {
            (Value::from("high"), Vec::new())
        },
    );
    websocket.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_effort_override_websocket_appends_then_replays_after_reconnect()
-> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let websocket = responses::start_websocket_server(vec![
        vec![
            vec![
                responses::ev_response_created("warmup"),
                responses::ev_completed("warmup"),
            ],
            vec![
                responses::ev_response_created("first"),
                responses::ev_completed("first"),
            ],
            vec![
                responses::ev_response_created("changed"),
                responses::ev_completed("changed"),
            ],
            vec![
                responses::ev_response_created("coalesced"),
                responses::ev_completed("coalesced"),
            ],
            vec![
                responses::ev_response_created("continued"),
                responses::ev_completed("continued"),
            ],
        ],
        vec![vec![
            responses::ev_response_created("replayed"),
            responses::ev_completed("replayed"),
        ]],
    ])
    .await;
    let base_url = format!("{}/v1", websocket.uri());
    let test = override_builder()
        .with_config(move |config| {
            config.model_provider.base_url = Some(base_url);
            config.model_provider.supports_websockets = true;
        })
        .build_with_auto_env(&server)
        .await?;
    let warmup = tokio::time::timeout(
        std::time::Duration::from_secs(/*secs*/ 10),
        websocket.wait_for_request(/*connection_index*/ 0, /*request_index*/ 0),
    )
    .await?;
    assert_eq!(warmup.body_json()["generate"], false);
    test.submit_text_turn("first message").await?;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::High)),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("changed effort").await?;
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(Vec::new()).with_thread_settings(
                ThreadSettingsOverrides {
                    effort: Some(Some(ReasoningEffort::Low)),
                    ..Default::default()
                },
            ),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.submit_text_turn("unchanged effort after coalescing")
        .await?;
    test.submit_text_turn("unchanged effort after reconnect")
        .await?;

    let connections = websocket.connections();
    assert_eq!(connections.iter().map(Vec::len).collect::<Vec<_>>(), [5, 1]);
    let first = connections[0][1].body_json();
    let changed = connections[0][2].body_json();
    let coalesced = connections[0][3].body_json();
    let continued = connections[0][4].body_json();
    let replayed = connections[1][0].body_json();
    assert_eq!(changed["previous_response_id"], "first");
    assert_eq!(coalesced.get("previous_response_id"), None);
    assert_eq!(continued["previous_response_id"], "coalesced");
    assert_eq!(replayed.get("previous_response_id"), None);
    assert_eq!(
        responses::strip_response_item_ids_from_json(responses::strip_metadata_from_json(
            changed["input"].clone()
        )),
        serde_json::json!([
            message("user", "changed effort"),
            effort_update(ReasoningEffort::High),
        ])
    );
    for full_request in [&coalesced, &replayed] {
        assert_eq!(
            full_request["input"]
                .as_array()
                .expect("full input")
                .iter()
                .filter(|item| item["type"] == "configuration_update")
                .cloned()
                .collect::<Vec<_>>(),
            [effort_update(ReasoningEffort::Low)]
        );
    }
    assert_eq!(
        responses::strip_response_item_ids_from_json(responses::strip_metadata_from_json(
            continued["input"].clone()
        )),
        serde_json::json!([message("user", "unchanged effort after coalescing")]),
    );
    assert_eq!(
        [&first, &changed, &coalesced, &continued, &replayed]
            .map(|body| body["reasoning"]["effort"].clone()),
        ["medium"; 5].map(Value::from),
    );
    websocket.shutdown().await;
    Ok(())
}

#[test_case(OverrideUnavailable::FeatureDisabled; "feature disabled")]
#[test_case(OverrideUnavailable::ModelUnsupported; "unsupported model")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_effort_override_unavailable_filters_websocket_history(
    unavailable: OverrideUnavailable,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let initial_mock = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("initial")]),
    )
    .await;
    let initial = override_builder().build_with_auto_env(&server).await?;
    initial
        .submit_text_turn("before disabling overrides")
        .await?;
    assert_eq!(
        effort_updates(&initial_mock.single_request()),
        vec![effort_update(ReasoningEffort::Medium)]
    );
    let websocket = responses::start_websocket_server(vec![vec![
        vec![
            responses::ev_response_created("warmup"),
            responses::ev_completed("warmup"),
        ],
        vec![
            responses::ev_response_created("resumed"),
            responses::ev_completed("resumed"),
        ],
    ]])
    .await;
    let base_url = format!("{}/v1", websocket.uri());
    let mut builder = unavailable.builder().with_config(move |config| {
        config.model_reasoning_effort = Some(ReasoningEffort::High);
        config.model_provider.base_url = Some(base_url);
        config.model_provider.supports_websockets = true;
    });
    if let Some(url) = initial.executor_environment().exec_server_url() {
        builder = builder.with_exec_server_url(url);
    }
    let test = builder.restart(&server, &initial).await?;
    let warmup = tokio::time::timeout(
        Duration::from_secs(/*secs*/ 10),
        websocket.wait_for_request(/*connection_index*/ 0, /*request_index*/ 0),
    )
    .await?;
    assert_eq!(warmup.body_json()["generate"], false);
    test.submit_text_turn("after disabling overrides").await?;
    let requests = websocket.single_connection();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let body = request.body_json();
        assert_eq!(body["reasoning"]["effort"], "high");
        assert!(
            body["input"]
                .as_array()
                .expect("request input")
                .iter()
                .all(|item| item["type"] != "configuration_update")
        );
    }
    websocket.shutdown().await;
    Ok(())
}

#[derive(Clone, Copy)]
enum OverrideUnavailable {
    FeatureDisabled,
    NonOpenAiProvider,
    ModelUnsupported,
}

impl OverrideUnavailable {
    fn builder(self) -> TestCodexBuilder {
        match self {
            Self::FeatureDisabled => override_builder().with_config(|config| {
                config
                    .features
                    .disable(Feature::ReasoningEffortOverride)
                    .expect("disable overrides");
            }),
            Self::NonOpenAiProvider => override_builder().with_config(|config| {
                config.model_provider.name = "unsupported provider".into();
            }),
            Self::ModelUnsupported => {
                override_builder().with_model_info_override("gpt-5.4", |model| {
                    model.supports_reasoning_effort_updates = false;
                })
            }
        }
    }
}

#[test_case(OverrideUnavailable::FeatureDisabled; "feature disabled")]
#[test_case(OverrideUnavailable::NonOpenAiProvider; "unsupported provider")]
#[test_case(OverrideUnavailable::ModelUnsupported; "unsupported model")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_effort_override_unavailable_uses_request_effort(
    unavailable: OverrideUnavailable,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let first = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("first")]),
    )
    .await;
    let second = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("second")]),
    )
    .await;
    let test = unavailable.builder().build_with_auto_env(&server).await?;
    test.submit_text_turn("first").await?;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::High)),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("second").await?;
    let requests = [first.single_request(), second.single_request()];
    assert_eq!(
        requests.each_ref().map(effort_updates),
        [Vec::<Value>::new(), Vec::new()]
    );
    assert_eq!(
        requests.map(|request| request.body_json()["reasoning"]["effort"].clone()),
        [Value::from("medium"), Value::from("high")],
    );
    Ok(())
}

#[test_case(OverrideUnavailable::FeatureDisabled; "feature disabled")]
#[test_case(OverrideUnavailable::ModelUnsupported; "unsupported model")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_effort_override_unavailable_recovers_saved_history(
    unavailable: OverrideUnavailable,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let reply = |id, text| {
        responses::sse(vec![
            responses::ev_assistant_message(id, text),
            responses::ev_completed(id),
        ])
    };
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            reply("initial", "initial reply"),
            reply("resumed", "resumed reply"),
            responses::sse(vec![
                serde_json::json!({
                    "type": "response.output_item.done",
                    "item": {"type": "compaction", "encrypted_content": "compacted-history"},
                }),
                responses::ev_completed("compact"),
            ]),
            reply("after", "after compaction reply"),
        ],
    )
    .await;
    let initial = override_builder().build_with_auto_env(&server).await?;
    let agent_message = serde_json::from_value(serde_json::json!({
        "type": "agent_message",
        "author": "/root/worker",
        "recipient": "/root",
        "content": [{"type": "input_text", "text": "The worker has finished."}],
    }))?;
    let submission = initial
        .codex
        .start_turn_if_idle(TurnInputRequest::new(TurnInput::ResponseItem(
            agent_message,
        )))
        .await?;
    assert!(matches!(submission, StartIfIdleSubmission::Started { .. }));
    wait_for_event(&initial.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let chatgpt_base_url = format!("{}/backend-api", server.uri());
    let mut builder = unavailable
        .builder()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            config.model_reasoning_effort = Some(ReasoningEffort::High);
            config.chatgpt_base_url = chatgpt_base_url;
        });
    if let Some(url) = initial.executor_environment().exec_server_url() {
        builder = builder.with_exec_server_url(url);
    }
    let resumed = builder.restart(&server, &initial).await?;
    resumed.submit_text_turn("after resume").await?;
    let saved_updates = resumed
        .codex
        .load_history(/*include_archived*/ false)
        .await?
        .items
        .into_iter()
        .filter_map(|item| match item {
            RolloutItem::ResponseItem(ResponseItemEnvelope {
                item: item @ ResponseItem::ConfigurationUpdate { .. },
                ..
            }) => Some(serde_json::to_value(item).expect("serialize saved update")),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(saved_updates, vec![effort_update(ReasoningEffort::Medium)]);
    resumed.codex.submit(Op::Compact).await?;
    wait_for_event(&resumed.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    resumed.submit_text_turn("after compaction").await?;

    let requests = mock.requests();
    assert_eq!(
        requests[1].inputs_of_type("agent_message"),
        requests[0].inputs_of_type("agent_message")
    );
    assert_eq!(requests[1].inputs_of_type("agent_message").len(), 1);
    assert_eq!(
        requests
            .iter()
            .map(|request| (
                request.body_json()["reasoning"]["effort"].clone(),
                effort_updates(request),
            ))
            .collect::<Vec<_>>(),
        [
            (
                Value::from("medium"),
                vec![effort_update(ReasoningEffort::Medium)]
            ),
            (Value::from("high"), Vec::new()),
            (Value::from("high"), Vec::new()),
            (Value::from("high"), Vec::new()),
        ],
    );
    assert!(
        requests[3]
            .input()
            .iter()
            .any(|item| item["type"] == "compaction")
    );
    Ok(())
}

#[test_case(ReasoningEffort::Medium; "same selection")]
#[test_case(ReasoningEffort::High; "changed selection")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_effort_override_model_switch_reestablishes_selected_effort(
    effort: ReasoningEffort,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let first = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("first")]),
    )
    .await;
    let second = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("second")]),
    )
    .await;
    let test = override_builder()
        .with_model_info_override("gpt-5.4", |model| model.comp_hash = None)
        .with_model_info_override("gpt-5.5", |model| {
            model.comp_hash = None;
            model.use_responses_lite = true;
            model.supports_reasoning_effort_updates = true;
        })
        .with_model("gpt-5.4")
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("first model").await?;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            model: Some("gpt-5.5".to_string()),
            effort: Some(Some(effort.clone())),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("second model").await?;
    assert_eq!(
        effort_updates(&first.single_request()),
        [effort_update(ReasoningEffort::Medium)]
    );
    let request = second.single_request();
    assert_eq!(
        effort_updates(&request),
        [
            effort_update(ReasoningEffort::Medium),
            effort_update(effort.clone())
        ]
    );
    assert_eq!(
        serde_json::json!([
            request.body_json()["model"],
            request.body_json()["reasoning"]["effort"]
        ]),
        serde_json::json!(["gpt-5.5", effort])
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_effort_override_unsupported_model_round_trip() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = override_builder()
        .with_model_info_override("gpt-6-astra", |model| {
            model.comp_hash = None;
            model.use_responses_lite = true;
            model.supports_reasoning_effort_updates = true;
        })
        .with_model_info_override("gpt-5.5", |model| {
            model.comp_hash = None;
            // Lite alone is not sufficient: unsupported models must still filter updates.
            model.use_responses_lite = true;
            model.supports_reasoning_effort_updates = false;
        })
        .with_model("gpt-6-astra")
        .build_with_auto_env(&server)
        .await?;
    let turns = [
        ("gpt-6-astra", ReasoningEffort::Medium, "Start at medium."),
        (
            "gpt-6-astra",
            ReasoningEffort::High,
            "Raise effort to high.",
        ),
        (
            "gpt-5.5",
            ReasoningEffort::High,
            "Switch to the unsupported model.",
        ),
        ("gpt-5.5", ReasoningEffort::Low, "Lower effort to low."),
        (
            "gpt-6-astra",
            ReasoningEffort::Low,
            "Return to the supported model.",
        ),
        ("gpt-6-astra", ReasoningEffort::High, "Raise effort again."),
    ];
    let mut requests = Vec::new();
    for (index, (model, effort, prompt)) in turns.iter().enumerate() {
        let id = format!("turn-{index}");
        let mock = responses::mount_sse_once(
            &server,
            responses::sse(vec![
                responses::ev_assistant_message(&id, "Acknowledged."),
                responses::ev_completed(&id),
            ]),
        )
        .await;
        submit_thread_settings(
            &test.codex,
            ThreadSettingsOverrides {
                model: Some((*model).to_string()),
                effort: Some(Some(effort.clone())),
                ..Default::default()
            },
        )
        .await?;
        test.submit_text_turn(prompt).await?;
        requests.push(mock.single_request());
    }
    let initial_updates = vec![
        effort_update(ReasoningEffort::Medium),
        effort_update(ReasoningEffort::High),
    ];
    let mut returned_updates = initial_updates.clone();
    returned_updates.push(effort_update(ReasoningEffort::Low));
    let mut final_updates = returned_updates.clone();
    final_updates.push(effort_update(ReasoningEffort::High));
    assert_eq!(
        requests
            .iter()
            .map(|request| {
                let body = request.body_json();
                (
                    body["model"].clone(),
                    body["reasoning"]["effort"].clone(),
                    effort_updates(request),
                )
            })
            .collect::<Vec<_>>(),
        vec![
            (
                Value::from("gpt-6-astra"),
                Value::from("medium"),
                vec![effort_update(ReasoningEffort::Medium)]
            ),
            (
                Value::from("gpt-6-astra"),
                Value::from("medium"),
                initial_updates
            ),
            (Value::from("gpt-5.5"), Value::from("high"), vec![]),
            (Value::from("gpt-5.5"), Value::from("low"), vec![]),
            (
                Value::from("gpt-6-astra"),
                Value::from("low"),
                returned_updates
            ),
            (
                Value::from("gpt-6-astra"),
                Value::from("low"),
                final_updates.clone()
            ),
        ],
    );
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(
            request
                .message_input_texts("user")
                .into_iter()
                .filter(|text| { turns.iter().any(|(_, _, prompt)| text.as_str() == *prompt) })
                .collect::<Vec<_>>(),
            turns[..=index]
                .iter()
                .map(|(_, _, prompt)| prompt.to_string())
                .collect::<Vec<_>>(),
        );
    }
    test.codex.shutdown_and_wait().await?;
    let saved_updates = test
        .codex
        .load_history(/*include_archived*/ false)
        .await?
        .items
        .into_iter()
        .filter_map(|item| match item {
            RolloutItem::ResponseItem(ResponseItemEnvelope {
                item: item @ ResponseItem::ConfigurationUpdate { .. },
                ..
            }) => Some(serde_json::to_value(item).expect("serialize saved update")),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(saved_updates, final_updates);
    Ok(())
}

#[test_case(ReasoningEffort::High; "unchanged effort")]
#[test_case(ReasoningEffort::Medium; "changed effort")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_effort_override_resume_refreshes_selected_effort(
    effort: ReasoningEffort,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let first = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("first")]),
    )
    .await;
    let second = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("second")]),
    )
    .await;
    let resumed = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("resumed")]),
    )
    .await;
    let test = override_builder().build_with_auto_env(&server).await?;
    test.submit_text_turn("medium turn").await?;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::High)),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("high turn").await?;
    let selected = effort.clone();
    let restarted = override_builder()
        .with_config(move |config| {
            config.model_reasoning_effort = Some(selected);
        })
        .restart(&server, &test)
        .await?;
    restarted.submit_text_turn("after resume").await?;

    assert_eq!(
        [first.single_request(), second.single_request()]
            .map(|request| request.body_json()["reasoning"]["effort"].clone()),
        [Value::from("medium"), Value::from("medium")]
    );
    let request = resumed.single_request();
    assert_eq!(request.body_json()["reasoning"]["effort"], effort.as_str());
    // Even an unchanged selection must refresh the override when replay invalidates the pin.
    assert_eq!(
        effort_updates(&request),
        [
            effort_update(ReasoningEffort::Medium),
            effort_update(ReasoningEffort::High),
            effort_update(effort.clone())
        ]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_effort_override_compaction_fallback_uses_each_models_effort()
-> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let first = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("first")]),
    )
    .await;
    let second = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("second")]),
    )
    .await;
    let compaction = serde_json::json!({
        "type": "compaction", "encrypted_content": "fallback-summary"
    });
    let failure = ResponseTemplate::new(/*s*/ 400).set_body_json(serde_json::json!({
        "error": {"message": "previous model cannot compact this history"}
    }));
    let compactions = responses::mount_response_sequence(
        &server,
        vec![
            failure,
            responses::sse_response(responses::sse(vec![
                serde_json::json!({"type": "response.output_item.done", "item": compaction}),
                responses::ev_completed("fallback"),
            ])),
        ],
    )
    .await;
    let after = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("after")]),
    )
    .await;
    let chatgpt_base_url = format!("{}/backend-api", server.uri());
    let test = override_builder()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model_info_override("gpt-5.4", |model| {
            model.comp_hash = Some("original".to_string());
        })
        .with_model_info_override("gpt-5.2", |model| {
            model.comp_hash = Some("fallback".to_string());
            model.use_responses_lite = true;
            model.supports_reasoning_effort_updates = true;
        })
        .with_model("gpt-5.4")
        .with_config(move |config| {
            config.chatgpt_base_url = chatgpt_base_url;
            config.model_provider.stream_max_retries = Some(0);
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("first").await?;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::High)),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("second").await?;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            model: Some("gpt-5.2".to_string()),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("switch model").await?;

    let compaction_requests = compactions.requests();
    assert_eq!(compaction_requests.len(), 2);
    let requests = [
        first.single_request(),
        second.single_request(),
        compaction_requests[0].clone(),
        compaction_requests[1].clone(),
        after.single_request(),
    ];
    assert_eq!(
        requests.each_ref().map(|request| {
            let body = request.body_json();
            serde_json::json!([body["model"], body["reasoning"]["effort"]])
        }),
        [
            serde_json::json!(["gpt-5.4", "medium"]),
            serde_json::json!(["gpt-5.4", "medium"]),
            serde_json::json!(["gpt-5.4", "medium"]),
            serde_json::json!(["gpt-5.2", "high"]),
            serde_json::json!(["gpt-5.2", "high"]),
        ]
    );
    assert_eq!(
        requests.each_ref().map(effort_updates),
        [
            vec![effort_update(ReasoningEffort::Medium)],
            vec![
                effort_update(ReasoningEffort::Medium),
                effort_update(ReasoningEffort::High)
            ],
            vec![
                effort_update(ReasoningEffort::Medium),
                effort_update(ReasoningEffort::High)
            ],
            vec![
                effort_update(ReasoningEffort::Medium),
                effort_update(ReasoningEffort::High)
            ],
            vec![],
        ]
    );
    Ok(())
}
