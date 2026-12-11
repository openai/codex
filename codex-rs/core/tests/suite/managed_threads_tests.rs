//! Exercises owned thread startup and shutdown through the real runtime and persistence store.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Context as TaskContext;
use std::task::Wake;
use std::time::Duration;

use anyhow::Context;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_extension_api::SessionIsolation;
use codex_extension_api::ToolName;
use codex_extension_api::ToolPolicy;
use codex_extension_api::ToolRestriction;
use codex_protocol::protocol::EventMsg;
use codex_protocol::user_input::UserInput;
use codex_thread_store::ThreadStoreError;
use core_test_support::apps_test_server::AppsTestServer;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::json;
use test_case::test_case;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_startup_cleans_up_while_required_mcp_is_stalled() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let fixture = test_codex().build_with_auto_env(&server).await?;
    let mcp_server = responses::start_mock_server().await;
    let (http_server, control) = AppsTestServer::mount_with_startup_control(&mcp_server).await?;
    let release = control.hold_next_successful_initialize();
    let mut config = fixture.config.clone();
    let mut servers = config.mcp_servers.get().clone();
    servers.insert(
        "stalled".to_owned(),
        serde_json::from_value(json!({
            "url": format!("{}/api/codex/ps/mcp", http_server.chatgpt_base_url),
            "http_headers": { "Authorization": "Bearer synthetic-test-token" },
            "required": true,
            "startup_timeout_sec": 120,
        }))?,
    );
    config.mcp_servers.set(servers)?;
    let thread_id = fixture.thread_manager.reserve_thread_id();
    let mut options = StartThreadOptions {
        config,
        ..fixture.start_thread_options().await
    };
    options.reserved_thread_id = Some(thread_id);
    options
        .thread_extension_init
        .insert(SessionIsolation::Isolated);
    let tasks = TaskTracker::new();
    let mut start = Box::pin(fixture.thread_manager.start_thread_until(
        options,
        std::future::pending(),
        &tasks,
    ));

    tokio::select! {
        _ = &mut start => panic!("startup must wait for the required MCP server"),
        result = tokio::time::timeout(Duration::from_secs(10), async {
            while control.initialize_attempts() == 0 {
                tokio::task::yield_now().await;
            }
        }) => result.context("required MCP initialization did not begin")?,
    }
    // Persistence is already open while initialization is blocked on the server.
    fixture.thread_store.flush_thread(thread_id).await?;
    drop(start);
    tasks.close();
    tokio::time::timeout(Duration::from_secs(10), tasks.wait())
        .await
        .context("dropping startup must finish cleanup without releasing MCP initialization")?;
    assert_eq!(
        fixture.thread_manager.list_thread_ids().await,
        vec![fixture.session_configured.thread_id],
    );
    assert!(matches!(
        fixture.thread_store.flush_thread(thread_id).await,
        Err(ThreadStoreError::ThreadNotFound { .. })
    ));
    drop(release);
    fixture.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_startup_before_receiving_the_agent_finishes_cleanup() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    // Startup first suspends on its result channel. Observe that channel's wake without
    // polling again, so the result stays sent but unconsumed until we drop the caller.
    struct ResultReady(tokio::sync::Notify);
    impl Wake for ResultReady {
        fn wake(self: Arc<Self>) {
            self.0.notify_one();
        }
    }
    let server = responses::start_mock_server().await;
    let fixture = test_codex().build_with_auto_env(&server).await?;
    let mut options = fixture.start_thread_options().await;
    let thread_id = fixture.thread_manager.reserve_thread_id();
    options.reserved_thread_id = Some(thread_id);
    options
        .thread_extension_init
        .insert(SessionIsolation::Isolated);
    let tasks = TaskTracker::new();
    let mut start = Box::pin(fixture.thread_manager.start_thread_until(
        options,
        std::future::pending(),
        &tasks,
    ));
    let ready = Arc::new(ResultReady(tokio::sync::Notify::new()));
    let waker = Arc::clone(&ready).into();
    assert!(
        start
            .as_mut()
            .poll(&mut TaskContext::from_waker(&waker))
            .is_pending()
    );
    tokio::time::timeout(Duration::from_secs(10), ready.0.notified()).await?;
    fixture.thread_manager.get_thread(thread_id).await?;
    drop(start);
    tasks.close();
    tokio::time::timeout(Duration::from_secs(10), tasks.wait())
        .await
        .context("dropping an unconsumed result must also finish cleanup")?;
    assert_eq!(
        fixture.thread_manager.list_thread_ids().await,
        vec![fixture.session_configured.thread_id]
    );
    assert!(matches!(
        fixture.thread_store.flush_thread(thread_id).await,
        Err(ThreadStoreError::ThreadNotFound { .. })
    ));
    fixture.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_cancellation_closes_agent_and_preserves_history_and_parent() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let fixture = test_codex().build_with_auto_env(&server).await?;
    let mut options = fixture.start_thread_options().await;
    options
        .thread_extension_init
        .insert(SessionIsolation::Isolated);
    let cancelled = CancellationToken::new();
    let tasks = TaskTracker::new();
    let agent = fixture
        .thread_manager
        .start_thread_until(options, cancelled.clone().cancelled_owned(), &tasks)
        .await?;
    // A failed startup with the same ID must leave the original agent's writer intact.
    let mut duplicate = fixture.start_thread_options().await;
    duplicate.reserved_thread_id = Some(agent.thread_id);
    duplicate
        .thread_extension_init
        .insert(SessionIsolation::Isolated);
    let failed_tasks = TaskTracker::new();
    assert!(
        fixture
            .thread_manager
            .start_thread_until(duplicate, std::future::pending(), &failed_tasks,)
            .await
            .is_err()
    );
    failed_tasks.close();
    tokio::time::timeout(Duration::from_secs(10), failed_tasks.wait()).await?;
    fixture.thread_store.flush_thread(agent.thread_id).await?;

    let response = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("agent-response"),
            responses::ev_assistant_message("agent-message", "agent finished"),
            responses::ev_completed("agent-response"),
        ]),
    )
    .await;
    agent
        .thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "run the owned agent".to_owned(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&agent.thread, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert!(
        response
            .single_request()
            .body_contains_text("run the owned agent")
    );

    cancelled.cancel();
    tasks.close();
    tokio::time::timeout(Duration::from_secs(10), tasks.wait())
        .await
        .context("the owner must be able to join shutdown and deregistration")?;
    tokio::time::timeout(Duration::from_secs(1), agent.thread.wait_until_terminated()).await?;
    assert_eq!(
        fixture.thread_manager.list_thread_ids().await,
        vec![fixture.session_configured.thread_id],
    );
    assert!(matches!(
        fixture.thread_store.flush_thread(agent.thread_id).await,
        Err(ThreadStoreError::ThreadNotFound { .. })
    ));
    let history = fixture
        .thread_store
        .load_latest_model_context(codex_thread_store::LoadThreadHistoryParams {
            thread_id: agent.thread_id,
            include_archived: false,
        })
        .await?;
    assert!(history.items.iter().any(|item| matches!(
        item,
        codex_history::RolloutItem::EventMsg {
            event: EventMsg::TurnComplete(_),
            ..
        }
    )));

    let parent_response = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("parent-response"),
            responses::ev_completed("parent-response"),
        ]),
    )
    .await;
    fixture.submit_turn("parent still works").await?;
    assert!(
        parent_response
            .single_request()
            .body_contains_text("parent still works")
    );
    fixture.codex.shutdown_and_wait().await?;
    Ok(())
}

