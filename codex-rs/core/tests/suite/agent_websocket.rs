use super::agent_control::HostRuntime;
use anyhow::Context;
use anyhow::Result;
use assert_matches::assert_matches;
use codex_core::AgentRuntimeOwnership;
use codex_core::AgentServiceTier;
use codex_core::AgentTurnAdmission;
use codex_core::CodexThreadSettingsOverrides;
use codex_core::InheritedSessionId;
use codex_core::RequestCountry;
use codex_core::SteerSubmission;
use codex_core::ThreadManager;
use codex_core::TurnInputRequest;
use codex_core::TurnInputSubmission;
use codex_core::TurnStartOptions;
use codex_core::X_CODEX_ROUTING_HINT_HEADER;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::openai_models::ModelServiceTier;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ToolMode;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnSettingsUpdate;
use codex_protocol::protocol::TurnSettingsUpdateOutcome;
use codex_protocol::user_input::UserInput;
use core_test_support::responses::WebSocketConnectionConfig;
use core_test_support::responses::WebSocketTestServer;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_exec_command_call;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::start_websocket_server;
use core_test_support::responses::start_websocket_server_with_headers;
use core_test_support::skip_if_no_network;
use core_test_support::submit_thread_settings;
use core_test_support::test_codex::test_codex;
use core_test_support::tracing::NamedTraceEvents;
use core_test_support::wait_for_event;
use core_test_support::wait_for_successful_turn;
use futures::future::BoxFuture;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;

const WS_V2_BETA_HEADER_VALUE: &str = "responses_websockets=2026-02-06";

#[test_case::test_case("ultrafast", true, true, Some("default"); "child requests ultrafast from default root")]
#[test_case::test_case("priority", true, false, None; "fast mode enabled")]
#[test_case::test_case("priority", false, true, None; "fast mode disabled")]
#[test_case::test_case("ultrafast", false, true, None; "ultrafast mode enabled")]
#[test_case::test_case("ultrafast", true, false, None; "ultrafast mode disabled")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawned_agent_uses_effective_service_tier_from_handshake_through_first_request(
    tier: &'static str,
    fast_mode_enabled: bool,
    ultrafast_mode_enabled: bool,
    different_root_tier: Option<&'static str>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let mut args = json!({ "message": "hello", "task_name": "worker", "fork_turns": "none" });
    if different_root_tier.is_some() {
        args["service_tier"] = json!(tier);
        args["fork_turns"] = json!("all");
    }
    let root_tier = different_root_tier.unwrap_or(tier);
    let server = start_websocket_server(vec![
        vec![
            vec![ev_response_created("root-warm"), ev_completed("root-warm")],
            vec![
                ev_response_created("root-spawn"),
                ev_function_call_with_namespace(
                    "spawn-worker",
                    "collaboration",
                    "spawn_agent",
                    &args.to_string(),
                ),
                ev_completed("root-spawn"),
            ],
            vec![ev_response_created("root-done"), ev_completed("root-done")],
        ],
        vec![
            vec![
                ev_response_created("child-warm"),
                ev_completed("child-warm"),
            ],
            vec![
                ev_response_created("child-done"),
                ev_completed("child-done"),
            ],
        ],
    ])
    .await;
    server.allow_skipping_warmup(/*connection_index*/ 1);
    let tier_enabled = if tier == "ultrafast" {
        ultrafast_mode_enabled
    } else {
        fast_mode_enabled
    };
    let test = test_codex()
        .with_model("gpt-5.4")
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model_info_override("gpt-5.4", move |model| {
            model.service_tiers.push(ModelServiceTier {
                id: tier.to_string(),
                name: "Fast".to_string(),
                description: "Priority processing".to_string(),
            });
        })
        .with_config(move |config| {
            config.multi_agent_v2.expose_spawn_agent_service_tier = different_root_tier.is_some();
            for feature in [Feature::Collab, Feature::MultiAgentV2] {
                config.features.enable(feature).expect("spawn feature");
            }
            if fast_mode_enabled {
                config
                    .features
                    .enable(Feature::FastMode)
                    .expect("fast mode");
            } else {
                config
                    .features
                    .disable(Feature::FastMode)
                    .expect("fast mode");
            }
            config
                .features
                .set_enabled(Feature::UltrafastMode, ultrafast_mode_enabled)
                .expect("configure Ultra Fast mode");
            config.service_tier = Some(root_tier.to_string());
        })
        .build_with_prewarmed_websocket(&server)
        .await?;
    let mut created_threads = test.thread_manager.subscribe_thread_created();
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "spawn a worker".to_string(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                service_tier: Some(Some(root_tier.to_string())),
                ..Default::default()
            }),
        )
        .await?;
    let child_thread_id =
        tokio::time::timeout(Duration::from_secs(5), created_threads.recv()).await??;
    let child = test.thread_manager.get_thread(child_thread_id).await?;

    assert!(
        server
            .wait_for_handshakes(/*expected*/ 2, Duration::from_secs(5))
            .await,
        "child startup should connect before its first turn"
    );
    let handshakes = server.handshakes();
    let expected_hint = if tier_enabled {
        format!("model=gpt-5.4;tier={tier}")
    } else {
        "model=gpt-5.4".to_string()
    };
    assert_eq!(
        handshakes[1].header(X_CODEX_ROUTING_HINT_HEADER),
        Some(expected_hint)
    );
    server
        .wait_for_generation(/*connection_index*/ 1, /*generation_index*/ 0)
        .await?;
    for request in &server.connections()[1] {
        assert_eq!(
            request.body_json()["service_tier"].as_str(),
            tier_enabled.then_some(tier)
        );
    }
    assert_eq!(server.handshakes().len(), 2);
    child.shutdown_and_wait().await?;
    test.codex.shutdown_and_wait().await?;
    server.shutdown().await;
    Ok(())
}

