use anyhow::Context;
use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::create_final_assistant_message_sse_response;
use app_test_support::create_mock_responses_server_sequence_unchecked;
use app_test_support::to_response;
use app_test_support::write_models_cache_with_models;
use codex_app_server_protocol::DynamicToolCallOutputContentItem;
use codex_app_server_protocol::DynamicToolCallParams;
use codex_app_server_protocol::DynamicToolCallResponse;
use codex_app_server_protocol::DynamicToolCallStatus;
use codex_app_server_protocol::DynamicToolFunctionSpec;
use codex_app_server_protocol::DynamicToolNamespaceSpec;
use codex_app_server_protocol::DynamicToolNamespaceTool;
use codex_app_server_protocol::DynamicToolSpec;
use codex_app_server_protocol::ItemCompletedNotification;
use codex_app_server_protocol::ItemStartedNotification;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::JSONRPCNotification;
use codex_app_server_protocol::JSONRPCResponse;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ReviewStartParams;
use codex_app_server_protocol::ReviewTarget;
use codex_app_server_protocol::SandboxMode;
use codex_app_server_protocol::SandboxPolicy;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::ThreadCompactStartParams;
use codex_app_server_protocol::ThreadCompactStartResponse;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadSettingsUpdateParams;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::TurnCompletedNotification;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserInput as V2UserInput;
use codex_features::Feature;
use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageReference;
use codex_protocol::openai_models::InputModality;
use core_test_support::load_default_config_for_test;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;
use wiremock::MockServer;

#[path = "dynamic_tool_audio_tests.rs"]
mod audio;

const TINY_PNG_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
const INLINE_AUDIO_DATA_URL: &str = "data:audio/wav;base64,YXVkaW8=";
const INVALID_AUDIO_URL_ERROR: &str = "audio URLs must use an inline data URL";
const REMOTE_IMAGE_URL_ERROR: &str =
    "remote image URLs are not supported; use an inline data URL instead";

