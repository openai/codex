use super::*;
use crate::app_server_session::AppServerSession;
use crate::app_server_session::ResumeModelSettings;
use crate::legacy_core::config::ConfigBuilder;
use app_test_support::create_fake_paginated_rollout;
use app_test_support::create_fake_rollout;
use app_test_support::rollout_path;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::ServerNotification;
use codex_protocol::ThreadId;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

async fn test_server(
    tool_arguments: Value,
    older_messages: usize,
) -> color_eyre::Result<(TempDir, AppServerSession, String, String)> {
    let codex_home = tempfile::tempdir()?;
    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await?;
    let target = create_fake_paginated_rollout(
        codex_home.path(),
        "2026-01-02T00-00-00",
        "2026-01-02T00:00:00Z",
        "Persisted test task",
        Some(config.model_provider_id.as_str()),
        /*git_info*/ None,
    )
    .map_err(|error| color_eyre::eyre::eyre!("failed to create test rollout: {error}"))?;
    let path = rollout_path(codex_home.path(), "2026-01-02T00-00-00", &target);
    let mut records = std::fs::read_to_string(&path)?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    let start = json!({
        "type": "task_started",
        "turn_id": "persisted-turn",
        "model_context_window": null
    });
    let messages = (0..older_messages).map(|i| {
        json!({
            "type": "item_completed",
            "thread_id": target,
            "turn_id": "persisted-turn",
            "item": {
                "type": "AgentMessage",
                "id": format!("older-{i}"),
                "phase": "commentary",
                "content": [{"type":"Text","text":"Working"}]
            },
            "completed_at_ms": 0
        })
    });
    for payload in std::iter::once(start).chain(messages).chain([
        json!({
            "type": "item_completed",
            "thread_id": target,
            "turn_id": "persisted-turn",
            "item": {
                "type": "AgentMessage",
                "id": "persisted-message",
                "phase": "final_answer",
                "content": [{"type": "Text", "text": "Persisted assistant output".repeat(120)}]
            },
            "completed_at_ms": 0
        }),
        json!({
            "type": "item_completed",
            "thread_id": target,
            "turn_id": "persisted-turn",
            "item": {
                "type": "DynamicToolCall",
                "id": "persisted-tool",
                "namespace": "codex_tui",
                "tool": "list_threads",
                "arguments": tool_arguments,
                "status": "completed",
                "success": true
            },
            "completed_at_ms": 0
        }),
        json!({
            "type": "task_complete",
            "turn_id": "persisted-turn",
            "last_agent_message": "Persisted assistant output"
        }),
    ]) {
        serde_json::from_value::<codex_protocol::protocol::EventMsg>(payload.clone())?;
        records.push(json!({
            "timestamp": "2026-01-02T00:00:00Z",
            "ordinal": records.len(),
            "type": "event_msg",
            "payload": payload
        }));
    }
    let records = records
        .into_iter()
        .map(|record| record.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(path, format!("{records}\n"))?;
    let mut server = crate::start_embedded_app_server_for_picker(&config).await?;
    let source = server
        .start_thread(&config)
        .await?
        .session
        .thread_id
        .to_string();
    server
        .resume_thread(
            &crate::test_support::client_settings(&config),
            config,
            ThreadId::from_string(&target)?,
            ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    Ok((codex_home, server, source, target))
}

async fn call_tool(
    server: &AppServerSession,
    source: &str,
    name: &str,
    arguments: Value,
) -> DynamicToolCallResponse {
    let (_status_sender, status_receiver) = broadcast::channel(/*capacity*/ 8);
    execute(
        server.request_handle(),
        DynamicToolCallParams {
            supported_result_format: None,
            thread_id: source.to_string(),
            turn_id: "persisted-turn".to_string(),
            call_id: "call-1".to_string(),
            namespace: Some(NAMESPACE.to_string()),
            tool: name.to_string(),
            arguments,
        },
        ThreadStartParams {
            dynamic_tools: Some(tool_specs()),
            ephemeral: Some(true),
            ..ThreadStartParams::default()
        },
        Features::with_defaults(),
        status_receiver,
        /*origin*/ None,
    )
    .await
}

#[tokio::test]
async fn cancelling_discovery_releases_new_and_unclaimed_resumed_threads() {
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use codex_app_server_client::CloudOperation;

    for resumed in [false, true] {
        let id = ThreadId::new();
        let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 1);
        let client = AppServerClient::Cloud(client);
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let tx = AppEventSender::new(tx);
        let lock = tx.background_resumes.for_thread(id);
        let (target, registration) = if resumed {
            (
                PendingTarget::Resumed(tx, id),
                Some(lock.clone().lock_owned().await),
            )
        } else {
            (PendingTarget::New(id.to_string()), None)
        };
        let mut subscription = PendingSubscription {
            handle: client.request_handle(),
            target: Some(target),
            registration,
        };
        let mut tool = Box::pin(async move {
            subscription
                .validate(std::future::pending::<Result<(), String>>())
                .await
        });
        assert!(futures::poll!(&mut tool).is_pending());
        drop(tool);
        tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
            if resumed {
                let Some(AppEvent::DynamicToolResumeFailed { thread_id, release, .. }) = events.recv().await else {
                    panic!("expected a subscription ownership check");
                };
                assert_eq!(thread_id, id);
                assert!(lock.try_lock().is_err());
                release.send(Default::default()).unwrap();
            }
            let command = commands.recv().await.unwrap();
            let CloudOperation::Request(request) = command.operation else {
                panic!("expected an unsubscribe request");
            };
            assert!(matches!(*request, ClientRequest::ThreadUnsubscribe { params, .. } if params.thread_id == id.to_string()));
            command.response.send(Ok(Ok(json!({"status": "unsubscribed"})))).unwrap();
            assert!(!*lock.lock().await);
        }).await.unwrap();
    }
}