struct HostTier {
    value: watch::Sender<Option<String>>,
    updates: mpsc::UnboundedSender<TierHandoff>,
}

struct TierHandoff {
    value: Option<String>,
    waiting: oneshot::Receiver<()>,
    accept: oneshot::Sender<()>,
}

impl AgentServiceTier for HostTier {
    fn current(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(async { self.value.borrow().clone() })
    }

    fn update(&self, value: Option<String>) -> BoxFuture<'static, Result<(), String>> {
        let (polling, waiting) = oneshot::channel();
        let (accept, accepted) = oneshot::channel();
        let _ = self.updates.send(TierHandoff {
            value,
            waiting,
            accept,
        });
        Box::pin(async move {
            let _ = polling.send(());
            accepted.await.map_err(|_| "tier worker stopped".into())
        })
    }
}

async fn accept_committed_tier<T>(
    operation: impl Future<Output = codex_protocol::error::Result<T>>,
    handoffs: &mut mpsc::UnboundedReceiver<TierHandoff>,
    manager: &ThreadManager,
    root_id: ThreadId,
    expected: &str,
) -> Result<(T, Option<String>)> {
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::pin!(operation);
        let (root, value, accept) = tokio::select! {
            biased;
            _ = &mut operation => anyhow::bail!("root returned before local tier acceptance"),
            handoff = async {
                let TierHandoff { value, waiting, accept } = handoffs.recv().await.expect("tier handoff");
                waiting.await.expect("Core polled the receipt");
                let root = manager.get_thread(root_id).await?;
                assert_eq!(value.as_deref(), Some(expected));
                anyhow::Ok((root, value, accept))
            } => handoff?,
        };
        // Use the direct settings API so the retry cannot queue behind the first caller.
        let retry = root.restore_thread_settings(CodexThreadSettingsOverrides {
            service_tier: Some(value.clone()),
            ..Default::default()
        });
        tokio::pin!(retry);
        tokio::select! {
            biased;
            _ = &mut retry => anyhow::bail!("same-tier retry returned before local acceptance"),
            snapshot = root.thread_settings_snapshot() => assert_eq!(snapshot.service_tier, value),
        }
        accept.send(()).expect("Core is waiting for acceptance");
        retry.await?;
        let result = operation.await?;
        assert!(handoffs.is_empty(), "same-tier retry published another update");
        Ok((result, value))
    }).await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_host_tier_settings_reply_does_not_block_interrupt() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let completed = ev_completed("root-turn");
    let server = start_websocket_server(vec![
        vec![vec![
            ev_response_created("fixture-warm"),
            ev_completed("fixture-warm"),
        ]],
        vec![
            vec![ev_response_created("root-warm"), ev_completed("root-warm")],
            vec![
                ev_response_created("root-after-cancel"),
                ev_assistant_message("still-running", "Ready."),
                ev_completed("root-after-cancel"),
            ],
            vec![ev_response_created("root-turn"), completed.clone()],
        ],
    ])
    .await;
    let release_completion = server.gate_response_event(&completed);
    let test = test_codex()
        .with_model("gpt-5.4")
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(|config| {
            // Keep sampling behind the gate until the explicit interrupt.
            config.features.disable(Feature::InstantInterrupt).unwrap();
            config
                .features
                .enable(Feature::FastMode)
                .expect("fast mode");
        })
        .build_with_websocket_server(&server)
        .await?;
    tokio::time::timeout(
        Duration::from_secs(5),
        server.wait_for_request(/*connection_index*/ 0, /*request_index*/ 0),
    )
    .await?;

    let (updates, mut handoffs) = mpsc::unbounded_channel();
    let tier = Arc::new(HostTier {
        value: watch::Sender::new(None),
        updates,
    });
    let mut options = test.start_thread_options().await;
    let root_id = test.thread_manager.reserve_thread_id();
    options.reserved_thread_id = Some(root_id);
    options.config.service_tier = Some("default".into());
    options
        .thread_extension_init
        .insert(AgentRuntimeOwnership::Host);
    options
        .thread_extension_init
        .insert(Arc::new(HostRuntime) as Arc<dyn AgentTurnAdmission>);
    options
        .thread_extension_init
        .insert(tier as Arc<dyn AgentServiceTier>);
    let manager = Arc::clone(&test.thread_manager);
    let start = tokio::spawn(async move { manager.start_thread(options).await });
    let TierHandoff {
        value,
        waiting,
        accept,
    } = tokio::time::timeout(Duration::from_secs(10), handoffs.recv())
        .await?
        .expect("startup tier handoff");
    assert_eq!(value.as_deref(), Some("default"));
    tokio::time::timeout(Duration::from_secs(10), waiting).await??;
    tokio::time::timeout(
        Duration::from_secs(5),
        server.wait_for_request(/*connection_index*/ 1, /*request_index*/ 0),
    )
    .await?;
    start.abort();
    let Err(error) = start.await else {
        anyhow::bail!("startup caller returned while the receipt was pending");
    };
    assert!(error.is_cancelled());
    let root = test.thread_manager.get_thread(root_id).await?;
    accept
        .send(())
        .expect("registered root retains the handoff");

    let request = TurnInputRequest::user_input(vec![UserInput::Text {
        text: "Confirm the root still runs after startup cancellation.".into(),
        text_elements: Vec::new(),
    }]);
    tokio::time::timeout(Duration::from_secs(10), root.start_or_steer_turn(request))
        .await
        .context("root did not accept a turn after startup cancellation")??;
    wait_for_successful_turn(&root).await;

    let request = TurnInputRequest::user_input(vec![UserInput::Text {
        text: "Wait for an interrupt.".into(),
        text_elements: Vec::new(),
    }])
    .with_thread_settings(ThreadSettingsOverrides {
        service_tier: Some(Some("flex".into())),
        ..Default::default()
    });
    let TurnInputSubmission::Started { turn_id, .. } =
        tokio::time::timeout(Duration::from_secs(10), root.start_or_steer_turn(request)).await??
    else {
        anyhow::bail!("expected a new root turn");
    };
    let request = tokio::time::timeout(
        Duration::from_secs(10),
        server.wait_for_request(/*connection_index*/ 1, /*request_index*/ 2),
    )
    .await?;
    let handoff = handoffs.try_recv().expect("turn tier handoff");
    assert_eq!(handoff.value.as_deref(), Some("flex"));
    assert_eq!(request.body_json()["service_tier"], "flex");
    handoff.accept.send(()).expect("accept the turn tier");

    // Keep both host acknowledgements pending while the same turn is running.
    submit_thread_settings(
        &root,
        ThreadSettingsOverrides {
            service_tier: Some(Some("default".into())),
            ..Default::default()
        },
    )
    .await?;
    let no_reply = handoffs.try_recv().expect("no-reply tier handoff");
    assert_eq!(no_reply.value.as_deref(), Some("default"));

    let steer = TurnInputRequest::user_input(vec![UserInput::Text {
        text: "Stay on this task.".into(),
        text_elements: Vec::new(),
    }])
    .with_thread_settings(ThreadSettingsOverrides {
        service_tier: Some(Some("flex".into())),
        ..Default::default()
    });
    assert_matches!(
        tokio::time::timeout(
            Duration::from_secs(10),
            root.steer_turn(steer, turn_id.clone())
        )
        .await??,
        SteerSubmission::Steered { turn_id: actual, user_item_uuid: Some(_) } if actual == turn_id
    );
    let steered = handoffs.try_recv().expect("steered tier handoff");
    assert_eq!(steered.value.as_deref(), Some("flex"));

    let thread = Arc::clone(&root);
    let settings = tokio::spawn(async move {
        thread
            .update_thread_settings(ThreadSettingsOverrides {
                service_tier: Some(Some("default".into())),
                ..Default::default()
            })
            .await
    });
    let TierHandoff {
        value,
        waiting,
        accept,
    } = tokio::time::timeout(Duration::from_secs(10), handoffs.recv())
        .await?
        .expect("tier handoff");
    assert_eq!(value.as_deref(), Some("default"));
    tokio::time::timeout(Duration::from_secs(10), waiting).await??;

    root.submit(Op::Interrupt).await?;
    wait_for_event(&root, |event| {
        matches!(event, EventMsg::TurnAborted(aborted) if aborted.turn_id.as_deref() == Some(turn_id.as_str()))
    })
    .await;
    drop((no_reply, steered));
    drop(release_completion);
    assert!(
        !settings.is_finished(),
        "interrupt does not accept the tier"
    );
    drop(accept);
    let error = tokio::time::timeout(Duration::from_secs(10), settings)
        .await??
        .expect_err("the host dropped its receipt");
    assert_eq!(
        error.to_string(),
        "service tier committed locally; host acceptance unconfirmed: tier worker stopped"
    );
    assert_eq!(root.thread_settings_snapshot().await.service_tier, value);

    tokio::time::timeout(
        Duration::from_secs(10),
        root.restore_thread_settings(CodexThreadSettingsOverrides {
            service_tier: Some(value.clone()),
            ..Default::default()
        }),
    )
    .await??;
    assert!(
        handoffs.is_empty(),
        "restore does not retry a failed handoff"
    );

    accept_committed_tier(
        root.update_thread_settings(ThreadSettingsOverrides {
            service_tier: Some(value),
            ..Default::default()
        }),
        &mut handoffs,
        &test.thread_manager,
        root_id,
        "default",
    )
    .await?;

    root.shutdown_and_wait().await?;
    test.codex.shutdown_and_wait().await?;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detached_host_child_inherits_root_service_tier_at_prewarm_and_each_step() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_websocket_server(vec![
        vec![vec![
            ev_response_created("fixture-warm"),
            ev_completed("fixture-warm"),
        ]],
        vec![
            vec![
                ev_response_created("child-warm"),
                ev_completed("child-warm"),
            ],
            vec![
                ev_response_created("child-tool"),
                ev_function_call("hold", "hold_turn", "{}"),
                ev_completed("child-tool"),
            ],
            vec![
                ev_response_created("child-done"),
                ev_assistant_message("msg-done", "done"),
                ev_completed("child-done"),
            ],
        ],
    ])
    .await;
    let test = test_codex()
        .with_model("gpt-5.4")
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model_info_override("gpt-5.4", |model| {
            model.service_tiers.push(ModelServiceTier {
                id: "priority".into(),
                name: "Fast".into(),
                description: "Priority processing".into(),
            });
        })
        .with_config(|config| {
            config
                .features
                .enable(Feature::FastMode)
                .expect("fast mode");
        })
        .build_with_websocket_server(&server)
        .await?;
    tokio::time::timeout(
        Duration::from_secs(5),
        server.wait_for_request(/*connection_index*/ 0, /*request_index*/ 0),
    )
    .await?;

    let (updates, mut handoffs) = mpsc::unbounded_channel();
    let tier = Arc::new(HostTier {
        value: watch::Sender::new(None),
        updates,
    });
    let mut options = test.start_thread_options().await;
    let root_id = test.thread_manager.reserve_thread_id();
    options.reserved_thread_id = Some(root_id);
    options.config.service_tier = Some("priority".into());
    // The host root only changes settings. Keep WebSocket traffic on the child.
    options.config.model_provider.supports_websockets = false;
    options
        .thread_extension_init
        .insert(AgentRuntimeOwnership::Host);
    options
        .thread_extension_init
        .insert(Arc::new(HostRuntime) as Arc<dyn AgentTurnAdmission>);
    options
        .thread_extension_init
        .insert(tier.clone() as Arc<dyn AgentServiceTier>);
    let thread_extension_init = options.thread_extension_init.clone();
    let (root, initial_tier) = accept_committed_tier(
        test.thread_manager.start_thread(options),
        &mut handoffs,
        &test.thread_manager,
        root_id,
        "priority",
    )
    .await?;
    assert_eq!(tier.current().await, None);
    tier.value.send_replace(initial_tier);

    let mut options = test.start_thread_options().await;
    options.session_source = Some(SessionSource::Custom("host".into()));
    options
        .config
        .features
        .enable(Feature::StepModelSwitching)?;
    options.config.service_tier = None;
    options.dynamic_tools = vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
        name: "hold_turn".into(),
        description: "Wait for the client to release this turn.".into(),
        input_schema: json!({"type": "object", "properties": {}}),
        output_schema: None,
        defer_loading: false,
    })];
    options.thread_extension_init = thread_extension_init;
    options
        .thread_extension_init
        .insert(InheritedSessionId(root.session_configured.session_id));
    let child = test.thread_manager.start_thread(options).await?;

    let warmup = tokio::time::timeout(
        Duration::from_secs(5),
        server.wait_for_request(/*connection_index*/ 1, /*request_index*/ 0),
    )
    .await?
    .body_json();
    assert_eq!(
        server.handshakes()[1].header(X_CODEX_ROUTING_HINT_HEADER),
        Some("model=gpt-5.4;tier=priority".into())
    );
    assert_eq!(warmup["generate"], false);
    assert_eq!(warmup["service_tier"], "priority");

    submit_thread_settings(
        &child.thread,
        ThreadSettingsOverrides {
            service_tier: Some(None),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(tier.current().await.as_deref(), Some("priority"));

    let request = TurnInputRequest::user_input(vec![UserInput::Text {
        text: "Wait for the tier change.".into(),
        text_elements: Vec::new(),
    }]);
    let error = child
        .thread
        .start_or_steer_turn(request.clone().on_start(TurnStartOptions {
            service_tier: Some("default".into()),
            ..Default::default()
        }))
        .await
        .expect_err("child uses the shared tier");
    assert!(
        matches!(error.details(), CodexErrorDetails::InvalidRequest(message) if message.contains("shared service tier")),
        "{error:?}"
    );

    let TurnInputSubmission::Started { turn_id, .. } =
        child.thread.start_or_steer_turn(request).await?
    else {
        anyhow::bail!("expected a new child turn");
    };
    wait_for_event(
        &child.thread,
        |event| matches!(event, EventMsg::DynamicToolCallRequest(call) if call.call_id == "hold"),
    )
    .await;
    let ((), accepted_tier) = accept_committed_tier(
        root.thread.update_thread_settings(ThreadSettingsOverrides {
            service_tier: Some(Some("flex".into())),
            ..Default::default()
        }),
        &mut handoffs,
        &test.thread_manager,
        root_id,
        "flex",
    )
    .await?;
    // The root has its acknowledgment. The child observes the change after host propagation.
    assert_eq!(tier.current().await.as_deref(), Some("priority"));
    tier.value.send_replace(accepted_tier);
    let (reply, outcome) = oneshot::channel();
    child
        .thread
        .submit(Op::TurnSettings {
            turn_id,
            update: TurnSettingsUpdate {
                service_tier: Some(Some("default".into())),
                ..Default::default()
            },
            reply,
        })
        .await?;
    let outcome = outcome.await?;
    child
        .thread
        .submit(Op::DynamicToolResponse {
            id: "hold".into(),
            response: DynamicToolResponse {
                content_items: vec![],
                success: true,
            },
        })
        .await?;
    wait_for_successful_turn(&child.thread).await;

    let connections = server.connections();
    let [_, first, second] = connections[1].as_slice() else {
        panic!("expected child warmup and two inference requests");
    };
    assert_eq!(
        [
            first.body_json()["service_tier"].clone(),
            second.body_json()["service_tier"].clone(),
        ],
        [json!("priority"), json!("flex")]
    );
    assert!(
        matches!(&outcome, TurnSettingsUpdateOutcome::Rejected { reason } if reason.contains("shared service tier")),
        "{outcome:?}"
    );
    child.thread.shutdown_and_wait().await?;
    root.thread.shutdown_and_wait().await?;
    test.codex.shutdown_and_wait().await?;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_model_switch_to_responses_lite_omits_top_level_tools() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_websocket_server(vec![vec![
        vec![ev_response_created("warm-1"), ev_completed("warm-1")],
        vec![ev_response_created("resp-1"), ev_completed("resp-1")],
        vec![ev_response_created("resp-2"), ev_completed("resp-2")],
    ]])
    .await;

    let mut builder = test_codex()
        .with_model_info_override("gpt-5.2", |model_info| {
            model_info.tool_mode = Some(ToolMode::CodeMode);
            model_info.node_repl_auto_review_required = true;
        })
        .with_model_info_override("gpt-5.4", |model_info| {
            model_info.use_responses_lite = true;
            model_info.tool_mode = Some(ToolMode::CodeMode);
            model_info.node_repl_disabled = true;
        })
        .with_model("gpt-5.2");
    let test = builder.build_with_prewarmed_websocket(&server).await?;

    test.submit_turn("non-lite turn").await?;
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "lite turn".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                model: Some("gpt-5.4".to_string()),
                ..Default::default()
            }),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    assert_eq!(server.handshakes().len(), 1);
    let connection = server.single_connection();
    assert_eq!(connection.len(), 3);
    let non_lite_turn = connection
        .get(1)
        .expect("missing non-lite turn request")
        .body_json();
    let lite_turn = connection
        .get(2)
        .expect("missing lite turn request")
        .body_json();

    assert_eq!(non_lite_turn["model"].as_str(), Some("gpt-5.2"));
    assert_eq!(lite_turn["model"].as_str(), Some("gpt-5.4"));
    for (request, auto_review_required, disabled) in
        [(&non_lite_turn, true, false), (&lite_turn, false, true)]
    {
        let metadata: Value = serde_json::from_str(
            request["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .expect("websocket request should include turn metadata"),
        )?;
        assert_eq!(
            metadata["node_repl_auto_review_required"],
            auto_review_required
        );
        assert_eq!(metadata["node_repl_disabled"], disabled);
    }
    assert!(
        non_lite_turn
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty())
    );
    assert_eq!(lite_turn.get("previous_response_id"), None);
    assert_eq!(lite_turn.get("tools"), None);
    assert_eq!(lite_turn.get("instructions"), None);
    let additional_tools = lite_turn
        .get("input")
        .and_then(Value::as_array)
        .and_then(|input| input.first())
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("additional_tools"))
        .and_then(|item| item.get("tools"))
        .and_then(Value::as_array)
        .expect("lite turn should start with an additional_tools item");
    assert!(!additional_tools.is_empty());

    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn websocket_test_codex_shell_chain() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let mut claimed = NamedTraceEvents::subscribe("codex.startup_prewarm.claimed");

    let call_id = "exec-command-call";
    let (server, release) = gated_websocket(vec![
        vec![
            ev_response_created("resp-1"),
            ev_exec_command_call(call_id, "echo websocket"),
            ev_completed("resp-1"),
        ],
        vec![
            ev_response_created("resp-2"),
            ev_assistant_message("msg_1", "done"),
            ev_completed("resp-2"),
        ],
    ])
    .await;
    let test = test_codex()
        .with_windows_cmd_shell()
        .build_with_websocket_server(&server)
        .await?;
    tokio::try_join!(
        test.submit_turn_with_permission_profile(
            "run the echo command",
            test.config.permissions.effective_permission_profile(),
        ),
        release_after_prewarm_claim(&mut claimed, release),
    )?;

    let connection = server.single_connection();
    assert_eq!(connection.len(), 2);

    let first = connection[0].body_json();
    let second = connection[1].body_json();
    assert_eq!(first["type"], "response.create");
    assert!(!first["tools"].as_array().unwrap().is_empty());
    assert_eq!(second["type"], "response.create");
    assert_eq!(second["previous_response_id"], "resp-1");
    assert!(!second["input"].as_array().unwrap().is_empty());

    server.shutdown().await;
    Ok(())
}

