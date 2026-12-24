//! Environment startup failures reach the model, and transient failures can recover next turn.
use super::*;
use codex_core::ThreadEvictionOutcome;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::TurnEnvironmentRequest;
use codex_protocol::protocol::TurnEnvironmentRequests;
use core_test_support::ThreadIdle;
use core_test_support::apps_test_server::AppsTestServer;
use core_test_support::apps_test_server::SEARCH_CALENDAR_LIST_TOOL;
use core_test_support::apps_test_server::SEARCH_CALENDAR_NAMESPACE;
use core_test_support::apps_test_server::apps_enabled_builder;
use core_test_support::apps_test_server::recorded_apps_tool_call_by_call_id;
use core_test_support::exec_server::ExecServerProcess;
use core_test_support::responses::ev_exec_command_call_with_args;
use core_test_support::responses::mount_function_call_agent_response;
use core_test_support::responses::mount_sse_once_match;
use core_test_support::responses::sse_completed;
use core_test_support::test_codex::environment_config_for_selection;
use core_test_support::test_codex::local;
use core_test_support::wait_for_successful_turn;
use pretty_assertions::assert_eq;
use std::sync::atomic::AtomicBool;
use test_case::test_case;
use tokio::task::JoinSet;
use tracing::Subscriber;
use tracing::span::Attributes;
use tracing::span::Id;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context as LayerContext;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use wiremock::matchers::header_exists;

fn request_delta<'a>(before: &Value, after: &'a Value) -> Result<&'a [Value]> {
    assert_eq!(before["tools"], after["tools"]);
    assert_eq!(before["instructions"], after["instructions"]);
    let input = before["input"]
        .as_array()
        .context("original request input")?;
    after["input"]
        .as_array()
        .context("next request input")?
        .strip_prefix(input.as_slice())
        .context("original prompt changed")
}

struct EnvironmentResolutionCounter(Arc<AtomicUsize>);