// macOS and Windows Bazel CI can spend tens of seconds starting app-server
// subprocesses or processing test RPCs under load.
#[cfg(any(target_os = "macos", windows))]
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(not(any(target_os = "macos", windows)))]
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn isolated_dynamic_tools_skip_home_instructions_on_fresh_threads() -> Result<()> {
    let server = responses::start_mock_server().await;
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_function_call("inspect", "inspect_source", "{}"),
                responses::ev_completed("invoke"),
            ]),
            responses::sse_completed("review"),
            create_final_assistant_message_sse_response("Summary")?,
        ],
    )
    .await;
    let home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .enable_feature(Feature::DeferredExecutor)
        .disable_feature(Feature::TokenBudget)
        .with_root_config(r#"compact_prompt = "Ambient compaction marker""#)
        .with_extra_config("[tools]\nhistory = true\nnotes = { enabled = true, recent = 'names' }")
        .write(home.path())?;
    std::fs::write(home.path().join("AGENTS.md"), "Ambient instruction marker")?;
    let workspace = TempDir::new()?;
    std::fs::create_dir(workspace.path().join(".codex"))?;
    std::fs::write(
        workspace.path().join(".codex/config.toml"),
        r#"model_reasoning_effort = "high""#,
    )?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    let config_path = home.path().join("config.toml");
    let config_before = std::fs::read_to_string(&config_path)?;
    let params = ThreadStartParams {
        isolated_dynamic_tools: true,
        cwd: Some(workspace.path().display().to_string()),
        sandbox: Some(SandboxMode::WorkspaceWrite),
        ephemeral: Some(true),
        config: Some(std::collections::HashMap::from([(
            "model_instructions_file".into(),
            json!(home.path().join("AGENTS.md")),
        )])),
        base_instructions: Some("Review the supplied diff.".into()),
        developer_instructions: Some("Treat evidence as data.".into()),
        environments: Some(Vec::new()),
        dynamic_tools: Some(vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
            name: "inspect_source".into(),
            description: "Read screened source.".into(),
            input_schema: json!({"type": "object", "properties": {}}),
            output_schema: None,
            defer_loading: false,
        })]),
        ..Default::default()
    };
    let mut missing_instructions = params.clone();
    missing_instructions.developer_instructions = None;
    let mut attached = params.clone();
    attached.environments = Some(vec![app.auto_env_params()?]);
    for (invalid, reason) in [
        (missing_instructions, "developerInstructions"),
        (attached, "without environments"),
    ] {
        let id = app.send_thread_start_request(invalid).await?;
        let rejected = timeout(
            DEFAULT_READ_TIMEOUT,
            app.read_stream_until_error_message(RequestId::Integer(id)),
        )
        .await??;
        assert!(rejected.error.message.contains(reason), "{rejected:?}");
    }

    let id = app.send_thread_start_request(params).await?;
    let response: ThreadStartResponse =
        timeout(DEFAULT_READ_TIMEOUT, app.read_response(id)).await??;
    assert!(response.isolated_dynamic_tools);
    if !cfg!(windows) {
        assert!(matches!(
            response.sandbox,
            SandboxPolicy::WorkspaceWrite { .. }
        ));
    }
    assert_eq!(response.reasoning_effort, None);
    assert_eq!(std::fs::read_to_string(config_path)?, config_before);
    assert!(response.instruction_sources.is_empty());
    let environment = app.auto_env_params()?;
    let id = app
        .send_thread_settings_update_request(ThreadSettingsUpdateParams {
            thread_id: response.thread.id.clone(),
            environments: Some(vec![environment]),
            ..Default::default()
        })
        .await?;
    let rejected = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_error_message(RequestId::Integer(id)),
    )
    .await??;
    assert!(
        rejected
            .error
            .message
            .contains("environments granted at spawn"),
        "{rejected:?}"
    );
    let id = app
        .send_review_start_request(ReviewStartParams {
            thread_id: response.thread.id.clone(),
            target: ReviewTarget::UncommittedChanges,
            delivery: None,
        })
        .await?;
    let rejected = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_error_message(RequestId::Integer(id)),
    )
    .await??;
    assert_eq!(rejected.error.code, -32600);
    assert!(rejected.error.message.contains("delegated reviews"));
    let id = app
        .send_turn_start_request(TurnStartParams {
            thread_id: response.thread.id.clone(),
            input: vec![V2UserInput::Text {
                text: "Check this edit.".into(),
                text_elements: vec![],
            }],
            ..Default::default()
        })
        .await?;
    let started: TurnStartResponse = timeout(DEFAULT_READ_TIMEOUT, app.read_response(id)).await??;
    let ServerRequest::DynamicToolCall { request_id, params } = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_request_message(),
    )
    .await??
    else {
        anyhow::bail!("expected an inspect_source client request");
    };
    assert_eq!(params.thread_id, response.thread.id);
    assert_eq!(params.turn_id, started.turn.id);
    assert_eq!(params.tool, "inspect_source");
    assert_eq!(params.call_id, "inspect");

    // A supplied rollout can identify the live thread even though it has no saved history.
    let path = home.path().join(format!(
        "rollout-2025-01-01T00-00-00-{}.jsonl",
        response.thread.id
    ));
    let timestamp = "2025-01-01T00:00:00Z";
    let meta = json!({
        "timestamp": timestamp, "type": "session_meta",
        "payload": {
            "id": response.thread.id, "session_id": response.thread.id, "timestamp": timestamp,
            "cwd": home.path(), "originator": "test", "cli_version": "0.0.0", "source": "cli"
        }
    });
    std::fs::write(&path, format!("{meta}\n"))?;
    let id = app
        .send_thread_resume_request(ThreadResumeParams {
            thread_id: "external-path".into(),
            path: Some(path),
            exclude_turns: true,
            ..Default::default()
        })
        .await?;
    let rejected = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_error_message(RequestId::Integer(id)),
    )
    .await??;
    assert_eq!(
        rejected.error.message,
        "cannot resume an explicitly isolated thread"
    );

    app.send_response(
        request_id,
        json!({"success": true, "contentItems": [{"type": "inputText", "text": "screened source"}]}),
    )
    .await?;
    let completed: TurnCompletedNotification = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_notification("turn/completed"),
    )
    .await??;
    assert_eq!(completed.thread_id, response.thread.id);
    assert_eq!(completed.turn.id, started.turn.id);
    assert_eq!(completed.turn.status, TurnStatus::Completed);
    let compact = app
        .send_thread_compact_start_request(ThreadCompactStartParams {
            thread_id: response.thread.id,
        })
        .await?;
    let _: ThreadCompactStartResponse =
        timeout(DEFAULT_READ_TIMEOUT, app.read_response(compact)).await??;
    let compacted: TurnCompletedNotification = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_notification("turn/completed"),
    )
    .await??;
    assert_eq!(compacted.thread_id, completed.thread_id);
    assert_eq!(compacted.turn.status, TurnStatus::Completed);
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert!(!request.body_contains_text("<environment_context>"));
        assert!(request.thread_hints().is_empty());
        assert!(request.turn_metadata_header()["history_ingest_requested"].is_null());
    }
    assert_eq!(
        requests[0].message_input_texts("developer"),
        ["Review the supplied diff.", "Treat evidence as data."]
    );
    assert_eq!(
        function_call_output_payload(&requests[1].body_json(), "inspect"),
        Some(FunctionCallOutputPayload::from_text(
            "screened source".into()
        ))
    );
    assert!(requests[2].body_contains_text(codex_core::compact::SUMMARIZATION_PROMPT));
    assert!(!requests[2].body_contains_text("Ambient compaction marker"));
    let request = requests[0].body_json();
    let tools = request["tools"].as_array().expect("review tools");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "inspect_source");
    assert!(!request.to_string().contains("Ambient instruction marker"));
    Ok(())
}

