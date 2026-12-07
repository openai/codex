use anyhow::Context;
use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::create_final_assistant_message_sse_response;
use app_test_support::create_request_permissions_sse_response;
use app_test_support::write_models_cache_with_models;
use codex_app_server_protocol::AdditionalPermissionProfile;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::CommandExecutionApprovalDecision;
use codex_app_server_protocol::CommandExecutionRequestApprovalResponse;
use codex_app_server_protocol::ErrorNotification;
use codex_app_server_protocol::FileChangeApprovalDecision;
use codex_app_server_protocol::FileChangeRequestApprovalResponse;
use codex_app_server_protocol::JSONRPCMessage;
use codex_app_server_protocol::PermissionGrantScope;
use codex_app_server_protocol::PermissionsRequestApprovalResponse;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::ServerRequestResolvedNotification;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::ThreadStatus;
use codex_app_server_protocol::ThreadUnreadPosition;
use codex_app_server_protocol::TurnCompletedNotification;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserInput as V2UserInput;
use codex_exec_server::ReadFileOptions;
use codex_features::Feature;
use codex_models_manager::model_info::model_info_from_slug;
use codex_protocol::models::FileSystemPermissions;
use codex_protocol::openai_models::ApplyPatchToolType;
use codex_protocol::request_permissions::PermissionGrantScope as CorePermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionProfile;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use core_test_support::responses;
use core_test_support::skip_if_wine_exec;
use pretty_assertions::assert_eq;
use serde_json::json;
use test_case::test_case;
use tokio::time::timeout;