fn assert_prewarm_timings(snapshot: &ResourceMetrics, state: &str, warmup: &str) {
    let assert_sample = |name: &str, tags: &[(&str, &str)]| {
        let metric = snapshot
            .scope_metrics()
            .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
            .find(|metric| metric.name() == name)
            .unwrap_or_else(|| panic!("missing {name}"));
        let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() else {
            panic!("expected a duration histogram for {name}");
        };
        assert!(
            histogram.data_points().any(|point| {
                point.count() == 1
                    && tags.iter().all(|&(key, value)| {
                        point
                            .attributes()
                            .any(|a| a.key.as_str() == key && a.value.as_str() == value)
                    })
            }),
            "missing {name} sample with {tags:?}"
        );
    };
    assert_sample(
        "codex.startup_prewarm.wait_ms",
        &[("state", state), ("status", "ready")],
    );
    assert_sample(
        codex_otel::STARTUP_PHASE_DURATION_METRIC,
        &[
            ("phase", "startup_prewarm_after_preconnect"),
            ("status", warmup),
        ],
    );
}

#[test_case::test_case(false, false; "update_plan disabled")]
#[test_case::test_case(true, false; "update_plan enabled")]
#[test_case::test_case(true, true; "incremental tools")]
#[tokio::test(flavor = "current_thread")]
async fn websocket_first_turn_uses_startup_prewarm_and_create(
    update_plan_enabled: bool,
    incremental_tools: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let mut claimed = NamedTraceEvents::subscribe("codex.startup_prewarm.claimed");

    let server = start_websocket_server(vec![vec![
        vec![ev_response_created("warm-1"), ev_completed("warm-1")],
        vec![
            ev_response_created("resp-1"),
            ev_assistant_message("msg_1", "hello"),
            ev_completed("resp-1"),
        ],
    ]])
    .await;

    let release = server.gate_response_event(&ev_completed("warm-1"));
    let mut builder = test_codex()
        .with_thread_extension(super::websocket_fallback::fallback_metrics())
        .with_model("gpt-5.2")
        .with_config(move |config| {
            config.update_plan_enabled = update_plan_enabled;
            config.analytics_enabled = Some(false);
            if incremental_tools {
                config
                    .features
                    .enable(Feature::IncrementalTools)
                    .expect("enable incremental tools");
            }
        });
    if incremental_tools {
        builder = builder.with_model_info_override("gpt-5.2", |model| {
            model.use_responses_lite = true;
        });
    }
    let test = builder.build_with_prewarmed_websocket(&server).await?;
    test.start_text_turn("hello").await?;
    release_after_prewarm_claim(&mut claimed, release).await?;
    wait_for_successful_turn(&test.codex).await;
    let snapshot = test.codex.session_telemetry().snapshot_metrics()?;
    assert_prewarm_timings(&snapshot, "in_flight", "completed");
    super::client_websockets::assert_counter(
        &snapshot,
        "codex.startup_prewarm.consume",
        ["state"],
        &[(["in_flight"], 1)],
    );

    assert_eq!(server.handshakes().len(), 1);
    let connection = server.single_connection();
    assert_eq!(connection.len(), 2);
    let warmup = connection
        .first()
        .expect("missing warmup request")
        .body_json();
    let turn = connection.get(1).expect("missing turn request").body_json();
    assert_eq!(turn["previous_response_id"], "warm-1");
    if incremental_tools {
        assert_eq!(warmup["input"], json!([]));
        assert!(
            turn["input"]
                .as_array()
                .expect("turn input array")
                .iter()
                .any(|item| item["type"] == "additional_tools")
        );
    } else {
        assert_eq!(
            warmup["input"][0]["content"][0]["text"]
                .as_str()
                .expect("warmup base instructions")
                .contains("update_plan"),
            update_plan_enabled
        );
    }
    assert_eq!(warmup["type"].as_str(), Some("response.create"));
    assert_eq!(warmup["generate"].as_bool(), Some(false));
    let warmup_metadata: Value = serde_json::from_str(
        warmup["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .expect("warmup turn metadata"),
    )?;
    assert_eq!(warmup_metadata["request_kind"].as_str(), Some("prewarm"));
    assert_eq!(warmup_metadata["analytics_enabled"].as_bool(), Some(false));
    assert_eq!(
        warmup_metadata["window_id"].as_str(),
        warmup["client_metadata"]["x-codex-window-id"].as_str()
    );
    assert_eq!(
        turn["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty()),
        !incremental_tools
    );
    assert_eq!(turn["type"].as_str(), Some("response.create"));
    assert_eq!(turn.get("generate"), None);
    let turn_metadata: Value = serde_json::from_str(
        turn["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .expect("turn metadata"),
    )?;
    assert_eq!(turn_metadata["request_kind"].as_str(), Some("turn"));
    assert_eq!(turn_metadata["analytics_enabled"].as_bool(), Some(false));
    assert_eq!(warmup_metadata["window_number"].as_u64(), Some(0));
    assert_eq!(
        warmup_metadata["window_number"],
        turn_metadata["window_number"]
    );
    assert!(warmup_metadata["context_window_id"].is_string());
    assert_eq!(
        warmup_metadata["context_window_id"],
        turn_metadata["context_window_id"]
    );

    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_country_changes_on_one_connection() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_websocket_server_with_headers(vec![WebSocketConnectionConfig {
        requests: ["warm", "first", "refreshed", "cleared", "omitted"]
            .into_iter()
            .map(|id| vec![ev_response_created(id), ev_completed(id)])
            .collect(),
        response_headers: Vec::new(),
        accept_delay: None,
        close_after_requests: false,
    }])
    .await;
    let test = test_codex()
        .with_model("gpt-5.2")
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_request_country(RequestCountry::UNKNOWN)
        .with_config(|config| {
            config
                .features
                .enable(Feature::ResponsesWebsocketsV2)
                .unwrap();
        })
        .build_with_websocket_server(&server)
        .await?;
    let warmup = server
        .wait_for_request(/*connection_index*/ 0, /*request_index*/ 0)
        .await
        .body_json();
    assert_eq!(warmup["generate"].as_bool(), Some(false));
    assert_eq!(warmup.get("request_country"), Some(&Value::Null));

    for request_country in [
        Some(RequestCountry::from_iso_code("DE")?),
        Some(RequestCountry::from_iso_code("US")?),
        Some(RequestCountry::UNKNOWN),
        Some(RequestCountry::default()),
    ] {
        test.codex
            .start_or_steer_turn(
                TurnInputRequest::user_input(vec![UserInput::Text {
                    text: "hello".to_string(),
                    text_elements: Vec::new(),
                }])
                .with_thread_settings(ThreadSettingsOverrides {
                    request_country,
                    ..Default::default()
                }),
            )
            .await?;
        wait_for_successful_turn(&test.codex).await;
    }
    assert_eq!(server.handshakes().len(), 1);
    let requests: Vec<_> = server
        .single_connection()
        .iter()
        .map(core_test_support::responses::WebSocketRequest::body_json)
        .collect();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.get("request_country"))
            .collect::<Vec<_>>(),
        [
            Some(&Value::Null),
            Some(&json!("DE")),
            Some(&json!("US")),
            Some(&Value::Null),
            None,
        ]
    );
    assert_eq!(requests[1].get("generate"), None);
    assert_eq!(
        requests
            .iter()
            .map(|request| request.get("previous_response_id"))
            .collect::<Vec<_>>(),
        [
            None,
            Some(&json!("warm")),
            Some(&json!("first")),
            Some(&json!("refreshed")),
            Some(&json!("cleared"))
        ]
    );
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn request_country_survives_websocket_to_http_fallback() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = core_test_support::responses::start_mock_server().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/v1/responses"))
        .respond_with(wiremock::ResponseTemplate::new(426))
        .expect(1)
        .mount(&server)
        .await;
    let fallback = core_test_support::responses::mount_sse_once(
        &server,
        core_test_support::responses::sse_completed("fallback"),
    )
    .await;
    let test = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_request_country(RequestCountry::UNKNOWN)
        .with_config(|config| {
            config
                .features
                .enable(Feature::ResponsesWebsocketsV2)
                .unwrap();
            config.model_provider.supports_websockets = true;
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("Continue over HTTP.").await?;
    let request = fallback.single_request();
    assert_eq!(
        request.body_json().get("request_country"),
        Some(&Value::Null)
    );
    Ok(())
}

async fn gated_websocket(requests: Vec<Vec<Value>>) -> (WebSocketTestServer, oneshot::Sender<()>) {
    let (release, gate) = oneshot::channel();
    let server = core_test_support::responses::start_websocket_server_with_handshake_gate(
        vec![WebSocketConnectionConfig {
            requests,
            response_headers: Vec::new(),
            accept_delay: None,
            close_after_requests: true,
        }],
        Some((/*connection_index*/ 0, gate)),
    )
    .await;
    (server, release)
}

async fn release_after_prewarm_claim(
    claimed: &mut NamedTraceEvents,
    release: oneshot::Sender<()>,
) -> Result<()> {
    // TurnStarted precedes resolve(). Keep the server gated until the turn claims the prewarm.
    claimed.next().await?;
    release.send(()).expect("release the gated websocket");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn websocket_first_turn_skips_unsent_prewarm_during_handshake() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let mut claimed = NamedTraceEvents::subscribe("codex.startup_prewarm.claimed");
    let (server, release) = gated_websocket(vec![vec![
        ev_response_created("resp-1"),
        ev_completed("resp-1"),
    ]])
    .await;
    let test = super::reasoning_effort_override::override_builder()
        .with_thread_extension(super::websocket_fallback::fallback_metrics())
        .with_config(|config| {
            config
                .features
                .enable(Feature::ReasoningEffortOverride)
                .expect("enable reasoning effort overrides");
        })
        .build_with_websocket_server(&server)
        .await?;
    assert!(
        server
            .wait_for_handshakes(/*expected*/ 1, Duration::from_secs(5))
            .await
    );
    // The skipped warmup must not pin the startup effort on the first request.
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::High)),
            ..Default::default()
        },
    )
    .await?;
    test.start_text_turn("hello").await?;
    release_after_prewarm_claim(&mut claimed, release).await?;
    wait_for_successful_turn(&test.codex).await;
    let snapshot = test.codex.session_telemetry().snapshot_metrics()?;
    assert_prewarm_timings(&snapshot, "before_warmup", "skipped");
    super::client_websockets::assert_counter(
        &snapshot,
        "codex.startup_prewarm.skipped",
        ["reason"],
        &[(["consumer"], 1)],
    );

    let requests = server.single_connection();
    assert_eq!(requests.len(), 1);
    let first = requests[0].body_json();
    assert!(first.get("generate").is_none());
    assert!(first.get("previous_response_id").is_none());
    assert_eq!(first["reasoning"]["effort"], "high");
    assert!(
        first["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["type"] != "configuration_update")
    );
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_v2_test_codex_shell_chain() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let call_id = "exec-command-call";
    let mut exec_command_call = ev_exec_command_call(call_id, "echo websocket");
    exec_command_call["item"]["id"] = serde_json::json!("fc_exec_command_call");
    exec_command_call["item"]["internal_chat_message_metadata_passthrough"] =
        serde_json::json!({"turn_id": "turn-123"});
    let server = start_websocket_server(vec![vec![
        vec![ev_response_created("warm-1"), ev_completed("warm-1")],
        vec![
            ev_response_created("resp-1"),
            exec_command_call,
            ev_completed("resp-1"),
        ],
        vec![
            ev_response_created("resp-2"),
            ev_assistant_message("msg_1", "done"),
            ev_completed("resp-2"),
        ],
    ]])
    .await;

    let mut builder = test_codex().with_windows_cmd_shell().with_config(|config| {
        config
            .features
            .enable(Feature::ResponsesWebsocketsV2)
            .expect("test config should allow feature update");
    });

    let test = builder.build_with_prewarmed_websocket(&server).await?;
    test.submit_turn_with_permission_profile(
        "run the echo command",
        test.config.permissions.effective_permission_profile(),
    )
    .await?;

    let connection = server.single_connection();
    assert_eq!(connection.len(), 3);

    let warmup = connection
        .first()
        .expect("missing warmup request")
        .body_json();
    let first_turn = connection
        .get(1)
        .expect("missing first turn request")
        .body_json();
    let second_turn = connection
        .get(2)
        .expect("missing second turn request")
        .body_json();

    assert_eq!(warmup["type"].as_str(), Some("response.create"));
    assert_eq!(warmup["generate"].as_bool(), Some(false));
    assert_eq!(first_turn["type"].as_str(), Some("response.create"));
    assert_eq!(first_turn["previous_response_id"].as_str(), Some("warm-1"));
    assert!(
        first_turn
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
    );
    assert_eq!(second_turn["type"].as_str(), Some("response.create"));
    assert_eq!(second_turn["previous_response_id"].as_str(), Some("resp-1"));

    let create_items = second_turn
        .get("input")
        .and_then(Value::as_array)
        .expect("response.create input array");
    assert!(!create_items.is_empty());

    let output_item = create_items
        .iter()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("function_call_output"))
        .expect("function_call_output in create");
    assert_eq!(
        output_item.get("call_id").and_then(Value::as_str),
        Some(call_id)
    );

    let handshake = server.single_handshake();
    assert_eq!(
        handshake.header("openai-beta"),
        Some(WS_V2_BETA_HEADER_VALUE.to_string())
    );

    server.shutdown().await;
    Ok(())
}