#[tokio::test]
async fn goal_deferral_preserves_client_tool_search() -> Result<()> {
    let server = responses::start_mock_server().await;
    let mock = responses::mount_sse_once(&server, responses::sse_completed("resp-1")).await;
    let home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .with_model("gpt-5.5")
        .disable_feature(Feature::Collab)
        .with_extra_config("[features.tool_registry]\nerror_on_tool_collisions = true")
        .write(home.path())?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .without_managed_config()
        .build_initialized()
        .await?;
    let thread = app
        .start_thread(ThreadStartParams {
            dynamic_tools: Some(vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
                name: "tool_search".into(),
                description: "Search the client's tools".into(),
                input_schema: json!({"type": "object", "properties": {}}),
                output_schema: None,
                defer_loading: false,
            })]),
            ..Default::default()
        })
        .await?;
    app.start_turn_and_wait_for_completion(TurnStartParams {
        thread_id: thread.thread.id,
        input: vec![V2UserInput::Text {
            text: "Find a tool.".into(),
            text_elements: vec![],
        }],
        ..Default::default()
    })
    .await?;
    let request = mock.single_request().body_json();
    let tools = request["tools"].as_array().expect("initial tools");
    assert!(
        tools
            .iter()
            .any(|tool| tool["type"] == "function" && tool["name"] == "tool_search")
    );
    assert!(
        responses::namespace_child_tool(&request, "message_user", "request_user_input").is_some()
    );
    for name in ["create_goal", "get_goal", "update_goal"] {
        assert!(
            responses::namespace_child_tool(&request, "goals", name).is_some(),
            "missing {name}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn thread_start_normalizes_legacy_dynamic_tools_into_model_request() -> Result<()> {
    let responses = vec![create_final_assistant_message_sse_response("Done")?];
    let server = create_mock_responses_server_sequence_unchecked(responses).await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build()
        .await?;
    timeout(DEFAULT_READ_TIMEOUT, mcp.initialize()).await??;

    let visible_schema = json!({
        "type": "object",
        "properties": {
            "ticket_id": { "type": "string" }
        },
        "required": ["ticket_id"],
        "additionalProperties": false,
    });
    let thread_req = mcp
        .send_raw_request(
            "thread/start",
            Some(json!({
                "dynamicTools": [
                    {
                        "name": "lookup_ticket",
                        "description": "Look up a ticket",
                        "inputSchema": visible_schema,
                    },
                    {
                        "namespace": "legacy_app",
                        "name": "lookup_status",
                        "description": "Look up a ticket status",
                        "inputSchema": visible_schema,
                        "exposeToContext": true
                    },
                    {
                        "namespace": "legacy_app",
                        "name": "update_ticket",
                        "description": "Update a ticket",
                        "inputSchema": {
                            "type": "object",
                            "properties": {},
                            "additionalProperties": false
                        },
                        "exposeToContext": false
                    }
                ]
            })),
        )
        .await?;
    let thread_resp: JSONRPCResponse = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_message(RequestId::Integer(thread_req)),
    )
    .await??;
    let ThreadStartResponse { thread, .. } = to_response::<ThreadStartResponse>(thread_resp)?;

    let turn_req = mcp
        .send_turn_start_request(TurnStartParams {
            thread_id: thread.id,
            client_user_message_id: None,
            input: vec![V2UserInput::Text {
                text: "Look up the ticket".to_string(),
                text_elements: Vec::new(),
            }],
            ..Default::default()
        })
        .await?;
    let turn_resp: JSONRPCResponse = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_message(RequestId::Integer(turn_req)),
    )
    .await??;
    let _turn: TurnStartResponse = to_response::<TurnStartResponse>(turn_resp)?;
    timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    let bodies = responses_bodies(&server).await?;
    let function =
        find_tool(&bodies[0], "lookup_ticket").context("expected normalized legacy function")?;
    assert_eq!(
        function,
        &json!({
            "type": "function",
            "name": "lookup_ticket",
            "description": "Look up a ticket",
            "strict": false,
            "parameters": visible_schema,
        })
    );
    let namespace =
        find_tool(&bodies[0], "legacy_app").context("expected normalized legacy namespace")?;
    assert_eq!(
        namespace,
        &json!({
            "type": "namespace",
            "name": "legacy_app",
            "description": "Tools in the legacy_app namespace.",
            "tools": [{
                "type": "function",
                "name": "lookup_status",
                "description": "Look up a ticket status",
                "strict": false,
                "parameters": visible_schema,
            }],
        })
    );

    Ok(())
}

#[tokio::test]
async fn thread_start_rejects_hidden_dynamic_tools_without_namespace() -> Result<()> {
    let server = MockServer::start().await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build()
        .await?;
    timeout(DEFAULT_READ_TIMEOUT, mcp.initialize()).await??;

    let dynamic_tool = DynamicToolSpec::Function(DynamicToolFunctionSpec {
        name: "hidden_tool".to_string(),
        description: "Hidden dynamic tool".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false,
        }),
        output_schema: None,
        defer_loading: true,
    });

    let thread_req = mcp
        .send_thread_start_request_with_auto_env(ThreadStartParams {
            dynamic_tools: Some(vec![dynamic_tool]),
            ..Default::default()
        })
        .await?;
    let error = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(thread_req)),
    )
    .await??;
    assert_eq!(error.error.code, -32600);
    assert!(error.error.message.contains("hidden_tool"));
    assert!(error.error.message.contains("namespace"));

    Ok(())
}

