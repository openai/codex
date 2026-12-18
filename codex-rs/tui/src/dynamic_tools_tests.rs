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
        /*app_event_tx*/ None,
    )
    .await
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