#[test_case::test_case(None, Some("ultrafast"); "standard to ultrafast")]
#[test_case::test_case(Some("ultrafast"), None; "ultrafast to standard")]
#[test_case::test_case(Some("priority"), Some("ultrafast"); "priority to ultrafast")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_v2_first_turn_sends_full_create_when_tier_changes_after_startup_prewarm(
    startup_tier: Option<&'static str>,
    turn_tier: Option<&'static str>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let warmup_turn_state = "startup-turn-state";
    let server = start_websocket_server(vec![vec![
        vec![
            ev_response_created("warm-1"),
            json!({
                "type": "response.metadata",
                "headers": {"x-codex-turn-state": warmup_turn_state},
            }),
            ev_completed("warm-1"),
        ],
        vec![
            ev_response_created("resp-1"),
            ev_assistant_message("msg_1", "done"),
            ev_completed("resp-1"),
        ],
    ]])
    .await;

    let model = "gpt-5.6-sol";
    let mut builder = test_codex()
        .with_model_info_override(model, |model_info| {
            // Exercise tier transitions independently of the bundled model catalog.
            model_info.service_tiers = ["priority", "ultrafast"]
                .into_iter()
                .map(|tier| ModelServiceTier {
                    id: tier.to_string(),
                    name: tier.to_string(),
                    description: String::new(),
                })
                .collect();
        })
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            for feature in [Feature::ResponsesWebsocketsV2, Feature::FastMode] {
                config
                    .features
                    .enable(feature)
                    .expect("test config should allow feature update");
            }
            config.service_tier = startup_tier.map(str::to_string);
        });
    let test = builder.build_with_websocket_server(&server).await?;

    let warmup = server
        .wait_for_request(/*connection_index*/ 0, /*request_index*/ 0)
        .await
        .body_json();
    assert_eq!(warmup["type"].as_str(), Some("response.create"));
    assert_eq!(warmup["generate"].as_bool(), Some(false));
    assert_eq!(warmup["service_tier"].as_str(), startup_tier);

    test.submit_turn_with_service_tier("hello", turn_tier)
        .await?;

    assert_eq!(server.handshakes().len(), 1);
    assert_eq!(
        server
            .single_handshake()
            .header(X_CODEX_ROUTING_HINT_HEADER),
        Some(match startup_tier {
            Some(tier) => format!("model={model};tier={tier}"),
            None => format!("model={model}"),
        })
    );
    let connection = server.single_connection();
    assert_eq!(connection.len(), 2);
    let first_turn = connection
        .get(1)
        .expect("missing first turn request")
        .body_json();

    assert_eq!(first_turn["type"].as_str(), Some("response.create"));
    assert_eq!(first_turn["model"].as_str(), Some(model));
    assert_eq!(first_turn["service_tier"].as_str(), turn_tier);
    assert_ne!(first_turn["generate"].as_bool(), Some(false));
    assert_eq!(
        first_turn["client_metadata"]["x-codex-turn-state"].as_str(),
        Some(warmup_turn_state)
    );
    assert_eq!(first_turn.get("previous_response_id"), None);
    assert!(
        first_turn
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
    );

    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_v2_next_turn_uses_updated_service_tier() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_websocket_server(vec![vec![
        vec![ev_response_created("warm-1"), ev_completed("warm-1")],
        vec![
            ev_response_created("resp-1"),
            ev_assistant_message("msg_1", "fast"),
            ev_completed("resp-1"),
        ],
        vec![
            ev_response_created("resp-2"),
            ev_assistant_message("msg_2", "standard"),
            ev_completed("resp-2"),
        ],
    ]])
    .await;

    let mut builder = test_codex().with_config(|config| {
        config
            .features
            .enable(Feature::ResponsesWebsocketsV2)
            .expect("test config should allow feature update");
    });
    let test = builder.build_with_websocket_server(&server).await?;

    let warmup = server
        .wait_for_request(/*connection_index*/ 0, /*request_index*/ 0)
        .await
        .body_json();
    assert_eq!(warmup["type"].as_str(), Some("response.create"));
    assert_eq!(warmup["generate"].as_bool(), Some(false));
    assert_eq!(warmup.get("service_tier"), None);

    test.submit_turn_with_service_tier("first", Some(ServiceTier::Fast.request_value()))
        .await?;
    test.submit_turn_with_service_tier("second", /*service_tier*/ None)
        .await?;

    assert_eq!(server.handshakes().len(), 1);
    let connection = server.single_connection();
    assert_eq!(connection.len(), 3);

    let first_turn = connection
        .get(1)
        .expect("missing first turn request")
        .body_json();
    let second_turn = connection
        .get(2)
        .expect("missing second turn request")
        .body_json();

    assert_eq!(first_turn["type"].as_str(), Some("response.create"));
    assert_eq!(first_turn["service_tier"].as_str(), Some("priority"));
    assert_eq!(first_turn.get("previous_response_id"), None);
    assert!(
        first_turn
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
    );

    assert_eq!(second_turn["type"].as_str(), Some("response.create"));
    assert_eq!(second_turn.get("service_tier"), None);
    assert_eq!(second_turn.get("previous_response_id"), None);
    assert!(
        second_turn
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
    );

    server.shutdown().await;
    Ok(())
}