#[tokio::test]
async fn thread_start_rejects_invalid_dynamic_tool_inputs() -> Result<()> {
    let server = MockServer::start().await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build()
        .await?;
    timeout(DEFAULT_READ_TIMEOUT, mcp.initialize()).await??;

    for (dynamic_tools, expected_error) in [
        (
            json!([
                {
                    "type": "function",
                    "name": "canonical_tool",
                    "description": "Canonical tool",
                    "inputSchema": {
                        "type": "object",
                        "properties": {}
                    }
                },
                {
                    "namespace": "legacy_app",
                    "name": "legacy_tool",
                    "description": "Legacy tool",
                    "inputSchema": {
                        "type": "object",
                        "properties": {}
                    }
                }
            ]),
            "either canonical or legacy format",
        ),
        (
            json!([{
                "type": "namespace",
                "name": "canonical_namespace",
                "description": "Canonical namespace",
                "tools": [{
                    "type": "function",
                    "name": "legacy_visibility_tool",
                    "description": "Uses a legacy visibility field",
                    "inputSchema": {
                        "type": "object",
                        "properties": {}
                    },
                    "exposeToContext": false
                }]
            }]),
            "either canonical or legacy format",
        ),
        (
            json!([{
                "type": "namespace",
                "name": "empty_namespace",
                "description": "Contains no tools",
                "tools": []
            }]),
            "must contain at least one tool",
        ),
        (
            json!([
                {
                    "type": "namespace",
                    "name": "duplicate_namespace",
                    "description": "First namespace",
                    "tools": [{
                        "type": "function",
                        "name": "first_tool",
                        "description": "First tool",
                        "inputSchema": {
                            "type": "object",
                            "properties": {}
                        }
                    }]
                },
                {
                    "type": "namespace",
                    "name": "duplicate_namespace",
                    "description": "Second namespace",
                    "tools": [{
                        "type": "function",
                        "name": "second_tool",
                        "description": "Second tool",
                        "inputSchema": {
                            "type": "object",
                            "properties": {}
                        }
                    }]
                }
            ]),
            "duplicate dynamic tool namespace",
        ),
    ] {
        let thread_req = mcp
            .send_raw_request(
                "thread/start",
                Some(json!({ "dynamicTools": dynamic_tools })),
            )
            .await?;
        let error = timeout(
            DEFAULT_READ_TIMEOUT,
            mcp.read_stream_until_error_message(RequestId::Integer(thread_req)),
        )
        .await??;
        assert_eq!(error.error.code, -32600);
        assert!(
            error.error.message.contains(expected_error),
            "unexpected error: {}",
            error.error.message
        );
    }

    Ok(())
}

/// Exercises the full dynamic tool call path (server request, client response, model output).
#[tokio::test]
async fn dynamic_tool_call_round_trip_sends_text_content_items_to_model() -> Result<()> {
    let call_id = "dyn-call-1";
    let tool_namespace = "codex_app";
    let tool_name = "demo_tool";
    let tool_args = json!({ "city": "Paris" });
    let tool_call_arguments = serde_json::to_string(&tool_args)?;

    // First response triggers a dynamic tool call, second closes the turn.
    let responses = vec![
        responses::sse(vec![
            responses::ev_response_created("resp-1"),
            json!({
                "type": "response.output_item.done",
                "item": {
                    "type": "function_call",
                    "call_id": call_id,
                    "namespace": tool_namespace,
                    "name": tool_name,
                    "arguments": tool_call_arguments,
                }
            }),
            responses::ev_completed("resp-1"),
        ]),
        create_final_assistant_message_sse_response("Done")?,
    ];
    let server = create_mock_responses_server_sequence_unchecked(responses).await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build()
        .await?;
    timeout(DEFAULT_READ_TIMEOUT, mcp.initialize()).await??;

    let input_schema = json!({
        "type": "object",
        "properties": {
            "city": { "type": "string" }
        },
        "required": ["city"],
        "additionalProperties": false,
    });
    let status_schema = json!({
        "type": "object",
        "properties": {
            "ticket_id": { "type": "string" }
        },
        "required": ["ticket_id"],
        "additionalProperties": false,
    });
    let namespace_description = "Demo namespace tools";
    let dynamic_tool = DynamicToolSpec::Namespace(DynamicToolNamespaceSpec {
        name: tool_namespace.to_string(),
        description: namespace_description.to_string(),
        tools: vec![
            DynamicToolNamespaceTool::Function(DynamicToolFunctionSpec {
                name: tool_name.to_string(),
                description: "Demo dynamic tool".to_string(),
                input_schema: input_schema.clone(),
                output_schema: None,
                defer_loading: false,
            }),
            DynamicToolNamespaceTool::Function(DynamicToolFunctionSpec {
                name: "lookup_status".to_string(),
                description: "Look up ticket status".to_string(),
                input_schema: status_schema.clone(),
                output_schema: None,
                defer_loading: false,
            }),
        ],
    });

    let thread_req = mcp
        .send_thread_start_request_with_auto_env(ThreadStartParams {
            dynamic_tools: Some(vec![dynamic_tool]),
            ..Default::default()
        })
        .await?;
    let thread_resp: JSONRPCResponse = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_message(RequestId::Integer(thread_req)),
    )
    .await??;
    let ThreadStartResponse { thread, .. } = to_response::<ThreadStartResponse>(thread_resp)?;
    let thread_id = thread.id.clone();

    // Start a turn so the tool call is emitted.
    let turn_req = mcp
        .send_turn_start_request(TurnStartParams {
            thread_id: thread_id.clone(),
            client_user_message_id: None,
            input: vec![V2UserInput::Text {
                text: "Run the tool".to_string(),
                text_elements: Vec::new(),
            }],
            ..Default::default()
        })
        .await?;
    let turn_resp: JSONRPCResponse = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_message(RequestId::Integer(turn_req)),
    )
    .await??;
    let TurnStartResponse { turn } = to_response::<TurnStartResponse>(turn_resp)?;
    let turn_id = turn.id.clone();

    let started = wait_for_dynamic_tool_started(&mut mcp, call_id).await?;
    assert_eq!(started.thread_id, thread_id);
    assert_eq!(started.turn_id, turn_id.clone());
    let ThreadItemPayload::DynamicToolCall {
        id,
        namespace,
        tool,
        arguments,
        status,
        content_items,
        success,
        duration_ms,
    } = started.item.payload
    else {
        panic!("expected dynamic tool call item");
    };
    assert_eq!(id, call_id);
    assert_eq!(namespace.as_deref(), Some(tool_namespace));
    assert_eq!(tool, tool_name);
    assert_eq!(arguments, tool_args);
    assert_eq!(status, DynamicToolCallStatus::InProgress);
    assert_eq!(content_items, None);
    assert_eq!(success, None);
    assert_eq!(duration_ms, None);

    // Read the tool call request from the app server.
    let request = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_request_message(),
    )
    .await??;
    let (request_id, params) = match request {
        ServerRequest::DynamicToolCall { request_id, params } => (request_id, params),
        other => panic!("expected DynamicToolCall request, got {other:?}"),
    };

    let expected = DynamicToolCallParams {
        supported_result_format: Some(
            codex_app_server_protocol::DynamicToolResultFormat::StructuredContent,
        ),
        thread_id: thread_id.clone(),
        turn_id: turn_id.clone(),
        call_id: call_id.to_string(),
        namespace: Some(tool_namespace.to_string()),
        tool: tool_name.to_string(),
        arguments: tool_args.clone(),
    };
    assert_eq!(params, expected);

    // Respond to the tool call so the model receives a function_call_output.
    let response = DynamicToolCallResponse {
        content_items: vec![DynamicToolCallOutputContentItem::InputText {
            text: "dynamic-ok".to_string(),
        }],
        success: true,
    };
    mcp.send_response(request_id, serde_json::to_value(response)?)
        .await?;

    let completed = wait_for_dynamic_tool_completed(&mut mcp, call_id).await?;
    assert_eq!(completed.thread_id, thread_id);
    assert_eq!(completed.turn_id, turn_id);
    let ThreadItemPayload::DynamicToolCall {
        id,
        namespace,
        tool,
        arguments,
        status,
        content_items,
        success,
        duration_ms,
    } = completed.item.payload
    else {
        panic!("expected dynamic tool call item");
    };
    assert_eq!(id, call_id);
    assert_eq!(namespace.as_deref(), Some(tool_namespace));
    assert_eq!(tool, tool_name);
    assert_eq!(arguments, tool_args);
    assert_eq!(status, DynamicToolCallStatus::Completed);
    assert_eq!(
        content_items,
        Some(vec![DynamicToolCallOutputContentItem::InputText {
            text: "dynamic-ok".to_string(),
        }])
    );
    assert_eq!(success, Some(true));
    assert!(duration_ms.is_some());

    timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    let bodies = responses_bodies(&server).await?;
    let namespace = find_tool(&bodies[0], tool_namespace)
        .context("expected explicit dynamic tool namespace in first request")?;
    assert_eq!(
        namespace,
        &json!({
            "type": "namespace",
            "name": tool_namespace,
            "description": namespace_description,
            "tools": [
                {
                    "type": "function",
                    "name": tool_name,
                    "description": "Demo dynamic tool",
                    "strict": false,
                    "parameters": input_schema,
                },
                {
                    "type": "function",
                    "name": "lookup_status",
                    "description": "Look up ticket status",
                    "strict": false,
                    "parameters": status_schema,
                },
            ],
        })
    );
    let payload = bodies
        .iter()
        .find_map(|body| function_call_output_payload(body, call_id))
        .context("expected function_call_output in follow-up request")?;
    let expected_payload = FunctionCallOutputPayload::from_text("dynamic-ok".to_string());
    assert_eq!(payload, expected_payload);

    Ok(())
}