impl<S: Subscriber> Layer<S> for EnvironmentResolutionCounter {
    fn on_new_span(&self, attributes: &Attributes<'_>, _id: &Id, _context: LayerContext<'_, S>) {
        if attributes.metadata().target() == "codex_core::environment_selection"
            && attributes.metadata().name() == "environments.resolve"
        {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[test_case(true, false, false; "legacy_failed_before_turn")]
#[test_case(false, false, false; "legacy_failed_during_wait")]
#[test_case(true, false, true; "inline_failed_before_turn")]
#[test_case(false, false, true; "inline_failed_during_wait")]
#[test_case(false, true, true; "deferred_failed_during_wait")]
// Keep spawned tasks on the thread with the scoped tracing subscriber.
#[tokio::test(flavor = "current_thread")]
async fn provisioning_failure_reaches_model_and_turn_continues(
    fail_before_turn: bool,
    defer_context: bool,
    truthful_status: bool,
) -> Result<()> {
    const REASON: &str = "This repository is empty. Push an initial commit, then retry.";
    const CALL_ID: &str = "wait-for-failed-environment";
    const SECOND_CALL_ID: &str = "wait-for-failed-environment-again";
    let resolutions = Arc::new(AtomicUsize::new(0));
    // Keep concurrent tests without a subscriber from caching this callsite as disabled.
    let _interest_cache_guard =
        tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _tracing = tracing_subscriber::registry()
        .with(EnvironmentResolutionCounter(Arc::clone(&resolutions)))
        .set_default();
    let server = start_mock_server().await;
    let response_mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_function_call(
                    CALL_ID,
                    "wait_for_environment",
                    &json!({
                        "environment_id": REMOTE_ENVIRONMENT_ID,
                    })
                    .to_string(),
                ),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_assistant_message(
                    "message-1",
                    "I can explain how to initialize the repository.",
                ),
                ev_completed("resp-2"),
            ]),
            sse(vec![
                ev_function_call(
                    SECOND_CALL_ID,
                    "wait_for_environment",
                    &json!({
                        "environment_id": REMOTE_ENVIRONMENT_ID,
                    })
                    .to_string(),
                ),
                ev_completed("resp-3"),
            ]),
            sse(vec![
                ev_assistant_message("message-2", "The repository still needs an initial commit."),
                ev_completed("resp-4"),
            ]),
        ],
    )
    .await;
    let mut builder = test_codex_with_wait_for_environment().with_config(move |config| {
        assert!(
            config
                .features
                .set_enabled(Feature::TruthfulEnvironmentStatus, truthful_status)
                .is_ok()
        );
        assert!(config.features.enable(Feature::DeferredExecutor).is_ok());
    });
    builder = builder.with_model_info_override("gpt-5.5", move |m| {
        m.defer_environment_context = defer_context
    });
    let test = expect_startup(builder.build(&server)).await;
    let resolutions_before_selection = resolutions.load(Ordering::SeqCst);
    let manager = test.thread_manager.environment_manager();
    let provider = Arc::new(FailingNoiseConnectProvider::default());
    manager.materialize_pending_noise_environment(
        REMOTE_ENVIRONMENT_ID.to_string(),
        provider.clone(),
    )?;
    if fail_before_turn {
        manager.report_environment_provisioning_status(
            REMOTE_ENVIRONMENT_ID.to_string(),
            Err(REASON.to_string()),
            provider.clone(),
        )?;
    }
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "inspect the repository".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(TurnEnvironmentRequests::new(
                    test.config.cwd.clone(),
                    vec![TurnEnvironmentRequest {
                        environment_id: REMOTE_ENVIRONMENT_ID.to_string(),
                        cwd: PathUri::from_abs_path(&test.config.cwd),
                        workspace_roots: vec![PathUri::from_abs_path(&test.config.cwd)],
                        config: EnvironmentConfigState::FromThread,
                    }],
                )),
                ..Default::default()
            }),
        )
        .await?;
    wait_for_response_request_count(&response_mock, /*expected_count*/ 1).await;
    if !fail_before_turn {
        provider.called.notified().await;
        manager.report_environment_provisioning_status(
            REMOTE_ENVIRONMENT_ID.to_string(),
            Err(REASON.to_string()),
            provider.clone(),
        )?;
    }
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = response_mock.requests();
    assert_eq!(requests.len(), 2);
    let (output, _) = requests[1]
        .function_call_output_content_and_success(CALL_ID)
        .context("the model should receive the failed wait result")?;
    assert!(
        output.as_deref().is_some_and(|text| text.contains(REASON)),
        "{output:?}"
    );
    if truthful_status {
        let first = requests[0].body_json();
        let second = requests[1].body_json();
        let context = requests[0].message_input_texts("user").join("\n");
        assert!(context.contains(r#"<environment id="remote""#), "{context}");
        assert!(!context.contains("<status>"));
        assert!(!context.contains(REASON));
        let added = request_delta(&first, &second)?;
        assert_eq!(added.len(), 2, "{added:?}");
        assert_eq!(added[0]["type"], "function_call");
        assert_eq!(added[1]["type"], "function_call_output");
        assert_eq!(added[1]["call_id"], CALL_ID);
    } else {
        let failure_request = if fail_before_turn {
            &requests[0]
        } else {
            &requests[1]
        };
        let context = failure_request.message_input_texts("user").join("\n");
        assert!(context.contains("<status>failed</status>"), "{context}");
        assert!(context.contains(REASON), "{context}");
    }

    let initial_resolutions = resolutions.load(Ordering::SeqCst);
    assert!(initial_resolutions > resolutions_before_selection);
    let selections = test.codex.environment_selections().await;
    test.submit_text_turn("check the repository again").await?;
    let requests = response_mock.requests();
    assert_eq!(requests.len(), 4);
    let (output, _) = requests[3]
        .function_call_output_content_and_success(SECOND_CALL_ID)
        .context("the unchanged next turn should receive the original failure")?;
    assert!(
        output.as_deref().is_some_and(|text| text.contains(REASON)),
        "{output:?}"
    );
    assert_eq!(test.codex.environment_selections().await, selections);
    // A retry can fail with the same provisioning error before invoking the provider.
    // Observe attachment resolution itself so preserving the error alone cannot pass.
    assert_eq!(resolutions.load(Ordering::SeqCst), initial_resolutions);
    assert_eq!(
        provider.calls.load(Ordering::Relaxed),
        usize::from(!fail_before_turn)
    );
    Ok(())
}

fn start_executor_relay(
    server: &ExecServerProcess,
    listener: Arc<TcpListener>,
    available: Arc<AtomicBool>,
) -> Result<JoinSet<std::io::Result<()>>> {
    let upstream_address = url::Url::parse(&server.websocket_url)?
        .socket_addrs(|| None)?
        .into_iter()
        .next()
        .context("exec-server should have a loopback address")?;
    let mut proxy_tasks = JoinSet::new();
    proxy_tasks.spawn(async move {
        while let Ok((mut incoming, _)) = listener.accept().await {
            if !available.load(Ordering::SeqCst) {
                // Fail the handshake until the executor becomes available between turns.
                continue;
            }
            let mut outgoing = TcpStream::connect(upstream_address).await?;
            let _ = tokio::io::copy_bidirectional(&mut incoming, &mut outgoing).await;
        }
        Ok::<_, std::io::Error>(())
    });
    Ok(proxy_tasks)
}

#[test_case(false; "inline")]
#[test_case(true; "deferred")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_executor_recovers_from_startup_failure_and_disconnect(
    deferred: bool,
) -> Result<()> {
    const FIRST_CALL_ID: &str = "exec-before-recovery";
    const SECOND_CALL_ID: &str = "exec-after-recovery";
    const MARKER: &str = "recovered.txt";

    let exec_server = ExecServerProcess::start().await?;
    let listener = Arc::new(TcpListener::bind("127.0.0.1:0").await?);
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let available = Arc::new(AtomicBool::new(false));
    let relay =
        || start_executor_relay(&exec_server, Arc::clone(&listener), Arc::clone(&available));
    let mut proxy_tasks = relay()?;

    let server = start_mock_server().await;
    let write = |call, owner| {
        let args = json!({
            "cmd": format!("echo recovered > {MARKER}"),
            "login": false,
            "yield_time_ms": 10_000,
            "environment_id": owner,
        });
        [
            sse(vec![
                ev_function_call(call, "exec_command", &args.to_string()),
                ev_completed(call),
            ]),
            sse(vec![ev_completed(&format!("{call}-done"))]),
        ]
    };
    let remote = REMOTE_ENVIRONMENT_ID;
    let replies = [
        write(FIRST_CALL_ID, remote),
        write(SECOND_CALL_ID, remote),
        write("laptop", LOCAL_ENVIRONMENT_ID),
        write("devbox", remote),
        write("detached", remote),
        write("reattached", remote),
    ]
    .concat();
    let response_mock = mount_sse_sequence(&server, replies).await;
    let mut builder = test_codex()
        .with_model_info_override("gpt-5.5", move |m| m.defer_environment_context = deferred)
        .with_config(|config| {
            assert!(config.features.disable(Feature::DeferredExecutor).is_ok());
            assert!(
                config
                    .features
                    .enable(Feature::TruthfulEnvironmentStatus)
                    .is_ok()
            );
        });
    let test = builder.build(&server).await?;
    let manager = test.thread_manager.environment_manager();
    manager.upsert_environment(
        REMOTE_ENVIRONMENT_ID.to_string(),
        websocket_url,
        /*connect_timeout*/ None,
    )?;
    let environment = manager
        .get_environment(REMOTE_ENVIRONMENT_ID)
        .context("remote environment should be registered")?;
    let devbox = test.config.cwd.join("devbox");
    fs::create_dir(&devbox)?;
    let selection = TurnEnvironmentSelection {
        environment_id: REMOTE_ENVIRONMENT_ID.to_string(),
        cwd: PathUri::from_abs_path(&devbox),
        workspace_roots: vec![PathUri::from_abs_path(&devbox)],
        config: EnvironmentConfigState::FromThread,
        selected_capability_roots: Default::default(),
    };
    let laptop = test.executor_environment().selection().clone();
    test.submit_turn_with_environments("write the marker", Some(vec![laptop.clone(), selection]))
        .await?;
    let selections = test.codex.environment_selections().await;
    let marker_path = devbox.join(MARKER);
    let first_output = response_mock
        .function_call_output_text(FIRST_CALL_ID)
        .context("model should receive the initial tool failure")?;
    if !deferred {
        let tools = tool_names(&response_mock.requests()[0].body_json());
        assert!(!tools.iter().any(|name| name == "environment_info"));
        assert!(!tools.iter().any(|name| name == "wait_for_environment"));
    }
    assert!(
        first_output.contains("Environment `remote` failed to start: ")
            && first_output.contains("failed to connect to exec-server websocket"),
        "{first_output}"
    );
    assert!(!marker_path.as_path().exists());

    // Restore only endpoint availability. The next turn keeps the same environment and
    // workspace, without refreshing the transport or resubmitting environment settings.
    available.store(true, Ordering::SeqCst);
    test.submit_text_turn("try writing the marker again")
        .await?;
    let second_output = response_mock
        .function_call_output_text(SECOND_CALL_ID)
        .context("model should receive the recovered command result")?;
    assert!(
        second_output.contains("Process exited with code 0"),
        "the unchanged next turn should execute successfully: {second_output}"
    );
    assert!(fs::metadata(&marker_path)?.len() > 0);
    fs::remove_file(&marker_path)?;
    assert_eq!(test.codex.environment_selections().await, selections);
    assert!(Arc::ptr_eq(
        &environment,
        &manager
            .get_environment(REMOTE_ENVIRONMENT_ID)
            .context("remote environment should remain registered")?,
    ));

    let laptop_marker = test.config.cwd.join(MARKER);

    // Drop the socket without changing either registration.
    let mut connection = environment
        .subscribe_connection_state()
        .context("remote executor must have a connection watch")?;
    proxy_tasks.shutdown().await;
    available.store(false, Ordering::SeqCst);
    let _reconnected = relay()?;
    connection
        .wait_for(|s| *s != codex_exec_server::EnvironmentConnectionState::Connected)
        .await?;

    for (online, marker, call) in [
        (false, &laptop_marker, "laptop"),
        (true, &marker_path, "devbox"),
    ] {
        available.store(online, Ordering::SeqCst);
        test.submit_text_turn("write again").await?;
        assert!(
            marker.exists(),
            "{call} wrote to the wrong workspace or failed"
        );
        let requests = response_mock.requests();
        let [.., prior, turn, result] = requests.as_slice() else {
            anyhow::bail!("missing request or result for {call}")
        };
        let turn = turn.body_json();
        let result = result.body_json();
        let added = request_delta(&prior.body_json(), &turn)?;
        assert_eq!(added.len(), 1, "{added:?}");
        assert_eq!(added[0]["content"][0]["text"], "write again");
        let added = request_delta(&turn, &result)?;
        assert_eq!(added.len(), 2, "{added:?}");
        assert_eq!(added[1]["call_id"], call);
    }

    fs::remove_file(&marker_path)?;
    fs::remove_file(&laptop_marker)?;
    test.submit_turn_with_environments("try the devbox", Some(vec![laptop]))
        .await?;
    let error = response_mock
        .function_call_output_text("detached")
        .context("detached call result")?;
    assert!(error.contains("unknown turn environment id"), "{error}");
    assert!(!marker_path.exists());
    assert!(!laptop_marker.exists());

    test.submit_turn_with_environments("try after reattaching", Some(selections))
        .await?;
    assert!(marker_path.exists());
    Ok(())
}