fn background_thread(id: ThreadId) -> Value {
    json!({
        "id": id, "sessionId": "session", "preview": "", "ephemeral": false,
        "modelProvider": "openai", "createdAt": 0, "updatedAt": 0,
        "status": {"type": "idle"}, "cwd": "/workspace", "cliVersion": "",
        "source": "cli", "turns": []
    })
}

#[tokio::test]
async fn cancelled_registration_waits_for_the_ui_before_releasing_ownership() {
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;

    for accepted in [false, true] {
        let id = ThreadId::new();
        let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 1);
        let client = AppServerClient::Cloud(client);
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let tx = AppEventSender::new(tx);
        let lock = tx.background_resumes.for_thread(id);
        let subscription = PendingSubscription {
            handle: client.request_handle(),
            target: Some(PendingTarget::Resumed(tx.clone(), id)),
            registration: Some(lock.clone().lock_owned().await),
        };
        let thread = serde_json::from_value(background_thread(id)).unwrap();
        let registration =
            register_background_thread(Some(&tx), thread, /*task_tools_available*/ false);
        let mut tool = Box::pin(subscription.acknowledge(registration));
        assert!(futures::poll!(&mut tool).is_pending());
        let AppEvent::DynamicToolThreadStarted { registered, .. } = events.try_recv().unwrap()
        else {
            panic!("expected registration");
        };
        drop(tool);
        assert!(lock.try_lock().is_err());
        tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
            if accepted {
                registered.send(()).unwrap();
            } else {
                drop(registered);
                let Some(AppEvent::DynamicToolResumeFailed {
                    thread_id, release, ..
                }) = events.recv().await
                else {
                    panic!("a rejected registration must check for existing subscribers");
                };
                assert_eq!(thread_id, id);
                // A live UI subscriber retains ownership on this backend.
                drop(release);
            }
            assert_eq!(*lock.lock().await, accepted);
        })
        .await
        .unwrap();
        assert!(commands.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_background_discovery_does_not_block_validation() {
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;

    for attached in [true, false] {
        // Keep the host connected without answering any discovery request.
        let (client, _commands, _events) = CloudClient::channel(/*capacity*/ 2);
        let client = AppServerClient::Cloud(client);
        let mut features = Features::with_defaults();
        features.set_enabled(Feature::CliDaybreak, !attached);
        let mut thread: Thread =
            serde_json::from_value(background_thread(ThreadId::new())).unwrap();
        thread.attached_to_thread_id = attached.then(|| ThreadId::new().to_string());
        let error = tokio::time::timeout(
            Duration::from_secs(/*secs*/ 6),
            background_turn_program(
                &features,
                &client.request_handle(),
                &thread,
                BackgroundModel {
                    model: "test",
                    provider: "openai",
                    supports_selector: true,
                },
                Some(true),
                BackgroundConfig::Resumed(&thread.cwd),
            ),
        )
        .await
        .expect("discovery blocked validation")
        .unwrap_err();
        if attached {
            assert!(
                error.contains("Could not verify Standard access"),
                "{error}"
            );
        } else {
            assert!(error.contains("Account discovery timed out"), "{error}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_resume_config_leaves_automatic_daybreak_with_the_host() {
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use codex_app_server_client::CloudOperation;

    let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 2);
    let client = AppServerClient::Cloud(client);
    let handle = client.request_handle();
    let mut thread: Thread = serde_json::from_value(background_thread(ThreadId::new())).unwrap();
    thread.daybreak_program_propagation_enrolled = Some(true);
    let mut features = Features::with_defaults();
    features.set_enabled(Feature::CliDaybreak, /*enabled*/ true);
    let lookup = background_turn_program(
        &features,
        &handle,
        &thread,
        BackgroundModel {
            model: "test",
            provider: "openai",
            supports_selector: true,
        },
        /*enabled*/ None,
        BackgroundConfig::Resumed(&thread.cwd),
    );
    let host = async {
        loop {
            let command = commands.recv().await.unwrap();
            let CloudOperation::Request(request) = command.operation else {
                panic!("expected a request");
            };
            let response = match *request {
                ClientRequest::GetAccount { .. } => json!({
                    "account": {"type": "chatgpt", "email": null, "planType": "plus"},
                    "requiresOpenaiAuth": true,
                }),
                ClientRequest::ModelList { .. } => json!({"data": [{
                    "id": "test", "model": "test", "displayName": "Test", "description": "",
                    "hidden": false, "supportedReasoningEfforts": [],
                    "defaultReasoningEffort": "medium", "isDefault": true,
                    "availableAccessPrograms": {"cyber": ["daybreakBlue"]}
                }], "nextCursor": null}),
                // Hold the response channel open while the config probe times out.
                ClientRequest::ConfigRead { .. } => break command.response,
                _ => panic!("unexpected background request"),
            };
            command.response.send(Ok(Ok(response))).unwrap();
        }
    };
    let (program, _pending) = tokio::time::timeout(Duration::from_secs(/*secs*/ 6), async {
        tokio::join!(lookup, host)
    })
    .await
    .expect("config discovery blocked the turn");
    assert_eq!(program.unwrap(), None);
}

#[tokio::test]
async fn failed_background_validation_releases_only_the_requested_subscription() {
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use codex_app_server_client::CloudOperation;
    use codex_app_server_protocol::JSONRPCErrorError;
    use std::sync::Arc;

    for (mismatch, saved, required, account) in [
        (false, None, false, "chatgpt"),
        (false, None, false, "gateway"),
        (true, None, false, "chatgpt"),
        (false, Some(false), false, "chatgpt"),
        (false, Some(true), false, "chatgpt"),
        (false, Some(false), false, "unavailable"),
        (false, Some(false), false, "apiKey"),
        (false, Some(false), true, "unavailable"),
        (false, Some(false), true, "missing"),
        (false, Some(false), true, "apiKey"),
        (false, Some(true), false, "apiKey"),
        (false, Some(true), false, "legacyKey"),
        (false, Some(false), true, "gcp"),
    ] {
        let target = ThreadId::new();
        let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 4);
        let client = AppServerClient::Cloud(client);
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let tx = AppEventSender::new(tx);
        let mut features = Features::with_defaults();
        // Both attached-chat cases require catalog validation but no account lookup.
        let provider = if account == "gateway" {
            "gateway"
        } else {
            "openai"
        };
        features.set_enabled(
            Feature::CliDaybreak,
            saved.is_some() || provider == "gateway",
        );
        let caller = client.request_handle();
        let mut call = Box::pin(execute_inner(
            caller.clone(),
            &caller,
            DynamicToolCallParams {
                supported_result_format: None,
                thread_id: ThreadId::new().to_string(),
                turn_id: "turn".into(),
                call_id: "call".into(),
                namespace: Some(NAMESPACE.into()),
                tool: "send_message_to_thread".into(),
                arguments: json!({"threadId": target, "prompt": "hello"}),
            },
            ThreadStartParams::default(),
            features,
            broadcast::channel(/*capacity*/ 1).1,
            Some(ToolOrigin::AppServer(&tx)),
        ));
        let mut released = false;
        let error = loop {
            tokio::select! {
                result = &mut call => break result.unwrap_err(),
                event = events.recv() => {
                    let Some(AppEvent::DynamicToolResumeFailed { thread_id, release, .. }) = event else {
                        panic!("a rejected turn must not register a task");
                    };
                    assert_eq!(thread_id, target);
                    release.send(Arc::default()).unwrap();
                }
                Some(command) = commands.recv() => {
                    let CloudOperation::Request(request) = command.operation else {
                        panic!("expected a request");
                    };
                    let mut thread = background_thread(target);
                    let response = match *request {
                        ClientRequest::ThreadRead { .. } => {
                            if saved.is_some() {
                                thread["daybreakEnabled"] = json!(saved);
                            } else {
                                thread["attachedToThreadId"] = json!(ThreadId::new());
                            }
                            Ok(json!({"thread": thread}))
                        }
                        ClientRequest::ThreadResume { .. } => {
                            if mismatch {
                                thread["id"] = json!(ThreadId::new());
                            }
                            Ok(json!({"thread": thread, "model": "test", "modelProvider": provider,
                                "cwd": "/workspace", "approvalPolicy": "never", "approvalsReviewer": "user",
                                "sandbox": {"type": "readOnly"}}))
                        }
                        ClientRequest::ModelList { .. } if required || (account == "apiKey" && saved == Some(true)) =>
                            Ok(json!({"data": [{
                                "id": "test", "model": "test", "displayName": "Test", "description": "",
                                "hidden": false, "supportedReasoningEfforts": [],
                                "defaultReasoningEffort": "medium", "isDefault": true,
                                "availableAccessPrograms": {"cyber": if required {
                                    vec!["daybreakBlue"]
                                } else {
                                    vec!["standard", "daybreakBlue"]
                                }}
                            }], "nextCursor": null})),
                        ClientRequest::ModelList { .. } if !mismatch => Err(JSONRPCErrorError {
                            code: -32603, message: "catalog unavailable".into(), data: None
                        }),
                        ClientRequest::GetAccount { .. } if !mismatch && saved.is_some() => match account {
                            "unavailable" => Err(JSONRPCErrorError {
                                code: -32603, message: "account unavailable".into(), data: None
                            }),
                            "missing" => Ok(json!({"account": null, "requiresOpenaiAuth": true})),
                            "legacyKey" => Ok(json!({"account": {"type": "apiKey"}, "requiresOpenaiAuth": true})),
                            "chatgpt" => Ok(json!({"account": {"type": "chatgpt", "email": null, "planType": "plus"}, "requiresOpenaiAuth": true})),
                            kind => Ok(json!({"account": {"type": kind}, "requiresOpenaiAuth": true})),
                        },
                        ClientRequest::ExperimentalFeatureList { .. } if account == "apiKey" => Err(JSONRPCErrorError {
                            code: -32603, message: "features unavailable".into(), data: None
                        }),
                        ClientRequest::ExperimentalFeatureList { .. } if account == "legacyKey" => Err(JSONRPCErrorError {
                            code: -32601, message: "method not found".into(), data: None
                        }),
                        ClientRequest::ThreadUnsubscribe { params, .. } => {
                            assert_eq!(params.thread_id, target.to_string());
                            released = true;
                            Ok(json!({"status": "unsubscribed"}))
                        }
                        _ => panic!("unexpected request during validation"),
                    };
                    command.response.send(Ok(response)).unwrap();
                }
            }
        };
        assert!(released, "{error}");
        let expected = if mismatch {
            "different thread"
        } else if saved == Some(true) && account == "apiKey" {
            "Could not verify Daybreak API-key forwarding"
        } else if required {
            "test requires Daybreak"
        } else if saved.is_some() {
            "Could not verify the saved Daybreak choice"
        } else {
            "Could not verify Standard access"
        };
        assert!(error.contains(expected), "{error}");
    }
}

fn turn_summary(turn: &Turn, include_outputs: bool, output_chars: usize) -> Value {
    summarize_turn(turn, include_outputs, output_chars, &mut HashMap::new())
}

fn response_json(response: DynamicToolCallResponse) -> Value {
    assert!(response.success, "tool call failed: {response:?}");
    let [DynamicToolCallOutputContentItem::InputText { text }] = response.content_items.as_slice()
    else {
        panic!("expected one JSON text response")
    };
    serde_json::from_str(text).expect("dynamic tool response should contain JSON")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_thread_returns_the_newest_twenty_items_in_order() -> color_eyre::Result<()> {
    let (_home, server, source, target) = test_server(json!({}), /*older_messages*/ 25).await?;
    let mut expected = (7..25).map(|i| format!("older-{i}")).collect::<Vec<_>>();
    expected.extend([
        "persisted-message".to_string(),
        "persisted-tool".to_string(),
    ]);
    for include_outputs in [false, true] {
        let read = response_json(
            call_tool(
                &server,
                &source,
                "read_thread",
                json!({
                    "threadId": target, "includeOutputs": include_outputs
                }),
            )
            .await,
        );
        assert_eq!(read["pathScope"], "source chat only");
        assert_eq!(read["ownerGroupScope"], "this response only");
        let ids = read["turns"][0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, expected);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_read_preserves_answer_in_next_model_request() -> color_eyre::Result<()> {
    let (_home, app_server, source, target) = test_server(
        json!({"padding": "supporting tool arguments".repeat(4_000)}),
        /*older_messages*/ 0,
    )
    .await?;
    let mock_server = responses::start_mock_server().await;
    let call_id = "read-task";
    let mock = responses::mount_sse_sequence(
        &mock_server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call_with_namespace(
                    call_id,
                    NAMESPACE,
                    "read_thread",
                    &json!({"threadId": target}).to_string(),
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("resp-2"),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let home = tempfile::tempdir()?;
    let base_url = mock_server.uri();
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
model = "gpt-5.5"
model_provider = "readback-test"
tool_output_token_limit = 2500
[model_providers.readback-test]
name = "Readback test"
base_url = "{base_url}/v1"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
"#
        ),
    )?;
    let config = ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .build()
        .await?;
    let mut model_server = crate::start_embedded_app_server_for_picker(&config).await?;
    let started: codex_app_server_protocol::ThreadStartResponse =
        request(&model_server.request_handle(), |request_id| {
            ClientRequest::ThreadStart {
                request_id,
                params: ThreadStartParams {
                    dynamic_tools: Some(tool_specs()),
                    ..ThreadStartParams::default()
                },
            }
        })
        .await
        .map_err(|error| color_eyre::eyre::eyre!(error))?;
    let _: TurnStartResponse = request(&model_server.request_handle(), |request_id| {
        ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: started.thread.id,
                input: vec![UserInput::Text {
                    text: "Read the completed task".to_string(),
                    text_elements: Vec::new(),
                }],
                ..TurnStartParams::default()
            },
        }
    })
    .await
    .map_err(|error| color_eyre::eyre::eyre!(error))?;
    let result = call_tool(
        &app_server,
        &source,
        "read_thread",
        json!({"threadId": target}),
    )
    .await;
    let expected = response_json(result.clone());
    assert_eq!(expected["truncated"], true);
    assert_eq!(expected["pathScope"], "source chat only");
    assert_eq!(
        expected["turns"][0]["items"],
        json!([{
            "type": "agentMessage", "id": "persisted-message", "phase": "final_answer",
            "text": "Persisted assistant output".repeat(120)
        }])
    );
    assert_eq!(expected["page"]["order"], "newest_first");
    tokio::time::timeout(Duration::from_secs(/*secs*/ 30), async {
        while let Some(event) = model_server.next_event().await {
            match event.event {
                codex_app_server_client::AppServerEvent::ServerRequest(request) => {
                    if let codex_app_server_protocol::ServerRequest::DynamicToolCall {
                        request_id,
                        params,
                    } = *request
                    {
                        assert_eq!(params.call_id, call_id);
                        model_server
                            .resolve_server_request(request_id, serde_json::to_value(&result)?)
                            .await?;
                    }
                }
                codex_app_server_client::AppServerEvent::ServerNotification(notification) => {
                    if let codex_app_server_protocol::ServerNotification::TurnCompleted(_) =
                        *notification
                    {
                        return Ok::<_, color_eyre::eyre::Report>(());
                    }
                }
                codex_app_server_client::AppServerEvent::CloudInventoryChanged(_)
                | codex_app_server_client::AppServerEvent::ThreadStreamReconnected(_)
                | codex_app_server_client::AppServerEvent::ThreadStreamDisconnected(_) => {}
                codex_app_server_client::AppServerEvent::Lagged { .. }
                | codex_app_server_client::AppServerEvent::Disconnected { .. } => {
                    panic!("lost app-server events during the tool round trip");
                }
            }
        }
        panic!("app server disconnected before turn completion");
    })
    .await??;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let output = requests[1].function_call_output(call_id);
    let text = output["output"].as_str().expect("text response");
    assert!(text.len() > 999);
    assert!(text.len() <= response::MAX_RESPONSE_BYTES);
    assert_eq!(serde_json::from_str::<Value>(text)?, expected);
    model_server.shutdown().await?;
    Ok(())
}

#[test]
fn delegated_prompts_match_desktop_xml_contract() {
    for (namespace, kind, expected) in [
        ("codex_tui", Some(FunctionCallOutputKind::Delegation), true),
        ("codex_app", None, true),
        ("codex_app", Some(FunctionCallOutputKind::ToolResult), false),
        ("codex_app", Some(FunctionCallOutputKind::Automation), false),
        ("untrusted", Some(FunctionCallOutputKind::Delegation), false),
    ] {
        let item = ThreadItemPayload::FunctionCallOutput {
            id: "delivery".into(),
            name: "send_message_to_thread".into(),
            namespace: Some(namespace.into()),
            output: FunctionCallOutputBody::Text(delegated_prompt("thread-1", "Check status")),
            kind,
            is_steer: false,
        };
        assert_eq!(
            parse_delegated_tool_output(&item),
            expected.then(|| ("thread-1".to_string(), "Check status".to_string()))
        );
    }
    assert_eq!(
        delegated_prompt("thread-1", "Check <main> & report > status"),
        "<codex_delegation>\n  <source_thread_id>thread-1</source_thread_id>\n  <input>Check &lt;main&gt; &amp; report &gt; status</input>\n</codex_delegation>"
    );
    assert!(
        validate_prompt(
            &delegated_prompt("thread-1", &"&".repeat(MAX_INPUT_BYTES)),
            MAX_DELEGATED_INPUT_BYTES,
        )
        .is_err()
    );
}

#[test]
fn activity_metadata_is_retained_without_including_outputs() -> color_eyre::Result<()> {
    let assistant_text = "Working".repeat(400);
    let turn: Turn = serde_json::from_value(json!({
        "id": "turn-1",
        "status": "completed",
        "items": [
            {"type": "reasoning", "id": "thought-1", "summary": ["Thinking"], "content": ["Private reasoning"]},
            {"type": "commandExecution", "id": "command-1", "command": "cargo test", "cwd": "/tmp",
                "status": "completed", "commandActions": [], "aggregatedOutput": "Command output", "exitCode": 0},
            {"type": "fileChange", "id": "patch-1", "status": "completed",
                "changes": [{"path": "src/main.rs", "kind": {"type": "add"}, "diff": "+hello"}]},
            {"type": "mcpToolCall", "id": "mcp-1", "server": "docs", "tool": "search",
                "status": "completed", "arguments": {}},
            {"type": "userMessage", "id": "user-1", "content": [
                {"type": "text", "text": delegated_prompt("source-1", "Check <main> & status")},
                {"type": "skill", "name": "debug", "path": "/tmp/SKILL.md"},
                {"type": "mention", "name": "docs", "path": "app://docs"}
            ]},
            {"type": "agentMessage", "id": "assistant-1", "text": assistant_text, "phase": "commentary"},
            {"type": "webSearch", "id": "web-1", "query": "latest docs", "action": null},
            {"type": "sleep", "id": "sleep-1", "durationMs": 1000},
            {"type": "imageGeneration", "id": "image-1", "status": "completed",
                "revisedPrompt": "a cat", "result": "image bytes"},
            {"type": "enteredReviewMode", "id": "review-1", "review": "review changes"},
            {"type": "functionCallOutput", "id": "delegation-1", "name": "send_message_to_thread",
                "namespace": "codex_tui", "output": delegated_prompt("source-2", "Follow <up> & report")},
            {"type": "functionCallOutput", "id": "prompt-1", "name": "assign", "namespace": "tasks",
                "kind": "delegation", "isSteer": true, "output": "Check the build"},
            {"type": "functionCallOutput", "id": "receipt-1", "name": "assign", "namespace": "tasks",
                "kind": "toolResult", "output": "Delivery confirmed"},
            {"type": "functionCallOutput", "id": "automation-1", "name": "send_message_to_thread",
                "namespace": "codex_tui", "kind": "automation",
                "output": delegated_prompt("source-3", "Scheduled work")},
            {"type": "functionCallOutput", "id": "compact", "name": "assign", "namespace": "tasks",
                "kind": "delegation", "output": concat!(
                    "<codex_delegation><source_thread_id>source-4</source_thread_id>",
                    "<source_orbit_id>orbit</source_orbit_id>",
                    "<input>Check &lt;main&gt; &amp; report</input></codex_delegation>"
                )},
            {"type": "functionCallOutput", "id": "handoff", "name": "handoff_thread",
                "namespace": "codex_app", "kind": "delegation",
                "output": delegated_prompt("source-5", "Continue <review>")}
        ]
    }))?;

    let summary = response_json(
        success_response(turn_summary(
            &turn,
            /*include_outputs*/ false,
            DEFAULT_OUTPUT_CHARS,
        ))
        .expect("task response"),
    );
    assert_eq!(
        summary["items"],
        json!([
            {"type": "reasoning", "id": "thought-1", "summary": ["Thinking"]},
            {"type": "commandExecution", "id": "command-1", "command": "cargo test", "cwd": "/tmp", "exitCode": 0, "status": "completed", "durationMs": null},
            {"type": "fileChange", "id": "patch-1", "status": "completed",
                "changes": [{"path": "src/main.rs", "kind": {"type": "add"}}]},
            {"type": "mcpToolCall", "id": "mcp-1", "server": "docs", "tool": "search", "arguments": {}, "status": "completed", "durationMs": null},
            {"type": "userMessage", "id": "user-1", "content": [
                {"type": "text", "text": delegated_prompt("source-1", "Check <main> & status"),
                    "codexDelegation": {"sourceThreadId": "source-1", "input": "Check <main> & status"}},
                {"type": "skill", "name": "debug", "path": "/tmp/SKILL.md"},
                {"type": "mention", "name": "docs", "path": "app://docs"}
            ]},
            {"type": "agentMessage", "id": "assistant-1", "text": assistant_text, "phase": "commentary"},
            {"type": "webSearch", "id": "web-1", "query": "latest docs", "action": null},
            {"type": "sleep", "id": "sleep-1", "durationMs": 1000},
            {"type": "imageGeneration", "id": "image-1", "status": "completed",
                "revisedPrompt": "a cat", "savedPath": null},
            {"type": "enteredReviewMode", "id": "review-1", "review": "review changes"},
            {"type": "functionCallOutput", "id": "delegation-1", "name": "send_message_to_thread",
                "namespace": "codex_tui", "codexDelegation": {
                    "sourceThreadId": "source-2", "input": "Follow <up> & report"
                }},
            {"type": "functionCallOutput", "id": "prompt-1", "name": "assign", "namespace": "tasks",
                "prompt": "Check the build"},
            {"type": "functionCallOutput", "id": "receipt-1", "name": "assign", "namespace": "tasks"},
            {"type": "functionCallOutput", "id": "automation-1", "name": "send_message_to_thread",
                "namespace": "codex_tui"},
            {"type": "functionCallOutput", "id": "compact", "name": "assign", "namespace": "tasks",
                "prompt": "Check <main> & report"},
            {"type": "functionCallOutput", "id": "handoff", "name": "handoff_thread",
                "namespace": "codex_app", "prompt": "Continue <review>"}
        ])
    );

    let full = turn_summary(&turn, /*include_outputs*/ true, DEFAULT_OUTPUT_CHARS);
    assert_eq!(
        full["items"][0]["content"],
        json!([{"text": "Private reasoning", "truncated": false}])
    );
    assert_eq!(
        full["items"][1]["output"],
        json!({"text": "Command output", "truncated": false})
    );
    assert_eq!(
        full["items"][2]["changes"][0]["diff"],
        json!({"text": "+hello", "truncated": false})
    );
    assert_eq!(
        full["items"][8]["result"],
        json!({"text": "image bytes", "truncated": false})
    );
    assert_eq!(
        full["items"][13]["output"],
        json!({"text": delegated_prompt("source-3", "Scheduled work"), "truncated": false})
    );

    let no_outputs = turn_summary(
        &turn, /*include_outputs*/ true, /*output_chars*/ 0,
    );
    assert_eq!(no_outputs["items"][5]["text"], assistant_text);
    assert_eq!(
        no_outputs["items"][1]["output"],
        json!({"text": "", "truncated": true, "originalChars": 14})
    );
    assert_eq!(
        no_outputs["items"][8]["result"],
        json!({"text": "", "truncated": true, "originalChars": 11})
    );
    Ok(())
}

#[test]
fn reading_another_chats_remote_history_does_not_export_its_selectors() -> color_eyre::Result<()> {
    let turn: Turn = serde_json::from_value(json!({
        "id": "turn-1", "status": "completed",
        "items": [
            {"type": "fileChange", "id": "edit", "status": "completed",
             "changes": [{"path": "/a", "pathUri": "env://source-machine/a", "kind": {"type": "add"}, "diff": ""},
                         {"path": "/C:/old", "kind": {"type": "update", "move_path": "/b", "movePathUri": "env://source-machine/b"}, "diff": ""}]},
            {"type": "imageView", "id": "view", "path": "/a", "pathUri": "env://source-machine/a"},
            {"type": "imageGeneration", "id": "image", "status": "completed", "fileId": "file-result",
             "savedPath": "/a", "savedPathUri": "env://source-machine/a"},
            {"type": "imageGeneration", "id": "uri", "status": "completed", "fileId": "file-uri",
             "savedPathUri": "env://source-machine/a%FE"},
            {"type": "imageView", "id": "other", "path": "file:///a%FE", "pathUri": "env://other-machine/a%FE"},
            {"type": "imageGeneration", "id": "legacy", "status": "completed", "fileId": "file-legacy",
             "savedPathDisplay": r"C:\work\a.png"},
            {"type": "imageGeneration", "id": "private", "status": "completed", "fileId": "file-private",
             "savedPathDisplay": "[private-machine] /tmp/a.png"}
        ]
    }))?;
    for include_outputs in [false, true] {
        let summary = turn_summary(&turn, include_outputs, DEFAULT_OUTPUT_CHARS);
        assert!(!summary.to_string().contains("-machine"));
        let items = &summary["items"];
        assert_eq!(items[0]["changes"][0]["path"], "/a");
        assert_eq!(items[1]["path"], "/a");
        assert_eq!(items[2]["savedPath"], "/a");
        assert!(items[3]["savedPath"].is_null());
        assert_eq!(items[3]["savedPathDisplay"], "file:///a%FE");
        assert!(items[4].get("path").is_none());
        assert_eq!(items[4]["displayPath"], "file:///a%FE");
        assert_eq!(items[5]["savedPathDisplay"], r"C:\work\a.png");
        let owner = &items[1]["ownerGroup"];
        assert!(owner.is_number());
        assert_eq!(owner, &items[0]["changes"][0]["ownerGroup"]);
        assert_eq!(owner, &items[0]["changes"][1]["ownerGroup"]);
        assert_eq!(
            items[0]["changes"][1]["kind"],
            json!({"type":"update", "move_path":"/b"})
        );
        assert_eq!(owner, &items[2]["ownerGroup"]);
        assert!(items[4]["ownerGroup"].is_number());
        assert_ne!(owner, &items[4]["ownerGroup"]);
    }
    Ok(())
}

/// File-backed generated images retain their reference when task output is requested without
/// exposing that output when the caller asks for metadata only.
#[test]
fn file_backed_image_generation_is_retained_as_a_reference() -> color_eyre::Result<()> {
    let turn: Turn = serde_json::from_value(json!({
        "id": "turn-1",
        "status": "completed",
        "items": [{
            "type": "imageGeneration",
            "id": "image-1",
            "status": "completed",
            "fileId": "file-generated-image"
        }]
    }))?;

    assert_eq!(
        turn_summary(&turn, /*include_outputs*/ true, DEFAULT_OUTPUT_CHARS)["items"][0],
        json!({
            "type": "imageGeneration",
            "id": "image-1",
            "status": "completed",
            "revisedPrompt": null,
            "savedPath": null,
            "fileId": "file-generated-image"
        })
    );
    assert_eq!(
        turn_summary(&turn, /*include_outputs*/ false, DEFAULT_OUTPUT_CHARS)["items"][0],
        json!({
            "type": "imageGeneration",
            "id": "image-1",
            "status": "completed",
            "revisedPrompt": null,
            "savedPath": null
        })
    );
    Ok(())
}

#[tokio::test]
async fn task_management_tools_use_existing_app_server_operations() -> color_eyre::Result<()> {
    let (codex_home, server, source, target) = test_server(json!({}), /*older_messages*/ 0).await?;

    let listed = response_json(call_tool(&server, &source, "list_threads", json!({})).await);
    assert_eq!(listed["schemaVersion"], 5);
    assert_eq!(
        listed["navigationHint"],
        "Link to a returned thread in Markdown as [title](codex://threads/<id>); clicking opens it in the TUI."
    );
    assert!(
        listed["threads"]
            .as_array()
            .is_some_and(|threads| { threads.iter().any(|thread| thread["id"] == target) })
    );

    let legacy = create_fake_rollout(
        codex_home.path(),
        "2026-01-03T00-00-00",
        "2026-01-03T00:00:00Z",
        "Legacy test task",
        Some("openai"),
        /*git_info*/ None,
    )
    .map_err(|error| color_eyre::eyre::eyre!("failed to create legacy rollout: {error}"))?;
    for thread_id in [&target, &legacy] {
        let read = response_json(
            call_tool(
                &server,
                &source,
                "read_thread",
                json!({"threadId": thread_id, "includeOutputs": true, "maxOutputCharsPerItem": 0}),
            )
            .await,
        );
        assert_eq!(read["schemaVersion"], 1);
        assert_eq!(read["thread"]["id"], *thread_id);
        assert_eq!(read["page"]["order"], "newest_first");
        assert!(read["turns"].is_array());
        if thread_id == &target {
            let assistant = read["turns"][0]["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["type"] == "agentMessage")
                .expect("assistant reply");
            assert_eq!(
                assistant,
                &json!({
                    "type": "agentMessage", "id": "persisted-message",
                    "text": "Persisted assistant output".repeat(120), "phase": "final_answer"
                })
            );
        }
    }

    let renamed = response_json(
        call_tool(
            &server,
            &source,
            "set_thread_title",
            json!({"threadId": target, "title": "Renamed task"}),
        )
        .await,
    );
    assert_eq!(
        renamed,
        json!({"threadId": target, "title": "Renamed task"})
    );

    let forked = response_json(
        call_tool(&server, &source, "fork_thread", json!({"threadId": target})).await,
    );
    assert_ne!(forked["threadId"], target);
    let self_forked = response_json(call_tool(&server, &target, "fork_thread", json!({})).await);
    assert_ne!(self_forked["threadId"], target);
    assert_eq!(self_forked["sourceThreadId"], target);
    assert_eq!(
        self_forked["environment"],
        json!({"type": "same-directory"})
    );

    let self_archive = call_tool(
        &server,
        &source,
        "set_thread_archived",
        json!({"threadId": source.to_uppercase(), "archived": true}),
    )
    .await;
    assert!(!self_archive.success);

    let archived = response_json(
        call_tool(
            &server,
            &source,
            "set_thread_archived",
            json!({"threadId": target, "archived": true}),
        )
        .await,
    );
    assert_eq!(archived, json!({"threadId": target, "archived": true}));

    let mut expected_archived = vec![target.clone()];
    for day in 4..12 {
        let archived_id = create_fake_paginated_rollout(
            codex_home.path(),
            &format!("2026-01-{day:02}T00-00-00"),
            &format!("2026-01-{day:02}T00:00:00Z"),
            "Archived task with a deliberately descriptive pagination title",
            Some("openai"),
            /*git_info*/ None,
        )
        .map_err(|error| color_eyre::eyre::eyre!("failed to create archived rollout: {error}"))?;
        let archived = call_tool(
            &server,
            &source,
            "set_thread_archived",
            json!({"threadId": archived_id, "archived": true}),
        )
        .await;
        assert!(archived.success, "{archived:?}");
        expected_archived.push(archived_id);
    }
    let mut archived_threads = response_json(
        call_tool(
            &server,
            &source,
            "list_archived_threads",
            json!({"limit": 2}),
        )
        .await,
    );
    assert!(
        archived_threads["threads"]
            .as_array()
            .is_some_and(|threads| threads.len() < expected_archived.len())
    );
    let mut listed_archived = Vec::new();
    loop {
        assert_eq!(archived_threads["navigationHint"], listed["navigationHint"]);
        listed_archived.extend(
            archived_threads["threads"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|thread| thread["id"].as_str().map(ToString::to_string)),
        );
        let Some(cursor) = archived_threads["nextCursor"].as_str() else {
            break;
        };
        archived_threads = response_json(
            call_tool(
                &server,
                &source,
                "list_archived_threads",
                json!({"cursor": cursor}),
            )
            .await,
        );
    }
    expected_archived.sort();
    listed_archived.sort();
    assert_eq!(listed_archived, expected_archived);

    let restored = response_json(
        call_tool(
            &server,
            &source,
            "set_thread_archived",
            json!({"threadId": target, "archived": false}),
        )
        .await,
    );
    assert_eq!(restored, json!({"threadId": target, "archived": false}));

    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn wait_threads_preserves_snapshots_and_rejects_self_wait() -> color_eyre::Result<()> {
    let (_codex_home, server, source, target) =
        test_server(json!({}), /*older_messages*/ 0).await?;

    let snapshot = response_json(
        call_tool(
            &server,
            &source,
            "wait_threads",
            json!({"targets": [{"threadId": target}, {"threadId": "missing-task"}], "timeoutMs": 0}),
        )
        .await,
    );
    assert_eq!(snapshot["timedOut"], false);
    assert_eq!(snapshot["wake"]["threadId"], target);
    assert_eq!(snapshot["wake"]["reason"], "turnCompleted");
    assert!(snapshot.get("errors").is_none());
    assert_eq!(
        snapshot["wake"]["turnId"],
        snapshot["polls"][0]["latestTurn"]["id"]
    );
    let assistant = &snapshot["polls"][0]["latestAssistantMessage"];
    assert_eq!(assistant["id"], "persisted-message");
    assert_eq!(
        assistant["turnId"],
        snapshot["polls"][0]["latestTurn"]["id"]
    );
    assert_eq!(
        assistant,
        &json!({
            "id": "persisted-message", "turnId": "persisted-turn",
            "text": "Persisted assistant output".repeat(120), "phase": "final_answer"
        })
    );
    assert_eq!(
        snapshot["polls"][0]["latestToolMarker"],
        json!({
            "id": "persisted-tool", "turnId": "persisted-turn", "type": "dynamicToolCall",
            "name": "list_threads", "status": "completed"
        })
    );
    let cursor = snapshot["polls"][0]["cursor"]
        .as_str()
        .expect("snapshot cursor")
        .to_string();
    let cursor_value: Value = serde_json::from_str(&cursor)?;
    assert_eq!(
        cursor_value["turnId"],
        snapshot["polls"][0]["latestTurn"]["id"]
    );
    assert_eq!(
        cursor_value["turnStatus"],
        snapshot["polls"][0]["latestTurn"]["status"]
    );
    assert_eq!(cursor_value["latestItemId"], "persisted-tool");

    let unchanged = response_json(
        call_tool(
            &server,
            &source,
            "wait_threads",
            json!({"targets": [{"threadId": target, "afterCursor": cursor}], "timeoutMs": 0}),
        )
        .await,
    );
    assert_eq!(unchanged["timedOut"], true);
    assert_eq!(unchanged["wake"], Value::Null);
    assert_eq!(unchanged["polls"][0]["changed"], false);
    assert_eq!(unchanged["polls"][0]["latestAssistantMessage"], Value::Null);

    let self_wait = call_tool(
        &server,
        &source,
        "wait_threads",
        json!({"targets": [{"threadId": source.to_uppercase()}], "timeoutMs": 0}),
    )
    .await;
    assert!(!self_wait.success);

    let duplicate_wait = call_tool(
        &server,
        &source,
        "wait_threads",
        json!({"targets": [{"threadId": target}, {"threadId": target.to_uppercase()}], "timeoutMs": 0}),
    )
    .await;
    assert!(!duplicate_wait.success);

    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn task_creation_and_followup_start_background_turns() -> color_eyre::Result<()> {
    let (codex_home, mut server, source, target) =
        test_server(json!({}), /*older_messages*/ 0).await?;

    for (tool, arguments) in [
        (
            "create_thread",
            json!({"prompt": "&".repeat(MAX_INPUT_BYTES)}),
        ),
        (
            "send_message_to_thread",
            json!({"threadId": target, "prompt": "&".repeat(MAX_INPUT_BYTES)}),
        ),
    ] {
        assert!(!call_tool(&server, &source, tool, arguments).await.success);
    }
    assert!(
        !call_tool(
            &server,
            &source,
            "send_message_to_thread",
            json!({"threadId": target, "prompt": "Follow up", "model": ""}),
        )
        .await
        .success
    );

    let ephemeral: codex_app_server_protocol::ThreadStartResponse =
        request(&server.request_handle(), |request_id| {
            ClientRequest::ThreadStart {
                request_id,
                params: ThreadStartParams {
                    ephemeral: Some(true),
                    ..ThreadStartParams::default()
                },
            }
        })
        .await
        .map_err(color_eyre::eyre::Error::msg)?;
    let rejected = call_tool(
        &server,
        &ephemeral.thread.id,
        "create_thread",
        json!({"prompt": "Start a background task"}),
    )
    .await;
    assert!(!rejected.success);

    let inherited_sandbox = codex_app_server_protocol::SandboxPolicy::WorkspaceWrite {
        writable_roots: vec![
            codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(codex_home.path())?
                .into(),
        ],
        network_access: true,
        exclude_tmpdir_env_var: true,
        exclude_slash_tmp: true,
    };
    request::<codex_app_server_protocol::ThreadSettingsUpdateResponse>(
        &server.request_handle(),
        |request_id| ClientRequest::ThreadSettingsUpdate {
            request_id,
            params: codex_app_server_protocol::ThreadSettingsUpdateParams {
                thread_id: target.clone(),
                sandbox_policy: Some(inherited_sandbox.clone()),
                ..Default::default()
            },
        },
    )
    .await
    .map_err(color_eyre::eyre::Error::msg)?;
    while let Some(event) = server.next_event().await {
        if let AppServerEvent::ServerNotification(notification) = event.event
            && matches!(*notification, ServerNotification::ThreadSettingsUpdated(ref update)
                if update.thread_id == target && update.thread_settings.sandbox_policy == inherited_sandbox)
        {
            break;
        }
    }

    let created = response_json(
        call_tool(
            &server,
            &target,
            "create_thread",
            json!({"prompt": "x".repeat(MAX_INPUT_BYTES), "title": "Background task"}),
        )
        .await,
    );
    assert!(created["threadId"].is_string());
    let child: ThreadResumeResponse = request(&server.request_handle(), |request_id| {
        ClientRequest::ThreadResume {
            request_id,
            params: ThreadResumeParams {
                thread_id: created["threadId"]
                    .as_str()
                    .expect("created thread id")
                    .to_string(),
                ..Default::default()
            },
        }
    })
    .await
    .map_err(color_eyre::eyre::Error::msg)?;
    assert_eq!(child.sandbox, inherited_sandbox);

    let continued = response_json(
        call_tool(
            &server,
            &source,
            "send_message_to_thread",
            json!({"threadId": target, "prompt": "x".repeat(MAX_INPUT_BYTES)}),
        )
        .await,
    );
    assert_eq!(continued["threadId"], target);

    let oversized = call_tool(
        &server,
        &source,
        "list_archived_threads",
        json!({"cursor": "x".repeat(MAX_ERROR_CHARS + 1)}),
    )
    .await;
    assert!(!oversized.success);
    assert!(
        matches!(&oversized.content_items[..], [DynamicToolCallOutputContentItem::InputText { text }] if text.chars().count() <= MAX_ERROR_CHARS)
    );

    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn non_openai_background_turn_skips_discovery() {
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use futures::FutureExt;

    let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 2);
    let client = AppServerClient::Cloud(client);
    let mut features = Features::with_defaults();
    features.set_enabled(Feature::CliDaybreak, /*enabled*/ true);
    let thread: Thread = serde_json::from_value(background_thread(ThreadId::new())).unwrap();
    let program = background_turn_program(
        &features,
        &client.request_handle(),
        &thread,
        BackgroundModel {
            model: "test",
            provider: "gateway",
            supports_selector: true,
        },
        Some(true),
        BackgroundConfig::Resumed(&thread.cwd),
    )
    .now_or_never()
    .expect("an ineligible turn must not wait for discovery");
    assert_eq!(program.unwrap(), None);
    assert!(commands.try_recv().is_err());
}