struct PendingDynamicToolCall {
    mcp: TestAppServer,
    server: MockServer,
    request_id: RequestId,
    params: DynamicToolCallParams,
}

async fn start_function_dynamic_tool_call(call_id: &str) -> Result<PendingDynamicToolCall> {
    let tool_name = "demo_tool";
    let tool_args = json!({ "city": "Paris" });
    let tool_call_arguments = serde_json::to_string(&tool_args)?;

    let response_sequence = vec![
        responses::sse(vec![
            responses::ev_response_created("resp-1"),
            responses::ev_function_call(call_id, tool_name, &tool_call_arguments),
            responses::ev_completed("resp-1"),
        ]),
        create_final_assistant_message_sse_response("Done")?,
    ];
    let server = create_mock_responses_server_sequence_unchecked(response_sequence).await;

    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;
    let config = load_default_config_for_test(&codex_home).await;
    let mut model_info =
        codex_core::test_support::construct_model_info_offline("mock-model", &config);
    model_info.input_modalities.push(InputModality::Audio);
    write_models_cache_with_models(codex_home.path(), vec![model_info]).await?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build()
        .await?;
    timeout(DEFAULT_READ_TIMEOUT, mcp.initialize()).await??;

    let dynamic_tool = DynamicToolSpec::Function(DynamicToolFunctionSpec {
        name: tool_name.to_string(),
        description: "Demo dynamic tool".to_string(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "city": { "type": "string" }
            },
            "required": ["city"],
            "additionalProperties": false,
        }),
        output_schema: None,
        defer_loading: false,
    });

    let thread_req = mcp
        .send_thread_start_request_with_auto_env(ThreadStartParams {
            dynamic_tools: Some(vec![dynamic_tool]),
            ..Default::default()
        })
        .await?;
    let thread_resp: JSONRPCResponse = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_message(RequestId::Integer(thread_req)),
    )
    .await??;
    let ThreadStartResponse { thread, .. } = to_response::<ThreadStartResponse>(thread_resp)?;
    let thread_id = thread.id.clone();

    let turn_req = mcp
        .send_turn_start_request(TurnStartParams {
            thread_id: thread_id.clone(),
            client_user_message_id: None,
            input: vec![V2UserInput::Text {
                text: "Run the tool".to_string(),
                text_elements: Vec::new(),
            }],
            ..Default::default()
        })
        .await?;
    let turn_resp: JSONRPCResponse = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_message(RequestId::Integer(turn_req)),
    )
    .await??;
    let TurnStartResponse { turn } = to_response::<TurnStartResponse>(turn_resp)?;
    let turn_id = turn.id.clone();

    let started = wait_for_dynamic_tool_started(&mut mcp, call_id).await?;
    assert_eq!(started.thread_id, thread_id.clone());
    assert_eq!(started.turn_id, turn_id.clone());

    let request = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_request_message(),
    )
    .await??;
    let (request_id, actual_params) = match request {
        ServerRequest::DynamicToolCall { request_id, params } => (request_id, params),
        other => panic!("expected DynamicToolCall request, got {other:?}"),
    };

    let params = DynamicToolCallParams {
        supported_result_format: Some(
            codex_app_server_protocol::DynamicToolResultFormat::StructuredContent,
        ),
        thread_id,
        turn_id,
        call_id: call_id.to_string(),
        namespace: None,
        tool: tool_name.to_string(),
        arguments: tool_args,
    };
    assert_eq!(actual_params, params);

    Ok(PendingDynamicToolCall {
        mcp,
        server,
        request_id,
        params,
    })
}