#[test_case(Some("laptop configuration failed"), false; "unchanged grant reconnects to the original executor")]
#[test_case(None, true; "revocation disables only the remote on resume")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_keeps_offline_workspace_across_spawn_and_resume(
    laptop_error: Option<&str>,
    revoked: bool,
) -> Result<()> {
    const TARGETS: [&str; 3] = ["default", "local", REMOTE_ENVIRONMENT_ID];

    let exec_server = ExecServerProcess::start().await?;
    let listener = Arc::new(TcpListener::bind("127.0.0.1:0").await?);
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let available = Arc::new(AtomicBool::new(false));
    let _relay = start_executor_relay(&exec_server, listener, Arc::clone(&available))?;

    let server = start_mock_server().await;
    let worker_reply =
        |body| mount_sse_once_match(&server, header_exists("x-openai-subagent"), body);
    let worker_turn = async |phase: &str| {
        let mut events = vec![ev_function_call_with_namespace(
            phase,
            SEARCH_CALENDAR_NAMESPACE,
            SEARCH_CALENDAR_LIST_TOOL,
            "{}",
        )];
        for target in TARGETS {
            let id = format!("{phase}-{target}");
            let mut args = json!({"cmd": format!("mkdir {id}")});
            if target != "default" {
                args["environment_id"] = json!(target);
            }
            events.push(ev_exec_command_call_with_args(&id, &args));
        }
        events.push(ev_completed(phase));
        worker_reply(sse(events)).await;
        worker_reply(sse_completed(phase)).await
    };
    let spawned = worker_turn("spawn").await;
    let resumed = worker_turn("resume").await;
    mount_sse_once(
        &server,
        sse(vec![
            ev_function_call_with_namespace(
                "spawn",
                "collaboration",
                "spawn_agent",
                r#"{"task_name":"worker","message":"Check both workspaces","fork_turns":"none"}"#,
            ),
            ev_completed("spawn"),
        ]),
    )
    .await;
    mount_sse_once(&server, sse_completed("spawned")).await;
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.thread_lifecycle_contributor(Arc::new(ThreadIdle));
    let apps = AppsTestServer::mount(&server).await?;
    let mut builder = apps_enabled_builder(apps.chatgpt_base_url)
        // V3 worker completion does not resample the parent.
        .with_model_info_override("gpt-5.6-sol", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V3);
        })
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            for feature in [Feature::Collab, Feature::MultiAgentV2] {
                assert!(config.features.enable(feature).is_ok());
            }
            for feature in [
                Feature::SubagentThreadEnvironments,
                Feature::DeferredExecutor,
            ] {
                assert!(config.features.disable(feature).is_ok());
            }
        });
    let test = builder.build(&server).await?;
    let manager = test.thread_manager.environment_manager();
    manager.upsert_environment(
        REMOTE_ENVIRONMENT_ID.to_string(),
        websocket_url,
        /*connect_timeout*/ None,
    )?;
    let remote = test.config.cwd.join("remote");
    fs::create_dir(&remote)?;
    let selection = TurnEnvironmentSelection {
        environment_id: REMOTE_ENVIRONMENT_ID.to_string(),
        cwd: PathUri::from_abs_path(&remote),
        workspace_roots: vec![PathUri::from_abs_path(&remote)],
        config: EnvironmentConfigState::FromThread,
        selected_capability_roots: Default::default(),
    };
    let threads = &test.thread_manager;
    let mut laptop = local(test.config.cwd.clone());
    if let Some(error) = laptop_error {
        laptop.config = EnvironmentConfigState::Failed(error.into());
    }
    test.submit_turn_with_environments("Spawn a worker", Some(vec![laptop, selection.clone()]))
        .await?;

    // Check where every command actually ran, as well as what the worker was told.
    let check_worker_turn = async |phase: &str, replies: &ResponseMock, remote_writable| {
        recorded_apps_tool_call_by_call_id(&server, phase).await;
        let output = |id| replies.function_call_output_text(&format!("{phase}-{id}"));
        for (target, cwd, writable) in [
            ("local", &test.config.cwd, laptop_error.is_none()),
            (REMOTE_ENVIRONMENT_ID, &remote, remote_writable),
        ] {
            for id in TARGETS {
                let path = cwd.join(format!("{phase}-{id}"));
                assert_eq!(path.is_dir(), writable && id == target, "{path:?}");
            }
            if !writable {
                assert_eq!(
                    output(target),
                    Some(format!("Selected environment `{target}` is unavailable.")),
                );
            }
        }
        assert_eq!(
            output("default").as_deref(),
            Some("environment_id is required when multiple environments are selected."),
        );
    };
    let id = test.codex.resolve_agent_reference("/root/worker").await?;
    let worker = threads.get_thread(id).await?;
    ThreadIdle::wait(&test.codex).await;
    ThreadIdle::wait(&worker).await;
    check_worker_turn("spawn", &spawned, /*remote_writable*/ false).await;
    assert_eq!(
        threads.try_evict_v2_thread(worker).await?,
        ThreadEvictionOutcome::Evicted
    );
    if !revoked {
        // The grant is verifiable before the executor reconnects.
        threads.ensure_multi_agent_v2_child_loaded(id).await?;
    }

    // Prove the remote is writable so a failed connection can't mask a stale grant.
    available.store(true, Ordering::SeqCst);
    let mkdir = json!({"cmd": "mkdir recovered", "environment_id": REMOTE_ENVIRONMENT_ID});
    let reply =
        mount_function_call_agent_response(&server, "recovery", &mkdir.to_string(), "exec_command")
            .await;
    test.submit_text_turn("Verify remote recovery").await?;
    assert!(
        remote.join("recovered").is_dir(),
        "{:?}",
        reply.completion.function_call_output_text("recovery")
    );
    ThreadIdle::wait(&test.codex).await;
    if revoked {
        // A retry loses the parent's binding, even though its settings are now read-only.
        test.codex
            .environment_failed(&selection, "offline".into())
            .await?;
        manager
            .remove_environment(REMOTE_ENVIRONMENT_ID)
            .context("registration")?;
        let mut grant = environment_config_for_selection(&test.config, &selection);
        grant.permission_profile =
            PermissionProfileSnapshot::legacy(PermissionProfile::read_only());
        test.codex.environment_ready(&selection, grant).await?;
        threads.ensure_multi_agent_v2_child_loaded(id).await?;
    }

    // A replacement under the same name must not receive the worker's command.
    manager.upsert_environment(
        REMOTE_ENVIRONMENT_ID.into(),
        server.uri(),
        /*connect_timeout*/ None,
    )?;
    let worker = threads.get_thread(id).await?;
    if !revoked {
        // FromThread must survive eviction so discovery still reads the executor's roots.
        let selections = worker.environment_selections().await;
        assert!(selections.contains(&selection), "{selections:?}");
    }
    worker
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Check both workspaces again".into(),
            text_elements: vec![],
        }]))
        .await?;
    wait_for_successful_turn(&worker).await;
    check_worker_turn("resume", &resumed, !revoked).await;
    Ok(())
}
