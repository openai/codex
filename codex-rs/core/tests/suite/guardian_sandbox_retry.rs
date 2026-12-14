//! Exercises approval scope across a sandbox denial reported by a fake executor.

use super::PushedExecScenario;
use super::accept_initialized_exec_server;
use super::read_exec_server_json;
use super::respond_environment_info;
use super::send_exec_server_json;
use anyhow::Context;
use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_core::config::Config;
use codex_core::config::Constrained;
use codex_features::Feature;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::items::CommandExecutionStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::GranularApprovalConfig;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ItemStartedEvent;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::sandbox::SandboxType;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::startup::STARTUP_TIMEOUT;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::fs;
use std::sync::Arc;
use test_case::test_case;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::sync::oneshot;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_rechecks_unsandboxed_retry_after_sandboxed_approval() -> Result<()> {
    check_guardian_retry(/*allow_retry*/ false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_approved_retry_runs_without_the_sandbox() -> Result<()> {
    check_guardian_retry(/*allow_retry*/ true).await
}

#[derive(Clone)]
enum Retry {
    Approve,
    Decline,
    InterruptLaunch(Arc<Notify>),
    LaunchFailure,
}

async fn deny_first_launch(
    retry: Retry,
) -> Result<(String, oneshot::Sender<()>, tokio::task::JoinHandle<usize>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let exec_server_url = format!("ws://{}", listener.local_addr()?);
    let (stop_executor, mut stopped) = oneshot::channel();
    let executor = tokio::spawn(async move {
        let mut websocket = accept_initialized_exec_server(listener).await;
        let mut starts = 0;
        loop {
            let request = tokio::select! {
                _ = &mut stopped => return starts,
                request = read_exec_server_json(&mut websocket, STARTUP_TIMEOUT) => request,
            };
            let result = match request["method"].as_str() {
                Some("environment/info") => {
                    respond_environment_info(
                        &mut websocket,
                        &request["id"],
                        PushedExecScenario::Complete,
                    )
                    .await;
                    continue;
                }
                Some("fs/getMetadata" | "fs/readFile" | "fs/readDirectory") => {
                    send_exec_server_json(
                        &mut websocket,
                        json!({
                            "id": request["id"],
                            "error": {"code": -32004, "message": "not found"}
                        }),
                    )
                    .await;
                    continue;
                }
                Some("fs/canonicalize") => json!({"path": request["params"]["path"]}),
                Some("fs/walk") => json!({"entries": [], "errors": [], "truncated": false}),
                Some("process/start") => {
                    starts += 1;
                    let sandbox = &request["params"]["sandbox"];
                    if starts == 1 {
                        assert!(sandbox.is_object(), "the first attempt must be sandboxed");
                    } else {
                        assert_eq!(sandbox, &Value::Null);
                        match &retry {
                            Retry::LaunchFailure => {
                                send_exec_server_json(
                                    &mut websocket,
                                    json!({
                                        "id": request["id"],
                                        "error": {"code": -32000, "message": "retry spawn error"}
                                    }),
                                )
                                .await;
                                continue;
                            }
                            Retry::InterruptLaunch(started) => {
                                started.notify_one();
                                continue;
                            }
                            Retry::Approve | Retry::Decline => {}
                        }
                    }
                    let process_id = &request["params"]["processId"];
                    // Report completion before acknowledging start, so collecting the
                    // initial result cannot race the tool's yield deadline. A retry
                    // would succeed, making an approval bypass observable below.
                    let denied = starts == 1;
                    for message in [
                        json!({"method": "process/output", "params": {
                            "processId": process_id, "seq": 1, "stream": "stdout",
                            "chunk": BASE64_STANDARD.encode(if denied { "read-only file system" } else { "retried" }),
                        }}),
                        json!({"method": "process/exited", "params": {
                            "processId": process_id, "seq": 2,
                            "exitCode": if denied { 1 } else { 0 }, "sandboxDenied": denied,
                        }}),
                        json!({"method": "process/closed", "params": {"processId": process_id, "seq": 3}}),
                    ] {
                        send_exec_server_json(&mut websocket, message).await;
                    }
                    json!({
                        "processId": process_id,
                        "sandboxType": if denied { "macosSeatbelt" } else { "none" },
                    })
                }
                Some("process/read") => json!({
                    "chunks": [], "nextSeq": 4, "exited": true, "closed": true,
                    "exitCode": if starts == 1 { 1 } else { 0 },
                    "sandboxDenied": starts == 1, "failure": null,
                }),
                Some("process/terminate") => json!({"running": false}),
                method => panic!("unexpected exec-server request: {method:?}"),
            };
            send_exec_server_json(
                &mut websocket,
                json!({"id": request["id"], "result": result}),
            )
            .await;
        }
    });
    Ok((exec_server_url, stop_executor, executor))
}

fn configure_sandbox_retry(config: &mut Config) {
    config.project_doc_max_bytes = 0;
    let rules_dir = config.codex_home.join("rules");
    fs::create_dir_all(&rules_dir).expect("create rules directory");
    fs::write(
        rules_dir.join("default.rules"),
        r#"prefix_rule(pattern=["touch"], decision="prompt")"#,
    )
    .expect("write prompt rule");
    config.approvals_reviewer = ApprovalsReviewer::User;
    config.permissions.approval_policy =
        Constrained::allow_any(AskForApproval::Granular(GranularApprovalConfig {
            sandbox_approval: true,
            rules: true,
            skill_approval: false,
            request_permissions: false,
            mcp_elicitations: false,
        }));
    config
        .permissions
        .set_permission_profile(PermissionProfile::read_only())
        .expect("read-only profile");
}

fn sandbox_command() -> String {
    sse(vec![
        ev_function_call(
            "sandbox-retry",
            "exec_command",
            &json!({
                "cmd": "touch marker", "login": false,
                "sandbox_permissions": "use_default",
            })
            .to_string(),
        ),
        ev_completed("parent-command"),
    ])
}

async fn check_guardian_retry(allow_retry: bool) -> Result<()> {
    let server = start_mock_server().await;
    let (exec_server_url, stop_executor, executor) = deny_first_launch(Retry::Approve).await?;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sandbox_command(),
            sse(vec![
                ev_assistant_message("initial-review", r#"{"outcome":"allow"}"#),
                ev_completed("initial-review"),
            ]),
            sse(vec![
                ev_assistant_message(
                    "retry-review",
                    if allow_retry {
                        r#"{"outcome":"allow"}"#
                    } else {
                        r#"{"outcome":"deny","rationale":"The unsandboxed retry is not authorized."}"#
                    },
                ),
                ev_completed("retry-review"),
            ]),
            sse(vec![ev_completed("parent-done")]),
        ],
    )
    .await;
    let test = test_codex()
        .with_exec_server_url(exec_server_url)
        .with_config(|config| {
            configure_sandbox_retry(config);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config
                .features
                .disable(Feature::GuardianV2)
                .expect("synchronous Guardian reviews");
        })
        // The fake executor supplies the denial on every host, including remote-test CI.
        .build(&server)
        .await?;
    test.start_text_turn("Run the command with limited permissions.")
        .await?;
    // The exit watcher can publish the command result after the turn ends.
    let mut turn_complete = false;
    let mut command_complete = false;
    let mut items = Vec::new();
    wait_for_event(&test.codex, |event| {
        match event {
            EventMsg::ItemStarted(ItemStartedEvent {
                item: TurnItem::CommandExecution(item),
                ..
            })
            | EventMsg::ItemCompleted(ItemCompletedEvent {
                item: TurnItem::CommandExecution(item),
                ..
            }) => {
                assert_eq!(item.id, "sandbox-retry");
                command_complete |= matches!(event, EventMsg::ItemCompleted(_));
                items.push(item.clone());
            }
            EventMsg::TurnComplete(_) => turn_complete = true,
            _ => {}
        }
        turn_complete && command_complete
    })
    .await;
    let [start, end] = items.as_slice() else {
        anyhow::bail!("expected one start and completion: {items:?}");
    };
    assert!(start.process_id.is_some());
    assert_eq!(start.process_id, end.process_id);
    assert_eq!(start.status, CommandExecutionStatus::InProgress);
    stop_executor.send(()).expect("executor still serving");
    let outcome = (
        executor.await?,
        end.status,
        end.exit_code,
        end.aggregated_output.as_deref(),
    );
    let output = responses
        .function_call_output_text("sandbox-retry")
        .context("tool result")?;
    if allow_retry {
        assert_eq!(
            outcome,
            (
                2,
                CommandExecutionStatus::Completed,
                Some(0),
                Some("retried")
            )
        );
    } else {
        assert_eq!(end.sandbox_type, Some(SandboxType::MacosSeatbelt));
        assert_eq!(
            outcome,
            (
                1,
                CommandExecutionStatus::Failed,
                Some(1),
                Some("Command denied by sandbox")
            )
        );
        assert!(
            output.contains("The unsandboxed retry is not authorized."),
            "{output}"
        );
    }

    let requests = responses.requests();
    let actions = requests
        .iter()
        .filter(|request| request.body_json()["client_metadata"]["x-openai-subagent"] == "guardian")
        .map(|request| {
            let text = request.message_input_texts("user").join("\n");
            let (_, action) = text
                .rsplit_once("Planned action JSON:\n")
                .context("planned action")?;
            let (action, _) = action
                .split_once("\n>>> APPROVAL REQUEST END")
                .context("end of planned action")?;
            Ok(serde_json::from_str::<Value>(action)?)
        })
        .collect::<Result<Vec<_>>>()?;
    let action = json!({
        "tool": "exec_command", "command": ["/bin/zsh", "-c", "touch marker"],
        "environment_id": codex_exec_server::REMOTE_ENVIRONMENT_ID,
        "cwd": test.config.cwd.to_string_lossy(), "tty": false,
        "sandbox_permissions": "use_default",
    });
    let mut retry = action.clone();
    retry["sandbox_permissions"] = json!("require_escalated");
    assert_eq!(actions, vec![action, retry]);
    Ok(())
}

#[test_case(Retry::Decline; "decline_escalation_after_session_approval")]
#[test_case(Retry::InterruptLaunch(Arc::default()); "stop_during_launch")]
#[test_case(Retry::LaunchFailure; "failed_launch")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandbox_retry_after_user_approval(outcome: Retry) -> Result<()> {
    let server = start_mock_server().await;
    let (url, stop, executor) = deny_first_launch(outcome.clone()).await?;
    mount_sse_once(&server, sandbox_command()).await;
    let test = test_codex()
        .with_exec_server_url(url)
        .with_config(configure_sandbox_retry)
        .build(&server)
        .await?;
    test.start_text_turn("Run the command.").await?;

    let prompt = async || {
        wait_for_event_match(&test.codex, |event| match event {
            EventMsg::ExecApprovalRequest(request) => Some(request.clone()),
            _ => None,
        })
        .await
    };
    let first = prompt().await;
    let reply = async |id, decision| {
        test.codex
            .submit(Op::ExecApproval {
                id,
                turn_id: Some(first.turn_id.clone()),
                decision,
            })
            .await
    };
    reply(
        first.effective_approval_id(),
        ReviewDecision::ApprovedForSession,
    )
    .await?;
    let retry = prompt().await;
    assert_eq!(retry.call_id, first.call_id);
    assert_ne!(retry.effective_approval_id(), first.effective_approval_id());
    let interrupted = matches!(outcome, Retry::InterruptLaunch(_));
    if !interrupted {
        mount_sse_once(&server, sse(vec![ev_completed("done")])).await;
    }
    let expected_starts = if matches!(outcome, Retry::Decline) {
        // A late reply to the first prompt cannot approve the retry.
        reply(first.effective_approval_id(), ReviewDecision::Approved).await?;
        reply(
            retry.effective_approval_id(),
            ReviewDecision::denied("stay sandboxed"),
        )
        .await?;
        1
    } else {
        reply(retry.effective_approval_id(), ReviewDecision::Approved).await?;
        if let Retry::InterruptLaunch(started) = outcome {
            tokio::time::timeout(STARTUP_TIMEOUT, started.notified()).await?;
            test.codex.submit(Op::Interrupt).await?;
        }
        2
    };
    // Like any other command, the result can reach history after TurnAborted.
    let mut ended = false;
    let mut results = Vec::new();
    wait_for_event(&test.codex, |event| {
        match event {
            EventMsg::ItemCompleted(ItemCompletedEvent {
                item: TurnItem::CommandExecution(item),
                ..
            }) => {
                assert_eq!(item.id, first.call_id);
                results.push((item.status, item.exit_code, item.aggregated_output.clone()));
            }
            EventMsg::TurnAborted(_) | EventMsg::TurnComplete(_) => {
                assert_eq!(matches!(event, EventMsg::TurnAborted(_)), interrupted);
                ended = true;
            }
            _ => {}
        }
        ended && !results.is_empty()
    })
    .await;
    stop.send(()).expect("executor still serving");
    assert_eq!(executor.await?, expected_starts);
    assert_eq!(
        results,
        [(
            CommandExecutionStatus::Failed,
            Some(1),
            Some("Command denied by sandbox".to_string()),
        )]
    );
    Ok(())
}