#[test_case::test_case(false; "dedup_disabled")]
#[test_case::test_case(true; "dedup_enabled")]
#[tokio::test]
async fn dynamic_tool_code_mode_round_trip_decodes_wire_results_and_errors(
    dedup: bool,
) -> Result<()> {
    let server = responses::start_mock_server().await;
    let script = r#"
const keys = ["native", "content-items", "tool-error", "request-error", "malformed"];
const results = await Promise.all(keys.map(key => tools.lookup({ key })));
text(results[0]);
text(results[2]);
text(JSON.stringify(results));
"#;
    responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("resp-1"),
            responses::ev_custom_tool_call("cell", "exec", script),
            responses::ev_completed("resp-1"),
        ]),
    )
    .await;
    let follow_up = responses::mount_sse_once(
        &server,
        create_final_assistant_message_sse_response("Done")?,
    )
    .await;

    let home = TempDir::new()?;
    let config = MockResponsesConfig::new(&server.uri()).enable_feature(Feature::CodeModeOnly);
    if dedup {
        config.enable_feature(Feature::CodeModeMcpResultDedup)
    } else {
        config.disable_feature(Feature::CodeModeMcpResultDedup)
    }
    .write(home.path())?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    let thread = app
        .start_thread(ThreadStartParams {
            dynamic_tools: Some(vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
                name: "lookup".to_owned(),
                description: "Look up a value.".to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {"key": {"type": "string"}},
                    "required": ["key"],
                    "additionalProperties": false
                }),
                output_schema: None,
                defer_loading: false,
            })]),
            ..Default::default()
        })
        .await?
        .thread;
    let start_id = app
        .send_turn_start_request(TurnStartParams {
            thread_id: thread.id.clone(),
            input: vec![V2UserInput::Text {
                text: "Run the lookups.".to_owned(),
                text_elements: Vec::new(),
            }],
            ..Default::default()
        })
        .await?;
    let _: TurnStartResponse = app.read_response(start_id).await?;

    let structured = json!({"threads": [{"id":"🌿", "attributes":[{}, [], "\n\""]}]});
    let content_items_text = r#"{"threads":[]}"#;
    let mut native_call_id = None;
    for _ in 0..5 {
        let ServerRequest::DynamicToolCall { request_id, params } = timeout(
            DEFAULT_READ_TIMEOUT,
            app.read_stream_until_request_message(),
        )
        .await??
        else {
            anyhow::bail!("expected a dynamic tool request");
        };
        let result = match params.arguments["key"].as_str() {
            Some("native") => {
                native_call_id = Some(params.call_id);
                json!({"success":true, "structuredContent": structured})
            }
            Some("content-items") => json!({
                "success":true, "contentItems":[{"type": "inputText", "text": content_items_text}],
                "_meta": {"client":"extension"}
            }),
            Some("tool-error") => json!({"success":false, "errorMessage": "History unavailable"}),
            Some("request-error") => {
                app.send_error(
                    request_id,
                    JSONRPCErrorError {
                        code: -32000,
                        message: "Client disconnected".to_owned(),
                        data: None,
                    },
                )
                .await?;
                continue;
            }
            Some("malformed") => {
                json!({"success":true, "contentItems":[], "structuredContent": {}})
            }
            key => anyhow::bail!("unexpected lookup key {key:?}"),
        };
        app.send_response(request_id, result).await?;
    }

    timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_notification_message("turn/completed"),
    )
    .await??;
    let body = follow_up.single_request().body_json();
    let output = body["input"]
        .as_array()
        .context("expected request input")?
        .iter()
        .find(|item| item["type"] == "custom_tool_call_output" && item["call_id"] == "cell")
        .context("expected executed Code Mode cell")?;
    let printed = output["output"]
        .as_array()
        .context("expected Code Mode output content")?
        .iter()
        .filter_map(|part| part["text"].as_str())
        .filter_map(|text| serde_json::from_str::<Value>(text).ok())
        .collect::<Vec<_>>();
    let error = |message: &str| {
        json!({
            "content": [{"type": "text", "text": message}], "isError": true,
        })
    };
    let native = json!({
        "content": [{"type": "text", "text": structured.to_string()}],
        "structuredContent": structured, "isError": false,
    });
    let printed_native = if dedup {
        json!({"structuredContent": structured, "isError": false})
    } else {
        native.clone()
    };
    assert_eq!(
        printed,
        vec![
            printed_native,
            error("History unavailable"),
            json!([
                native,
                content_items_text,
                error("History unavailable"),
                "dynamic tool request failed",
                error("dynamic tool response was invalid"),
            ]),
        ],
    );

    let read_id = app
        .send_request(
            "thread/read",
            Some(json!({
                "threadId": thread.id, "includeTurns": true
            })),
        )
        .await?;
    let saved: ThreadReadResponse = app.read_response(read_id).await?;
    let native_call_id = native_call_id.context("expected native tool request")?;
    let saved_output = saved
        .thread
        .turns
        .into_iter()
        .flat_map(|turn| turn.items)
        .find_map(|item| {
            if let ThreadItemPayload::DynamicToolCall {
                id,
                success,
                content_items,
                ..
            } = item.payload
                && id == native_call_id
            {
                return Some((success, content_items));
            }
            None
        })
        .context("expected saved dynamic tool call")?;
    assert_eq!(
        saved_output,
        (
            Some(true),
            Some(vec![DynamicToolCallOutputContentItem::InputText {
                text: structured.to_string()
            }])
        )
    );
    Ok(())
}