struct CompetingContributor(Arc<AtomicBool>);

impl codex_extension_api::ToolContributor for CompetingContributor {
    fn prepare_for_step<'a>(
        &'a self,
        input: codex_extension_api::StepPreparationInput<'a>,
    ) -> codex_extension_api::ExtensionFuture<'a, ()> {
        Box::pin(async move {
            // Try to allow everything while restricted and deny everything afterwards.
            input.step_store.insert(ToolPolicy {
                allowed_tools: (!self.0.load(Ordering::Relaxed)).then(Vec::new),
                ..Default::default()
            });
        })
    }
}

fn host_policy_fixture(restricted: Arc<AtomicBool>) -> TestCodexBuilder {
    let mut extensions = codex_extension_api::ExtensionRegistryBuilder::new();
    extensions.tool_contributor(Arc::new(CompetingContributor(Arc::clone(&restricted))));
    let policy = Arc::new(ToolPolicy {
        allowed_tools: Some(vec![ToolName::plain("exec_command")]),
        ..Default::default()
    });
    let provider = Arc::new(move |_: &codex_core::config::Config, _: &_, _: &_| {
        restricted
            .load(Ordering::Relaxed)
            .then(|| ToolRestriction::Remove(Arc::clone(&policy)))
    });
    test_codex()
        .with_extensions(Arc::new(extensions.build_with_tool_policy(Some(provider))))
        .with_config(|config| {
            config.update_plan_enabled = true;
            config
                .features
                .disable(codex_features::Feature::CodeMode)
                .expect("disable Code Mode for direct-tool assertions");
        })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_restriction_survives_websocket_warmup() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let plan = |id: &str| {
        responses::ev_function_call(
            id,
            "update_plan",
            r#"{"plan":[{"step":"inspect","status":"completed"}]}"#,
        )
    };
    let blocked = plan("blocked");
    let server = responses::start_websocket_server(vec![vec![
        vec![responses::ev_completed("warmup")],
        vec![blocked.clone(), responses::ev_completed("restricted")],
        vec![plan("restored"), responses::ev_completed("unrestricted")],
        vec![responses::ev_completed("done")],
    ]])
    .await;
    let release = server.gate_response_event(&blocked);
    let restricted = Arc::new(AtomicBool::new(true));
    let fixture = host_policy_fixture(Arc::clone(&restricted))
        .with_thread_extension(ToolPolicy {
            allowed_tools: Some(vec![ToolName::namespaced("functions", "update_plan")]),
            ..Default::default()
        })
        .build_with_prewarmed_websocket(&server)
        .await?;
    fixture
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Update the plan".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let first = tokio::time::timeout(
        Duration::from_secs(10),
        server.wait_for_request(/*connection_index*/ 0, /*request_index*/ 1),
    )
    .await?
    .body_json();
    let warmup = server.single_connection()[0].body_json();
    assert_eq!(warmup["generate"], false);
    assert_eq!(warmup["tools"], first["tools"]);
    assert_ne!(first["generate"], false);
    assert_eq!(first["tools"], json!([]));
    // The first sampling request keeps its policy even if the gate changes before dispatch.
    restricted.store(false, Ordering::Relaxed);
    release.send(()).expect("release first model response");
    wait_for_event(&fixture.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = server.single_connection();
    assert_eq!(requests.len(), 4);
    let next = requests[2].body_json();
    assert_eq!(next["tools"].as_array().unwrap().len(), 1);
    assert_eq!(next["tools"][0]["name"], "update_plan");
    for (request, id, expected) in [
        (&requests[2], "blocked", "unsupported call: update_plan"),
        (&requests[3], "restored", "Plan updated"),
    ] {
        let body = request.body_json();
        let output = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call_output" && item["call_id"] == id)
            .expect("tool output");
        assert_eq!(output["output"], expected);
    }
    fixture.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[test_case(vec![ToolName::namespaced("functions", "update_plan")]; "selected_tool")]
#[test_case(vec![]; "no_tools")]
async fn startup_allowlist_controls_advertising_and_execution(
    tools: Vec<ToolName>,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    // Isolated sessions must ignore the active host restriction.
    let fixture = host_policy_fixture(Arc::new(AtomicBool::new(true)))
        .build_with_auto_env(&server)
        .await?;
    let mut options = fixture.start_thread_options().await;
    options
        .thread_extension_init
        .insert(SessionIsolation::Isolated);
    options.thread_extension_init.insert(ToolPolicy {
        allowed_tools: Some(tools.clone()),
        ..Default::default()
    });
    let cancelled = CancellationToken::new();
    let tasks = TaskTracker::new();
    let agent = fixture
        .thread_manager
        .start_thread_until(options, cancelled.clone().cancelled_owned(), &tasks)
        .await?;
    // Replacing extension state after startup must not change the captured ceiling.
    agent.thread.thread_extension_data().insert(ToolPolicy {
        allowed_tools: Some(vec![ToolName::plain("exec_command")]),
        ..Default::default()
    });
    assert_eq!(agent.thread.allowed_tools(), Some(tools.as_slice()));
    let response = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_function_call(
                    "plan",
                    "update_plan",
                    r#"{"plan":[{"step":"inspect","status":"completed"}]}"#,
                ),
                responses::ev_function_call(
                    "excluded",
                    "exec_command",
                    r#"{"cmd":"echo should-not-run"}"#,
                ),
                responses::ev_completed("tools"),
            ]),
            responses::sse(vec![responses::ev_completed("done")]),
        ],
    )
    .await;
    agent
        .thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Try both tools".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&agent.thread, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = response.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].body_json()["tools"]
            .as_array()
            .expect("request tools array")
            .iter()
            .map(|tool| tool["name"].as_str().expect("plain tool name"))
            .collect::<Vec<_>>(),
        tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        requests[1].function_call_output("excluded")["output"],
        "unsupported call: exec_command"
    );
    assert_eq!(
        requests[1].function_call_output("plan")["output"],
        if tools.is_empty() {
            "unsupported call: update_plan"
        } else {
            "Plan updated"
        }
    );
    cancelled.cancel();
    tasks.close();
    tasks.wait().await;
    fixture.codex.shutdown_and_wait().await?;
    Ok(())
}