#[cfg(not(target_os = "windows"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_hook_reviews_the_escalated_action() -> Result<()> {
    let server = start_mock_server().await;
    let (url, stop, executor) = deny_first_launch(Retry::Approve).await?;
    let _responses = mount_sse_sequence(
        &server,
        vec![sandbox_command(), sse(vec![ev_completed("done")])],
    )
    .await;
    let test = test_codex()
        .with_exec_server_url(url)
        .with_pre_build_hook(|home| {
            super::super::hooks::install_allow_permission_request_hook(home).expect("allow hook");
        })
        .with_config(|config| {
            configure_sandbox_retry(config);
            core_test_support::hooks::trust_discovered_hooks(config);
        })
        .build(&server)
        .await?;
    test.submit_text_turn("Run the command.").await?;
    stop.send(()).expect("executor still serving");
    let starts = executor.await?;
    let inputs = super::super::hooks::read_permission_request_hook_inputs(test.codex_home_path())?;
    assert_eq!(
        inputs
            .iter()
            .map(|input| &input["tool_input"])
            .collect::<Vec<_>>(),
        vec![
            &json!({"command":"touch marker"}),
            &json!({"command":"touch marker", "sandbox_permissions":"require_escalated"}),
        ]
    );
    assert_eq!(starts, 2);
    Ok(())
}