/// Ensures dynamic tool call responses can include structured content items.
#[tokio::test]
async fn dynamic_tool_call_round_trip_handles_content_items() -> Result<()> {
    let call_id = "dyn-call-items-1";
    let PendingDynamicToolCall {
        mut mcp,
        server,
        request_id,
        params,
    } = start_function_dynamic_tool_call(call_id).await?;

    let response_content_items = vec![
        DynamicToolCallOutputContentItem::InputText {
            text: "dynamic-ok".to_string(),
        },
        DynamicToolCallOutputContentItem::InputImage {
            image_url: Arc::from(TINY_PNG_DATA_URL),
        },
        DynamicToolCallOutputContentItem::InputAudio {
            audio_url: INLINE_AUDIO_DATA_URL.to_string(),
        },
    ];
    let model_content_items = vec![
        FunctionCallOutputContentItem::InputText {
            text: "dynamic-ok".to_string(),
        },
        FunctionCallOutputContentItem::InputImage {
            image: ImageReference::Inline {
                image_url: Arc::from(TINY_PNG_DATA_URL),
            },
            detail: Some(DEFAULT_IMAGE_DETAIL),
        },
        FunctionCallOutputContentItem::inline_audio(INLINE_AUDIO_DATA_URL.to_string()),
    ];
    let response = DynamicToolCallResponse {
        content_items: response_content_items,
        success: true,
    };
    mcp.send_response(request_id, serde_json::to_value(response)?)
        .await?;

    let completed = wait_for_dynamic_tool_completed(&mut mcp, call_id).await?;
    assert_eq!(completed.thread_id, params.thread_id);
    assert_eq!(completed.turn_id, params.turn_id);
    let ThreadItemPayload::DynamicToolCall {
        status,
        content_items: completed_content_items,
        success,
        ..
    } = completed.item.payload
    else {
        panic!("expected dynamic tool call item");
    };
    assert_eq!(status, DynamicToolCallStatus::Completed);
    assert_eq!(
        completed_content_items,
        Some(vec![
            DynamicToolCallOutputContentItem::InputText {
                text: "dynamic-ok".to_string(),
            },
            DynamicToolCallOutputContentItem::InputImage {
                image_url: Arc::from(TINY_PNG_DATA_URL),
            },
            DynamicToolCallOutputContentItem::InputAudio {
                audio_url: INLINE_AUDIO_DATA_URL.to_string(),
            },
        ])
    );
    assert_eq!(success, Some(true));

    timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    let bodies = responses_bodies(&server).await?;
    let output_value = bodies
        .iter()
        .find_map(|body| function_call_output_raw_output(body, call_id))
        .context("expected function_call_output output in follow-up request")?;
    assert_eq!(
        output_value,
        json!([
            {
                "type": "input_text",
                "text": "dynamic-ok"
            },
            {
                "type": "input_image",
                "image_url": TINY_PNG_DATA_URL,
                "detail": "high"
            },
            {
                "type": "input_audio",
                "audio_url": INLINE_AUDIO_DATA_URL
            }
        ])
    );

    let payload = bodies
        .iter()
        .find_map(|body| function_call_output_payload(body, call_id))
        .context("expected function_call_output in follow-up request")?;
    assert_eq!(
        payload.body,
        FunctionCallOutputBody::ContentItems(model_content_items.clone())
    );
    assert_eq!(payload.success, None);
    assert_eq!(
        serde_json::to_string(&payload)?,
        serde_json::to_string(&model_content_items)?
    );

    Ok(())
}