const DEFAULT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// An awaited permission approval applies to the next command in the same code-mode cell.
/// Strict review must also apply immediately, even to a command needing no additional access.
#[test_case(PermissionGrantScope::Turn, false; "turn")]
#[test_case(PermissionGrantScope::Session, false; "session")]
#[test_case(PermissionGrantScope::Turn, true; "strict_review")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn code_mode_uses_permissions_approved_in_the_same_cell(
    scope: PermissionGrantScope,
    strict_auto_review: bool,
) -> Result<()> {
    skip_if_wine_exec!(
        Ok(()),
        "Wine does not emulate Windows restricted-token and ACL sandbox semantics"
    );
    let codex_home = tempfile::TempDir::new()?;
    let server = responses::start_mock_server().await;
    MockResponsesConfig::new(&server.uri())
        .with_model("gpt-5.4")
        .with_approval_policy("on-request")
        .with_sandbox_mode("read-only")
        .with_root_config(r#"approvals_reviewer = "user""#)
        .enable_feature(Feature::RequestPermissionsTool)
        .enable_feature(Feature::CodeModeOnly)
        .enable_feature(Feature::GuardianApproval)
        .write(codex_home.path())?;
    write_models_cache_with_models(codex_home.path(), vec![model_info_from_slug("gpt-5.4")])
        .await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let cwd = app.auto_env()?.selection().cwd.clone();
    let fs = app.auto_env()?.environment().get_filesystem();
    let ThreadStartResponse { thread, .. } = app.start_thread(ThreadStartParams::default()).await?;

    let command = if strict_auto_review {
        "echo same-cell-review"
    } else {
        "echo same-cell-grant > granted.txt"
    };
    let mut events = vec![responses::sse(vec![
        responses::ev_response_created("same-cell"),
        responses::ev_custom_tool_call(
            "same-cell",
            "exec",
            &format!(
                r#"// @exec: {{"yield_time_ms": 60000}}
await tools.permissions__request_permissions({{permissions: {{file_system: {{write: ["."]}}}}}});
text(await tools.exec_command({{cmd: "{command}"}}));"#,
            ),
        ),
        responses::ev_completed("same-cell"),
    ])];
    if strict_auto_review {
        events.push(responses::sse(vec![
            responses::ev_response_created("guardian-review"),
            responses::ev_assistant_message(
                "guardian-review",
                r#"{"outcome":"deny","rationale":"same-cell command requires review"}"#,
            ),
            responses::ev_completed("guardian-review"),
        ]));
    }
    events.push(create_final_assistant_message_sse_response("done")?);
    let mock = responses::mount_sse_sequence(&server, events).await;
    let TurnStartResponse { turn } = app
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: thread.id.clone(),
                input: vec![V2UserInput::Text {
                    text: "request permission, then run the command in the same cell".to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;
    let request = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_request_message(),
    )
    .await??;
    let ServerRequest::PermissionsRequestApproval { request_id, params } = request else {
        anyhow::bail!("expected permission approval, got {request:?}");
    };
    assert_eq!((&params.thread_id, &params.turn_id), (&thread.id, &turn.id));
    app.send_response(
        request_id,
        json!({
            "permissions": params.permissions,
            "scope": scope,
            "strictAutoReview": strict_auto_review,
        }),
    )
    .await?;
    let mut command_approved = false;
    loop {
        match timeout(DEFAULT_READ_TIMEOUT, app.read_next_message()).await?? {
            JSONRPCMessage::Request(request)
                if cfg!(windows) && !strict_auto_review && !command_approved =>
            {
                // Without a Windows sandbox backend, command approval is still required.
                // Check the grant before approving so stale same-cell permissions still fail.
                let ServerRequest::CommandExecutionRequestApproval {
                    request_id,
                    params: command_params,
                } = ServerRequest::try_from(request)?
                else {
                    anyhow::bail!("expected Windows command approval");
                };
                assert_eq!(
                    (
                        command_params.thread_id,
                        command_params.turn_id,
                        command_params.environment_id,
                        command_params.cwd,
                        command_params.additional_permissions,
                    ),
                    (
                        thread.id.clone(),
                        turn.id.clone(),
                        params.environment_id.clone(),
                        Some(params.cwd.clone()),
                        Some(AdditionalPermissionProfile {
                            network: params.permissions.network.clone(),
                            file_system: params.permissions.file_system.clone(),
                        }),
                    ),
                );
                app.send_response(
                    request_id,
                    serde_json::to_value(CommandExecutionRequestApprovalResponse {
                        decision: CommandExecutionApprovalDecision::Accept,
                    })?,
                )
                .await?;
                command_approved = true;
            }
            JSONRPCMessage::Request(request) => {
                anyhow::bail!(
                    "the approved command must not ask for another approval: {request:?}"
                );
            }
            JSONRPCMessage::Notification(notification)
                if notification.method == "turn/completed" =>
            {
                let completed: TurnCompletedNotification =
                    serde_json::from_value(notification.params.expect("turn/completed params"))?;
                assert_eq!(
                    (
                        completed.thread_id,
                        completed.turn.id,
                        completed.turn.status
                    ),
                    (thread.id, turn.id, TurnStatus::Completed),
                );
                break;
            }
            _ => {}
        }
    }

    let requests = mock.requests();
    let output = requests
        .last()
        .expect("model continuation")
        .custom_tool_call_output("same-cell");
    if strict_auto_review {
        assert_eq!(
            requests
                .iter()
                .filter(|request| {
                    request.body_json()["client_metadata"]["x-openai-subagent"] == "guardian"
                })
                .count(),
            1,
            "strict review must apply to the next command in the same cell; output: {output}",
        );
        assert!(
            output
                .to_string()
                .contains("same-cell command requires review")
        );
    } else {
        let contents = fs
            .read_file(
                &cwd.join("granted.txt")?,
                ReadFileOptions::default(),
                /*sandbox*/ None,
            )
            .await
            .with_context(|| {
                format!("the approved same-cell command must write the file; output: {output}")
            })?;
        assert_eq!(String::from_utf8(contents)?.trim(), "same-cell-grant");
    }
    Ok(())
}

/// A step captures earlier RPC grants and keeps them after the active turn changes.
/// The new turn inherits session grants but must request approval for turn-scoped grants.
#[test_case(PermissionGrantScope::Turn; "turn")]
#[test_case(PermissionGrantScope::Session; "session")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn steps_capture_permission_grants_and_preserve_their_scope(
    scope: PermissionGrantScope,
) -> Result<()> {
    skip_if_wine_exec!(
        Ok(()),
        "Wine does not emulate Windows restricted-token and ACL sandbox semantics"
    );
    let codex_home = tempfile::TempDir::new()?;
    let server = responses::start_mock_server().await;
    MockResponsesConfig::new(&server.uri())
        .with_model("gpt-5.4")
        .with_approval_policy("on-request")
        .with_sandbox_mode("read-only")
        .with_root_config(r#"approvals_reviewer = "user""#)
        .enable_feature(Feature::RequestPermissionsTool)
        .enable_feature(Feature::CodeModeOnly)
        .write(codex_home.path())?;
    let mut model = model_info_from_slug("gpt-5.4");
    model.apply_patch_tool_type = Some(ApplyPatchToolType::Freeform);
    model.experimental_supported_tools = vec!["test_sync_tool".to_string()];
    write_models_cache_with_models(codex_home.path(), vec![model]).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let cwd = app.auto_env()?.selection().cwd.clone();
    let fs = app.auto_env()?.environment().get_filesystem();
    let ThreadStartResponse { thread, .. } = app.start_thread(ThreadStartParams::default()).await?;

    // The old cell cannot resume until a tool is executing in the next turn.
    let barrier = r#"await tools.test_sync_tool({barrier: {
        id: "permission-grant-turns", participants: 2, timeout_ms: 60000
    }});"#;
    let mut first_cell_id = None;
    for turn_index in 0..2 {
        let events = match &first_cell_id {
            None => vec![
                // Request approval in an earlier step so the file-writing cell captures it.
                responses::sse(vec![
                    responses::ev_response_created("request-grant"),
                    responses::ev_custom_tool_call(
                        "request-grant-cell",
                        "exec",
                        r#"// @exec: {"yield_time_ms": 60000}
await tools.permissions__request_permissions({permissions: {file_system: {write: ["."]}}});"#,
                    ),
                    responses::ev_completed("request-grant"),
                ]),
                responses::sse(vec![
                    responses::ev_response_created("first-turn"),
                    responses::ev_custom_tool_call(
                        "first-cell",
                        "exec",
                        &format!(
                            r#"// @exec: {{"yield_time_ms": 60000}}
text(await tools.apply_patch("*** Begin Patch\n*** Add File: first.txt\n+first turn\n*** End Patch"));
yield_control();
{barrier}
text(await tools.apply_patch("*** Begin Patch\n*** Add File: original.txt\n+original turn\n*** End Patch"));"#,
                        ),
                    ),
                    responses::ev_completed("first-turn"),
                ]),
                create_final_assistant_message_sse_response("first turn done")?,
            ],
            Some(cell_id) => vec![
                responses::sse(vec![
                    responses::ev_response_created("next-turn"),
                    responses::ev_custom_tool_call(
                        "next-cell",
                        "exec",
                        &format!(
                            r#"// @exec: {{"yield_time_ms": 60000}}
{barrier}
text(await tools.apply_patch("*** Begin Patch\n*** Add File: next.txt\n+next turn\n*** End Patch"));"#,
                        ),
                    ),
                    responses::ev_completed("next-turn"),
                ]),
                responses::sse(vec![
                    responses::ev_response_created("wait-original"),
                    responses::ev_function_call(
                        "wait-original",
                        "wait",
                        &json!({
                            "cell_id": cell_id, "yield_time_ms": 60000,
                        })
                        .to_string(),
                    ),
                    responses::ev_completed("wait-original"),
                ]),
                create_final_assistant_message_sse_response("next turn done")?,
            ],
        };
        let mock = responses::mount_sse_sequence(&server, events).await;
        let TurnStartResponse { turn } = app
            .request(|request_id| ClientRequest::TurnStart {
                request_id,
                params: TurnStartParams {
                    thread_id: thread.id.clone(),
                    input: vec![V2UserInput::Text {
                        text: "write the file".to_string(),
                        text_elements: Vec::new(),
                    }],
                    ..Default::default()
                },
            })
            .await?;
        let mut saw_approval = false;
        loop {
            match timeout(DEFAULT_READ_TIMEOUT, app.read_next_message()).await?? {
                JSONRPCMessage::Request(request) => {
                    let request: ServerRequest =
                        serde_json::from_value(serde_json::to_value(request)?)?;
                    match request {
                        ServerRequest::PermissionsRequestApproval { request_id, params } => {
                            assert_eq!((turn_index, saw_approval), (0, false));
                            assert_eq!(
                                (&params.thread_id, &params.turn_id),
                                (&thread.id, &turn.id)
                            );
                            app.send_response(
                                request_id,
                                json!({"permissions": params.permissions, "scope": scope}),
                            )
                            .await?;
                        }
                        ServerRequest::FileChangeRequestApproval { request_id, params } => {
                            assert_eq!(
                                (turn_index, scope, saw_approval),
                                (1, PermissionGrantScope::Turn, false)
                            );
                            assert_eq!(
                                (&params.thread_id, &params.turn_id),
                                (&thread.id, &turn.id)
                            );
                            app.send_response(
                                request_id,
                                serde_json::to_value(FileChangeRequestApprovalResponse {
                                    decision: FileChangeApprovalDecision::Decline,
                                })?,
                            )
                            .await?;
                        }
                        request => anyhow::bail!("unexpected server request: {request:?}"),
                    }
                    saw_approval = true;
                }
                JSONRPCMessage::Notification(notification)
                    if notification.method == "turn/completed" =>
                {
                    let completed: TurnCompletedNotification = serde_json::from_value(
                        notification.params.expect("turn/completed params"),
                    )?;
                    assert_eq!(
                        (
                            completed.thread_id,
                            completed.turn.id,
                            completed.turn.status
                        ),
                        (thread.id.clone(), turn.id, TurnStatus::Completed),
                    );
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(
            saw_approval,
            turn_index == 0 || scope == PermissionGrantScope::Turn
        );
        if turn_index == 0 {
            assert_eq!(
                fs.read_file(
                    &cwd.join("first.txt")?,
                    ReadFileOptions::default(),
                    /*sandbox*/ None
                )
                .await?,
                b"first turn\n",
            );
            let requests = mock.requests();
            assert_eq!(requests.len(), 3);
            let output = requests[2].custom_tool_call_output("first-cell");
            let header = output["output"][0]["text"].as_str().expect("cell status");
            first_cell_id = Some(
                header
                    .strip_prefix("Script running with cell ID ")
                    .and_then(|rest| rest.lines().next())
                    .expect("first cell must yield before the next turn")
                    .to_string(),
            );
        } else {
            let requests = mock.requests();
            assert_eq!(requests.len(), 3);
            let output = requests[2].function_call_output("wait-original");
            assert!(
                output["output"][0]["text"]
                    .as_str()
                    .expect("cell status")
                    .starts_with("Script completed")
            );
        }
    }

    // The first cell writes with its own grant after the active turn has changed.
    assert_eq!(
        fs.read_file(
            &cwd.join("original.txt")?,
            ReadFileOptions::default(),
            /*sandbox*/ None
        )
        .await?,
        b"original turn\n"
    );
    match scope {
        PermissionGrantScope::Session => {
            assert_eq!(
                fs.read_file(
                    &cwd.join("next.txt")?,
                    ReadFileOptions::default(),
                    /*sandbox*/ None
                )
                .await?,
                b"next turn\n"
            );
        }
        PermissionGrantScope::Turn => {
            assert_eq!(
                fs.read_file(
                    &cwd.join("next.txt")?,
                    ReadFileOptions::default(),
                    /*sandbox*/ None
                )
                .await
                .expect_err("the declined write must not create a file")
                .kind(),
                std::io::ErrorKind::NotFound,
            );
        }
    }
    Ok(())
}

enum BackgroundReply {
    Grant,
    StrictReview,
    InvalidPath,
}

/// Grants belong to the originating turn. A malformed reply interrupts the
/// turn currently serving the request and leaves the thread usable.
#[test_case(BackgroundReply::Grant; "turn_grant")]
#[test_case(BackgroundReply::StrictReview; "strict_review")]
#[test_case(BackgroundReply::InvalidPath; "invalid_path")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_cell_uses_permissions_requested_after_next_turn_starts(
    reply: BackgroundReply,
) -> Result<()> {
    let strict_auto_review = matches!(reply, BackgroundReply::StrictReview);
    skip_if_wine_exec!(
        Ok(()),
        "Wine does not emulate Windows restricted-token and ACL sandbox semantics"
    );
    let codex_home = tempfile::TempDir::new()?;
    let server = responses::start_mock_server().await;
    MockResponsesConfig::new(&server.uri())
        .with_model("gpt-5.4")
        .with_approval_policy("on-request")
        .with_sandbox_mode("read-only")
        .with_root_config(r#"approvals_reviewer = "user""#)
        .enable_feature(Feature::RequestPermissionsTool)
        .enable_feature(Feature::CodeModeOnly)
        .enable_feature(Feature::GuardianApproval)
        .write(codex_home.path())?;
    let mut model = model_info_from_slug("gpt-5.4");
    model.apply_patch_tool_type = Some(ApplyPatchToolType::Freeform);
    model.experimental_supported_tools = vec!["test_sync_tool".to_string()];
    write_models_cache_with_models(codex_home.path(), vec![model]).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let cwd = app.auto_env()?.selection().cwd.clone();
    let fs = app.auto_env()?.environment().get_filesystem();
    let ThreadStartResponse { thread, .. } = app.start_thread(ThreadStartParams::default()).await?;
    let operation = if strict_auto_review {
        r#"text(await tools.exec_command({cmd: "echo background-cell-review"}));"#
    } else {
        r#"text(await tools.apply_patch("*** Begin Patch\n*** Add File: granted.txt\n+background-cell-grant\n*** End Patch"));"#
    };
    let started = r#"await tools.test_sync_tool({barrier: {
        id: "next-turn-started", participants: 2, timeout_ms: 60000
    }});"#;
    let first_mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("first-turn"),
                responses::ev_custom_tool_call(
                    "background-cell",
                    "exec",
                    &format!(
                        r#"// @exec: {{"yield_time_ms": 60000}}
yield_control();
{started}
await tools.permissions__request_permissions({{permissions: {{file_system: {{write: ["."]}}}}}});
{operation}"#,
                    ),
                ),
                responses::ev_completed("first-turn"),
            ]),
            create_final_assistant_message_sse_response("first turn done")?,
        ],
    )
    .await;
    let TurnStartResponse { turn: first_turn } = app
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: thread.id.clone(),
                input: vec![V2UserInput::Text {
                    text: "start a background cell".to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;
    let completed: TurnCompletedNotification = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_notification("turn/completed"),
    )
    .await??;
    assert_eq!(completed.turn.id, first_turn.id);
    assert_eq!(completed.turn.status, TurnStatus::Completed);
    let requests = first_mock.requests();
    let (output, _) = requests
        .last()
        .expect("first turn continuation")
        .custom_tool_call_output_content_and_success("background-cell")
        .context("background cell output")?;
    let output = output.context("background cell status")?;
    let cell_id = output
        .strip_prefix("Script running with cell ID ")
        .and_then(|rest| rest.lines().next())
        .with_context(|| format!("background cell must yield: {output}"))?;

    // Guardian and the parent may sample concurrently after the barrier releases.
    let guardian_mock = responses::mount_sse_once_match(
        &server,
        wiremock::matchers::body_partial_json(json!({
            "client_metadata": {"x-openai-subagent": "guardian"},
        })),
        responses::sse(vec![
            responses::ev_response_created("guardian-review"),
            responses::ev_assistant_message(
                "guardian-review",
                r#"{"outcome":"deny","rationale":"background command requires review"}"#,
            ),
            responses::ev_completed("guardian-review"),
        ]),
    )
    .await;
    // An invalid grant can interrupt before the model asks to wait on the cell.
    responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("next-turn"),
            responses::ev_custom_tool_call(
                "next-cell",
                "exec",
                &format!("// @exec: {{\"yield_time_ms\": 60000}}\n{started}"),
            ),
            responses::ev_completed("next-turn"),
        ]),
    )
    .await;
    responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("wait-background"),
            responses::ev_function_call(
                "wait-background",
                "wait",
                &json!({"cell_id": cell_id, "yield_time_ms": 60000}).to_string(),
            ),
            responses::ev_completed("wait-background"),
        ]),
    )
    .await;
    let mock = responses::mount_sse_once(
        &server,
        create_final_assistant_message_sse_response("next turn done")?,
    )
    .await;
    let TurnStartResponse { turn } = app
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: thread.id.clone(),
                input: vec![V2UserInput::Text {
                    text: "resume the background cell".to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;
    let mut saw_permission_request = false;
    let mut path_error = None;
    let mut unexpected_approvals = Vec::new();
    loop {
        match timeout(DEFAULT_READ_TIMEOUT, app.read_next_message()).await?? {
            JSONRPCMessage::Request(request) => match ServerRequest::try_from(request)? {
                ServerRequest::PermissionsRequestApproval { request_id, params } => {
                    assert!(!saw_permission_request);
                    assert_eq!(
                        (&params.thread_id, &params.turn_id),
                        (&thread.id, &first_turn.id)
                    );
                    let permissions = match reply {
                        BackgroundReply::InvalidPath => {
                            json!({"fileSystem": {"write": ["relative"]}})
                        }
                        _ => serde_json::to_value(params.permissions)?,
                    };
                    app.send_response(
                        request_id,
                        json!({
                            "permissions": permissions,
                            "scope": PermissionGrantScope::Turn,
                            "strictAutoReview": strict_auto_review,
                        }),
                    )
                    .await?;
                    saw_permission_request = true;
                }
                ServerRequest::FileChangeRequestApproval { request_id, params } => {
                    unexpected_approvals.push(params.turn_id);
                    app.send_response(
                        request_id,
                        serde_json::to_value(FileChangeRequestApprovalResponse {
                            decision: FileChangeApprovalDecision::Decline,
                        })?,
                    )
                    .await?;
                }
                request => anyhow::bail!("unexpected server request: {request:?}"),
            },
            JSONRPCMessage::Notification(notification) if notification.method == "error" => {
                let error: ErrorNotification =
                    serde_json::from_value(notification.params.context("error params")?)?;
                path_error = Some(error);
            }
            JSONRPCMessage::Notification(notification)
                if notification.method == "turn/completed" =>
            {
                let completed: TurnCompletedNotification =
                    serde_json::from_value(notification.params.expect("turn/completed params"))?;
                if matches!(reply, BackgroundReply::InvalidPath) {
                    let error = path_error.context("expected path error before turn/completed")?;
                    assert_eq!(
                        (&error.thread_id, &error.turn_id),
                        (&thread.id, &first_turn.id)
                    );
                    assert!(
                        error
                            .error
                            .message
                            .contains("failed to localize granted filesystem paths")
                    );
                    assert_eq!(
                        (completed.turn.id, completed.turn.status),
                        (turn.id, TurnStatus::Interrupted)
                    );
                    let read: ThreadReadResponse = app
                        .request(|request_id| ClientRequest::ThreadRead {
                            request_id,
                            params: ThreadReadParams {
                                thread_id: thread.id,
                                include_turns: false,
                            },
                        })
                        .await?;
                    assert_eq!(read.thread.status, ThreadStatus::Idle);
                    return Ok(());
                }
                assert_eq!(
                    (
                        completed.thread_id,
                        completed.turn.id,
                        completed.turn.status
                    ),
                    (thread.id.clone(), turn.id, TurnStatus::Completed)
                );
                break;
            }
            _ => {}
        }
    }
    assert!(saw_permission_request);
    assert_eq!(
        unexpected_approvals,
        Vec::<String>::new(),
        "A's approved write must not need a second approval after B starts"
    );
    let continuation = mock.single_request();
    if strict_auto_review {
        assert_eq!(
            guardian_mock
                .requests()
                .iter()
                .filter(
                    |request| request.body_json()["client_metadata"]["x-openai-subagent"]
                        == "guardian"
                )
                .count(),
            1,
            "strict review must apply to A's next command after B starts"
        );
        let output = continuation.function_call_output("wait-background");
        assert!(
            output
                .to_string()
                .contains("background command requires review")
        );
    } else {
        assert_eq!(
            fs.read_file(
                &cwd.join("granted.txt")?,
                ReadFileOptions::default(),
                /*sandbox*/ None
            )
            .await?,
            b"background-cell-grant\n"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invalid_permission_reply_marks_the_interrupted_turn_unread() -> Result<()> {
    let home = tempfile::TempDir::new()?;
    let server = responses::start_mock_server().await;
    responses::mount_sse_once(&server, create_request_permissions_sse_response("call")?).await;
    MockResponsesConfig::new(&server.uri())
        .enable_feature(Feature::Sqlite)
        .enable_feature(Feature::RequestPermissionsTool)
        .with_approval_policy("on-request")
        .write(home.path())?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    let thread_id = app
        .start_thread(ThreadStartParams::default())
        .await?
        .thread
        .id;
    app.send_turn_start_request(TurnStartParams {
        thread_id: thread_id.clone(),
        input: vec![V2UserInput::Text {
            text: "Pick a directory".into(),
            text_elements: vec![],
        }],
        ..Default::default()
    })
    .await?;
    let ServerRequest::PermissionsRequestApproval { request_id, .. } = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_request_message(),
    )
    .await??
    else {
        anyhow::bail!("expected a permission request");
    };
    app.send_response(
        request_id,
        json!({
            "permissions": {"fileSystem": {"write": ["relative"]}},
            "scope": "turn"
        }),
    )
    .await?;
    let completed: TurnCompletedNotification = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_notification("turn/completed"),
    )
    .await??;
    assert_eq!(completed.turn.status, TurnStatus::Interrupted);
    let read: ThreadReadResponse = app
        .request(|request_id| ClientRequest::ThreadRead {
            request_id,
            params: ThreadReadParams {
                thread_id,
                include_turns: false,
            },
        })
        .await?;
    assert_eq!(
        read.read_state.context("expected read state")?.first_unread,
        Some(ThreadUnreadPosition::Turn {
            turn_id: completed.turn.id
        })
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn request_permissions_round_trip() -> Result<()> {
    let codex_home = tempfile::TempDir::new()?;
    let project_root_entry = json!({
        "path": {
            "type": "special",
            "value": {"kind": "project_roots", "subpath": "output"}
        },
        "access": "write"
    });
    let responses = vec![
        create_request_permissions_sse_response("call1")?,
        responses::sse(vec![
            responses::ev_response_created("resp-2"),
            responses::ev_function_call(
                "call2",
                "request_permissions",
                &json!({
                    "permissions": {"file_system": {"entries": [project_root_entry]}}
                })
                .to_string(),
            ),
            responses::ev_completed("resp-2"),
        ]),
        create_final_assistant_message_sse_response("done")?,
    ];
    let server = responses::start_mock_server().await;
    let mock = responses::mount_sse_sequence(&server, responses).await;
    MockResponsesConfig::new(&server.uri())
        .with_approval_policy("on-request")
        .enable_feature(Feature::RequestPermissionsTool)
        .write(codex_home.path())?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let cwd = mcp.auto_env()?.selection().cwd.clone();
    let workspace_root = cwd.parent().expect("test cwd has a parent");
    let mut environment = mcp.auto_env_params()?;
    environment.runtime_workspace_roots = Some(vec![workspace_root.clone().into()]);

    let ThreadStartResponse { thread, .. } = mcp
        .start_thread(ThreadStartParams {
            model: Some("mock-model".to_string()),
            ..Default::default()
        })
        .await?;

    let TurnStartResponse { turn, .. } = mcp
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: thread.id.clone(),
                client_user_message_id: None,
                environments: Some(vec![environment]),
                input: vec![V2UserInput::Text {
                    text: "pick a directory".to_string(),
                    text_elements: Vec::new(),
                }],
                model: Some("mock-model".to_string()),
                ..Default::default()
            },
        })
        .await?;

    let server_req = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_request_message(),
    )
    .await??;
    let ServerRequest::PermissionsRequestApproval { request_id, params } = server_req else {
        panic!("expected PermissionsRequestApproval request, got: {server_req:?}");
    };

    assert_eq!(params.thread_id, thread.id);
    assert_eq!(params.turn_id, turn.id);
    assert_eq!(params.item_id, "call1");
    assert_eq!(params.cwd.as_str(), cwd.inferred_native_path_string());
    let request_cwd: PathUri = params
        .cwd
        .clone()
        .try_into()
        .expect("request cwd should remain target-native");
    assert_eq!(request_cwd, cwd);
    assert_eq!(params.reason, Some("Select a workspace root".to_string()));
    let requested_file_system = params
        .permissions
        .file_system
        .expect("request should include file system permissions");
    let requested_writes = requested_file_system
        .write
        .clone()
        .expect("request should include write permissions");
    assert_eq!(requested_writes.len(), 2);
    assert_eq!(
        requested_file_system.entries,
        Some(vec![
            codex_app_server_protocol::FileSystemSandboxEntry {
                path: codex_app_server_protocol::FileSystemPath::Path {
                    path: requested_writes[0].clone(),
                },
                access: codex_app_server_protocol::FileSystemAccessMode::Write,
            },
            codex_app_server_protocol::FileSystemSandboxEntry {
                path: codex_app_server_protocol::FileSystemPath::Path {
                    path: requested_writes[1].clone(),
                },
                access: codex_app_server_protocol::FileSystemAccessMode::Write,
            },
        ])
    );
    mcp.send_response(
        request_id,
        serde_json::to_value(PermissionsRequestApprovalResponse {
            permissions: codex_app_server_protocol::GrantedPermissionProfile {
                network: None,
                file_system: Some(codex_app_server_protocol::AdditionalFileSystemPermissions {
                    read: None,
                    write: Some(vec![requested_writes[0].clone()]),
                    glob_scan_max_depth: None,
                    entries: None,
                }),
            },
            scope: PermissionGrantScope::Turn,
            strict_auto_review: None,
        })?,
    )
    .await?;

    let server_req = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_request_message(),
    )
    .await??;
    let ServerRequest::PermissionsRequestApproval { request_id, params } = server_req else {
        panic!("expected PermissionsRequestApproval request, got: {server_req:?}");
    };
    assert_eq!(params.item_id, "call2");
    let resolved_request_id = request_id.clone();
    let outside_request: LegacyAppPathString = cwd.join("output")?.into();
    mcp.send_response(
        request_id,
        json!({
            "permissions": {"fileSystem": {"entries": [
                project_root_entry,
                {"path": {"type": "path", "path": outside_request}, "access": "write"}
            ]}}
        }),
    )
    .await?;

    let mut saw_resolved = false;
    loop {
        let message = timeout(DEFAULT_READ_TIMEOUT, mcp.read_next_message()).await??;
        let JSONRPCMessage::Notification(notification) = message else {
            continue;
        };
        match notification.method.as_str() {
            "serverRequest/resolved" => {
                let resolved: ServerRequestResolvedNotification = serde_json::from_value(
                    notification
                        .params
                        .clone()
                        .expect("serverRequest/resolved params"),
                )?;
                assert_eq!(resolved.thread_id, thread.id);
                if resolved.request_id == resolved_request_id {
                    saw_resolved = true;
                }
            }
            "turn/completed" => {
                assert!(saw_resolved, "serverRequest/resolved should arrive first");
                break;
            }
            _ => {}
        }
    }

    let (output, _) = mock.requests()[2]
        .function_call_output_content_and_success("call2")
        .expect("permission tool output");
    let response: RequestPermissionsResponse =
        serde_json::from_str(&output.expect("permission response text"))?;
    assert_eq!(
        response,
        RequestPermissionsResponse {
            permissions: RequestPermissionProfile {
                file_system: Some(FileSystemPermissions::from_read_write_path_uris(
                    /*read*/ None,
                    Some(vec![workspace_root.join("output")?]),
                )),
                ..Default::default()
            },
            scope: CorePermissionGrantScope::Turn,
            strict_auto_review: false,
        }
    );

    Ok(())
}