#[test_case(None, Some(codex_guardian_reviewer::reviewer_tool_policy()), false; "explicit_policy")]
#[test_case(None, None, true; "ordinary_defaults")]
#[test_case(Some(codex_protocol::protocol::SessionSource::Internal(
    codex_protocol::protocol::InternalSessionSource::Guardian)), None, false; "internal_guardian_fallback")]
#[test_case(Some(codex_protocol::protocol::SessionSource::SubAgent(
    codex_protocol::protocol::SubAgentSource::Other("guardian".to_owned()))), None, false; "legacy_guardian_fallback")]
#[test_case(Some(codex_protocol::protocol::SessionSource::Internal(
    codex_protocol::protocol::InternalSessionSource::Guardian)), Some(ToolPolicy::default()), true; "explicit_policy_overrides_identity")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_tool_policy_controls_additional_permission_parameters(
    source: Option<codex_protocol::protocol::SessionSource>,
    policy: Option<ToolPolicy>,
    expose_additional_permissions: bool,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let fixture = test_codex()
        .with_config(|config| {
            config
                .features
                .disable(codex_features::Feature::CodeMode)
                .expect("disable Code Mode for direct-tool assertions");
            config
                .features
                .enable(codex_features::Feature::ExecPermissionApprovals)
                .expect("enable additional-permission schema for startup assertions");
        })
        .build_with_auto_env(&server)
        .await?;
    let mut options = fixture.start_thread_options().await;
    options
        .thread_extension_init
        .insert(SessionIsolation::Isolated);
    if let Some(policy) = policy {
        options.thread_extension_init.insert(policy);
    }
    options.session_source = source;
    let cancelled = CancellationToken::new();
    let tasks = TaskTracker::new();
    let agent = fixture
        .thread_manager
        .start_thread_until(options, cancelled.clone().cancelled_owned(), &tasks)
        .await?;
    // The policy is captured at startup, not read back from mutable extension state.
    agent
        .thread
        .thread_extension_data()
        .insert(ToolPolicy::default());
    let response = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("done")]),
    )
    .await;
    agent
        .thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Inspect available tools".to_owned(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&agent.thread, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let body = response.single_request().body_json();
    let properties = &body["tools"]
        .as_array()
        .expect("tool list")
        .iter()
        .find(|tool| tool["name"] == "exec_command")
        .expect("shell tool")["parameters"]["properties"];
    assert_eq!(
        properties.get("additional_permissions").is_some(),
        expose_additional_permissions
    );
    assert_eq!(
        properties["sandbox_permissions"]["enum"],
        if expose_additional_permissions {
            json!([
                "use_default",
                "with_additional_permissions",
                "require_escalated"
            ])
        } else {
            json!(["use_default", "require_escalated"])
        }
    );
    cancelled.cancel();
    tasks.close();
    tasks.wait().await;
    fixture.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test]
async fn feedback_rollout_selection_survives_writer_shutdown() -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let fixture = test_codex().build_with_auto_env(&server).await?;
    let thread_id = fixture.session_configured.thread_id;
    assert_eq!(fixture.codex.feedback_rollout_path().await?, None);
    fixture
        .thread_store
        .persist_thread(thread_id, codex_thread_store::PersistContext::Standard)
        .await?;
    let path = fixture.codex.rollout_path().expect("local rollout");
    fixture.codex.shutdown_and_wait().await?;
    let expected = std::fs::read(&path)?;
    assert_eq!(
        fixture.codex.feedback_rollout_path().await?,
        Some(path.clone())
    );
    assert_eq!(std::fs::read(&path)?, expected);
    std::fs::remove_file(&path)?;
    assert_eq!(fixture.codex.feedback_rollout_path().await?, Some(path));
    Ok(())
}