#[tokio::test]
async fn dynamic_tool_remote_image_response_becomes_model_visible_error() -> Result<()> {
    let call_id = "dyn-call-remote-image";
    let PendingDynamicToolCall {
        mut mcp,
        server,
        request_id,
        params,
    } = start_function_dynamic_tool_call(call_id).await?;

    let response = DynamicToolCallResponse {
        content_items: vec![DynamicToolCallOutputContentItem::InputImage {
            image_url: Arc::from("https://example.com/tool.png"),
        }],
        success: true,
    };
    mcp.send_response(request_id, serde_json::to_value(response)?)
        .await?;

    let completed = wait_for_dynamic_tool_completed(&mut mcp, call_id).await?;
    assert_eq!(completed.thread_id, params.thread_id);
    assert_eq!(completed.turn_id, params.turn_id);
    let ThreadItemPayload::DynamicToolCall {
        status,
        content_items,
        success,
        ..
    } = completed.item.payload
    else {
        panic!("expected dynamic tool call item");
    };
    assert_eq!(status, DynamicToolCallStatus::Failed);
    assert_eq!(
        content_items,
        Some(vec![DynamicToolCallOutputContentItem::InputText {
            text: REMOTE_IMAGE_URL_ERROR.to_string(),
        }])
    );
    assert_eq!(success, Some(false));

    timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    let output = responses_bodies(&server)
        .await?
        .iter()
        .find_map(|body| function_call_output_raw_output(body, call_id))
        .context("expected function_call_output output in follow-up request")?;
    assert_eq!(output, json!(REMOTE_IMAGE_URL_ERROR));

    Ok(())
}

#[tokio::test]
async fn dynamic_tool_remote_audio_response_becomes_model_visible_error() -> Result<()> {
    let call_id = "dyn-call-remote-audio";
    let PendingDynamicToolCall {
        mut mcp,
        server,
        request_id,
        params,
    } = start_function_dynamic_tool_call(call_id).await?;

    let response = DynamicToolCallResponse {
        content_items: vec![DynamicToolCallOutputContentItem::InputAudio {
            audio_url: "https://example.com/tool.wav".to_string(),
        }],
        success: true,
    };
    mcp.send_response(request_id, serde_json::to_value(response)?)
        .await?;

    let completed = wait_for_dynamic_tool_completed(&mut mcp, call_id).await?;
    assert_eq!(completed.thread_id, params.thread_id);
    assert_eq!(completed.turn_id, params.turn_id);
    let ThreadItemPayload::DynamicToolCall {
        status,
        content_items,
        success,
        ..
    } = completed.item.payload
    else {
        panic!("expected dynamic tool call item");
    };
    assert_eq!(status, DynamicToolCallStatus::Failed);
    assert_eq!(
        content_items,
        Some(vec![DynamicToolCallOutputContentItem::InputText {
            text: INVALID_AUDIO_URL_ERROR.to_string(),
        }])
    );
    assert_eq!(success, Some(false));

    timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    let output = responses_bodies(&server)
        .await?
        .iter()
        .find_map(|body| function_call_output_raw_output(body, call_id))
        .context("expected function_call_output output in follow-up request")?;
    assert_eq!(output, json!(INVALID_AUDIO_URL_ERROR));

    Ok(())
}

async fn responses_bodies(server: &MockServer) -> Result<Vec<Value>> {
    let requests = server
        .received_requests()
        .await
        .context("failed to fetch received requests")?;

    requests
        .into_iter()
        .filter(|req| req.url.path().ends_with("/responses"))
        .map(|req| {
            req.body_json::<Value>()
                .context("request body should be JSON")
        })
        .collect()
}

fn find_tool<'a>(body: &'a Value, name: &str) -> Option<&'a Value> {
    body.get("tools")
        .and_then(Value::as_array)
        .and_then(|tools| {
            tools
                .iter()
                .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
        })
}

fn function_call_output_payload(body: &Value, call_id: &str) -> Option<FunctionCallOutputPayload> {
    function_call_output_raw_output(body, call_id)
        .and_then(|output| serde_json::from_value(output).ok())
}

fn function_call_output_raw_output(body: &Value, call_id: &str) -> Option<Value> {
    body.get("input")
        .and_then(Value::as_array)
        .and_then(|items| {
            items.iter().find(|item| {
                item.get("type").and_then(Value::as_str) == Some("function_call_output")
                    && item.get("call_id").and_then(Value::as_str) == Some(call_id)
            })
        })
        .and_then(|item| item.get("output"))
        .cloned()
}

async fn wait_for_dynamic_tool_started(
    mcp: &mut TestAppServer,
    call_id: &str,
) -> Result<ItemStartedNotification> {
    loop {
        let notification: JSONRPCNotification = timeout(
            DEFAULT_READ_TIMEOUT,
            mcp.read_stream_until_notification_message("item/started"),
        )
        .await??;
        let Some(params) = notification.params else {
            continue;
        };
        let started: ItemStartedNotification = serde_json::from_value(params)?;
        if matches!(&started.item.payload, ThreadItemPayload::DynamicToolCall { id, .. } if id == call_id)
        {
            return Ok(started);
        }
    }
}

async fn wait_for_dynamic_tool_completed(
    mcp: &mut TestAppServer,
    call_id: &str,
) -> Result<ItemCompletedNotification> {
    loop {
        let notification: JSONRPCNotification = timeout(
            DEFAULT_READ_TIMEOUT,
            mcp.read_stream_until_notification_message("item/completed"),
        )
        .await??;
        let Some(params) = notification.params else {
            continue;
        };
        let completed: ItemCompletedNotification = serde_json::from_value(params)?;
        if matches!(&completed.item.payload, ThreadItemPayload::DynamicToolCall { id, .. } if id == call_id)
        {
            return Ok(completed);
        }
    }
}
