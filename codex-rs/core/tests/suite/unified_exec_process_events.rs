use anyhow::Context;
use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_config::test_support::CloudConfigBundleFixture;
use codex_core::TurnInputRequest;
use codex_exec_server::ExecParams;
use codex_features::Feature;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Settings;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::ResponseItem;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::FileSystemSandboxPolicyContext;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::permissions::ReadDenyMatcher;
use codex_protocol::permissions::project_roots_glob_pattern;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandStatus;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnEnvironmentRequest;
use codex_protocol::protocol::TurnEnvironmentRequests;
use codex_protocol::user_input::UserInput;
use codex_utils_path_uri::PathUri;
use core_test_support::managed_network_requirements_loader;
use core_test_support::responses::ev_apply_patch_custom_tool_call;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::startup::STARTUP_TIMEOUT;
use core_test_support::startup::expect_startup;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::turn_permission_fields;
use futures::SinkExt;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::fs;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use test_case::test_case;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

const CALL_ID: &str = "pushed-remote-process-events";
const POLL_CALL_ID: &str = "poll-remote-process-events";
const DRAIN_POLL_CALL_ID: &str = "poll-during-remote-drain";
const DENIED_OUTPUT: &str = "private command output\nread-only file system";
const COMPLETE_OUTPUT: &str = "pushed remote output\n";
const RECOVERED_OUTPUT: &str = "recovered missing output\n";
const RETAINED_OUTPUT: &str = "retained output\n";
const REPLAY_OUTPUT_EVENT_COUNT: u64 = 1024;
const REPLAY_RETAINED_OUTPUT_SEQ: u64 = 800;

#[derive(Debug, Clone, Copy)]
#[cfg_attr(windows, allow(dead_code))]
enum PushedExecScenario {
    Complete,
    CredentialMasking,
    CredentialMaskingCustomProvidersUnsupported,
    CredentialMaskingUnsupportedShell,
    CredentialMaskingUnsupported,
    OutputAfterExit,
    OutputAfterRecoveredExit,
    OutputOpenAtDeadline,
    OutputOpenAtFinalPoll,
    OutputOpenWhenCancelled,
    OutputOpenWhenResumableCancelled,
    OutputOpenWhenTerminated,
    OutputOpenWhenTerminatedBeforeYield,
    CodexPath,
    CodexPathDefaultFeature,
    CodexPathDisabledFeature,
    CodexPathWithExplicitOverride,
    UnusableCodexPath,
    DirectDenied { output_closed: bool },
    DenyWin,
    DenyWinUnchanged,
    DenyOldLinux,
    DenyOldLinuxWithRoot(FileSystemAccessMode),
    DenyLinux,
    SavedRuleWithSlashTmp(SavedRuleExecutor),
    ElevatedPowerShell,
    RejectedLongWindowsDangerousCommand,
    SandboxedInterceptedPatch,
    SandboxedDirectPatch,
    SandboxedDirectPatchDenied,
    SandboxedDirectPatchRetry,
    UnsandboxedInterceptedPatch,
    FullDiskInterceptedPatch,
    LegacyExit,
    ReplayGap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SavedRuleExecutor {
    OldWindows,
    OldLinux,
    Linux,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagedNetworkScenario {
    None,
    Enabled { policy_callbacks: bool },
    Disabled,
}

#[derive(Debug)]
struct PushedExecServerResult {
    process_read_requests: usize,
    process_start: Value,
}

async fn read_exec_server_json(
    websocket: &mut WebSocketStream<TcpStream>,
    wait: Duration,
) -> Value {
    loop {
        match timeout(wait, websocket.next())
            .await
            .expect("websocket read should not time out")
            .expect("websocket should stay open")
            .expect("websocket frame should read")
        {
            Message::Text(text) => {
                return serde_json::from_str(text.as_ref()).expect("valid JSON-RPC message");
            }
            Message::Binary(bytes) => {
                return serde_json::from_slice(bytes.as_ref()).expect("valid JSON-RPC message");
            }
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("expected JSON-RPC message, got {other:?}"),
        }
    }
}

async fn send_exec_server_json(websocket: &mut WebSocketStream<TcpStream>, message: Value) {
    websocket
        .send(Message::Text(message.to_string().into()))
        .await
        .expect("exec-server message should send");
}

async fn accept_initialized_exec_server(listener: TcpListener) -> WebSocketStream<TcpStream> {
    let (stream, _) = listener.accept().await.expect("connection");
    let mut websocket = accept_async(stream).await.expect("websocket handshake");

    let initialize = read_exec_server_json(&mut websocket, Duration::from_secs(/*secs*/ 5)).await;
    assert_eq!(initialize["method"], "initialize");
    send_exec_server_json(
        &mut websocket,
        json!({
            "id": initialize["id"],
            "result": { "sessionId": "test-session" }
        }),
    )
    .await;
    let initialized = read_exec_server_json(&mut websocket, Duration::from_secs(/*secs*/ 5)).await;
    assert_eq!(initialized["method"], "initialized");

    websocket
}

async fn send_environment_info(
    websocket: &mut WebSocketStream<TcpStream>,
    scenario: PushedExecScenario,
) {
    let info = read_exec_server_json(websocket, STARTUP_TIMEOUT).await;
    assert_eq!(info["method"], "environment/info");
    respond_environment_info(websocket, &info["id"], scenario).await;
}

async fn respond_environment_info(
    websocket: &mut WebSocketStream<TcpStream>,
    id: &Value,
    scenario: PushedExecScenario,
) {
    let shell = if matches!(
        scenario,
        PushedExecScenario::SavedRuleWithSlashTmp(SavedRuleExecutor::OldWindows)
    ) {
        json!({ "name": "bash", "path": "C:/Program Files/Git/bin/bash.exe" })
    } else if matches!(
        scenario,
        PushedExecScenario::SavedRuleWithSlashTmp(SavedRuleExecutor::OldLinux)
    ) {
        json!({ "name": "zsh", "path": "//usr/bin/zsh" })
    } else if matches!(
        scenario,
        PushedExecScenario::DenyWin
            | PushedExecScenario::DenyWinUnchanged
            | PushedExecScenario::ElevatedPowerShell
            | PushedExecScenario::RejectedLongWindowsDangerousCommand
    ) {
        json!({ "name": "powershell", "path": "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe" })
    } else if matches!(
        scenario,
        PushedExecScenario::CredentialMaskingUnsupportedShell
    ) {
        json!({ "name": "sh", "path": "/bin/sh" })
    } else if matches!(
        scenario,
        PushedExecScenario::CredentialMasking
            | PushedExecScenario::CredentialMaskingCustomProvidersUnsupported
            | PushedExecScenario::CredentialMaskingUnsupported
    ) {
        json!({ "name": "bash", "path": "/bin/bash" })
    } else {
        json!({ "name": "zsh", "path": "/bin/zsh" })
    };
    let platform_os = match scenario {
        PushedExecScenario::SavedRuleWithSlashTmp(
            SavedRuleExecutor::OldWindows | SavedRuleExecutor::OldLinux,
        ) => None,
        PushedExecScenario::SavedRuleWithSlashTmp(SavedRuleExecutor::Windows) => Some("windows"),
        PushedExecScenario::SavedRuleWithSlashTmp(_) => Some("linux"),
        PushedExecScenario::DenyWin
        | PushedExecScenario::DenyWinUnchanged
        | PushedExecScenario::RejectedLongWindowsDangerousCommand => Some("windows"),
        PushedExecScenario::DenyOldLinux
        | PushedExecScenario::DenyOldLinuxWithRoot(_)
        | PushedExecScenario::DenyLinux
        | PushedExecScenario::CredentialMasking
        | PushedExecScenario::CredentialMaskingCustomProvidersUnsupported
        | PushedExecScenario::CredentialMaskingUnsupportedShell
        | PushedExecScenario::CredentialMaskingUnsupported => Some("linux"),
        _ => None,
    };
    let mut capabilities = json!({ "networkProxyLaunch": true });
    if matches!(
        scenario,
        PushedExecScenario::CredentialMasking
            | PushedExecScenario::CredentialMaskingCustomProvidersUnsupported
            | PushedExecScenario::CredentialMaskingUnsupportedShell
    ) {
        capabilities["credentialMasking"] = json!(true);
    }
    if matches!(
        scenario,
        PushedExecScenario::DenyOldLinuxWithRoot(_) | PushedExecScenario::DenyLinux
    ) {
        capabilities["linuxRootWritePreservesDevices"] = json!(true);
    }
    if matches!(
        scenario,
        PushedExecScenario::DenyLinux
            | PushedExecScenario::SavedRuleWithSlashTmp(SavedRuleExecutor::Linux)
    ) {
        capabilities["linuxApprovedRootWritePreservesRestrictions"] = json!(true);
    }
    let mut response = json!({
        "id": id,
        "result": {
            "shell": shell,
            "platformOs": platform_os,
            "capabilities": capabilities,
        }
    });
    if matches!(
        scenario,
        PushedExecScenario::CodexPath
            | PushedExecScenario::CodexPathDefaultFeature
            | PushedExecScenario::CodexPathDisabledFeature
            | PushedExecScenario::CodexPathWithExplicitOverride
    ) {
        response["result"]["prependPathDirs"] = json!([
            "file:///executor/codex-path",
            "file:///executor/extra-tools",
        ]);
    } else if matches!(scenario, PushedExecScenario::UnusableCodexPath) {
        response["result"]["prependPathDirs"] = json!(["file:///executor/codex%3Apath"]);
    }
    send_exec_server_json(websocket, response).await;
}

async fn serve_exec_with_pushed_events(
    listener: TcpListener,
    scenario: PushedExecScenario,
    process_start_ms: Arc<OnceLock<i64>>,
    windows_backend: Option<&'static str>,
    output_ready: Arc<tokio::sync::Notify>,
    drain_read_ready: Arc<tokio::sync::Notify>,
) -> PushedExecServerResult {
    let unrestricted_patch = matches!(
        scenario,
        PushedExecScenario::UnsandboxedInterceptedPatch
            | PushedExecScenario::FullDiskInterceptedPatch
    );
    let mut websocket = accept_initialized_exec_server(listener).await;
    send_environment_info(&mut websocket, scenario).await;

    let process_start = loop {
        // The runtime may still be finishing local setup before its first tool call.
        let request = read_exec_server_json(&mut websocket, STARTUP_TIMEOUT).await;
        match request["method"].as_str() {
            Some("process/start") => {
                process_start_ms
                    .set(chrono::Utc::now().timestamp_millis())
                    .expect("first process/start");
                break request;
            }
            Some("environment/info") => {
                respond_environment_info(&mut websocket, &request["id"], scenario).await;
            }
            Some("fs/getMetadata") if request["params"]["path"] == "file:///C:/workspace" => {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "result": {
                            "isDirectory": true, "isFile": false, "isSymlink": false,
                            "size": 0, "createdAtMs": 0, "modifiedAtMs": 0,
                        }
                    }),
                )
                .await;
            }
            Some("fs/getMetadata") => {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "error": { "code": -32004, "message": "not found" }
                    }),
                )
                .await;
            }
            Some("fs/readFile")
                if matches!(
                    scenario,
                    PushedExecScenario::SandboxedInterceptedPatch
                        | PushedExecScenario::SandboxedDirectPatch
                        | PushedExecScenario::SandboxedDirectPatchDenied
                        | PushedExecScenario::SandboxedDirectPatchRetry
                ) =>
            {
                if !request["params"]["sandbox"].is_null() {
                    assert_eq!(request["params"]["sandbox"]["cwd"], "file:///C:/workspace");
                    assert_eq!(
                        request["params"]["sandbox"]["workspaceRoots"],
                        json!(["file:///C:/workspace", "file:///D:/other-workspace"])
                    );
                    assert_eq!(
                        request["params"]["sandbox"]["windowsSandboxLevel"],
                        "restricted-token"
                    );
                }
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "result": { "dataBase64": BASE64_STANDARD.encode("old\n") }
                    }),
                )
                .await;
            }
            Some("fs/readFile") if unrestricted_patch => {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "error": { "code": -32004, "message": "not found" }
                    }),
                )
                .await;
            }
            Some("fs/writeFile")
                if matches!(
                    scenario,
                    PushedExecScenario::SandboxedDirectPatchDenied
                        | PushedExecScenario::SandboxedDirectPatchRetry
                ) && !request["params"]["sandbox"].is_null() =>
            {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "error": { "code": -32600, "message": "Access is denied. (os error 5)" }
                    }),
                )
                .await;
                if matches!(scenario, PushedExecScenario::SandboxedDirectPatchDenied) {
                    return PushedExecServerResult {
                        process_read_requests: 0,
                        process_start: request,
                    };
                }
            }
            Some("fs/writeFile")
                if matches!(
                    scenario,
                    PushedExecScenario::SandboxedInterceptedPatch
                        | PushedExecScenario::SandboxedDirectPatch
                        | PushedExecScenario::SandboxedDirectPatchRetry
                        | PushedExecScenario::UnsandboxedInterceptedPatch
                        | PushedExecScenario::FullDiskInterceptedPatch
                ) =>
            {
                send_exec_server_json(&mut websocket, json!({ "id": request["id"], "result": {} }))
                    .await;
                return PushedExecServerResult {
                    process_read_requests: 0,
                    process_start: request,
                };
            }
            Some("fs/canonicalize") => {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "result": { "path": request["params"]["path"] }
                    }),
                )
                .await;
            }
            Some("fs/walk") => {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "result": { "entries": [], "errors": [], "truncated": false }
                    }),
                )
                .await;
            }
            method => panic!("unexpected exec-server request before process/start: {method:?}"),
        }
    };
    let process_id = process_start["params"]["processId"]
        .as_str()
        .expect("process/start should include processId")
        .to_string();

    let replay_output = |seq| -> &'static [u8] {
        match seq {
            1 => RECOVERED_OUTPUT.as_bytes(),
            REPLAY_RETAINED_OUTPUT_SEQ => RETAINED_OUTPUT.as_bytes(),
            _ => b"x",
        }
    };
    let replay_stream = |seq| if seq == 1 { "stderr" } else { "stdout" };
    if matches!(scenario, PushedExecScenario::ReplayGap) {
        // The process replay log retains 256 events. This burst is much larger
        // than both that log and the JSON-RPC event queue, so the reader must
        // apply enough notifications to evict seq 1 before it can read the
        // start response. The total output stays well below the server's 1 MiB
        // retained-output limit, making the subsequent read genuinely able to
        // recover every missing chunk.
        for seq in 1..=REPLAY_OUTPUT_EVENT_COUNT {
            send_exec_server_json(
                &mut websocket,
                json!({
                    "method": "process/output",
                    "params": {
                        "processId": &process_id,
                        "seq": seq,
                        "stream": replay_stream(seq),
                        "chunk": BASE64_STANDARD.encode(replay_output(seq)),
                    }
                }),
            )
            .await;
        }
        send_exec_server_json(
            &mut websocket,
            json!({
                "method": "process/exited",
                "params": {
                    "processId": &process_id,
                    "seq": REPLAY_OUTPUT_EVENT_COUNT + 1,
                    "exitCode": 0,
                    "sandboxDenied": false,
                }
            }),
        )
        .await;
    }

    let mut result = json!({ "processId": &process_id });
    if let Some(backend) = windows_backend {
        result["sandboxType"] = json!(backend);
        // A post-launch timestamp must be distinguishable even on fast loopback.
        let received_at_ms = *process_start_ms.get().expect("process/start");
        timeout(STARTUP_TIMEOUT, async {
            while chrono::Utc::now().timestamp_millis() <= received_at_ms {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("clock should advance before the launch response");
    }
    send_exec_server_json(
        &mut websocket,
        json!({
            "id": process_start["id"],
            "result": result
        }),
    )
    .await;

    let output_stays_open = matches!(
        scenario,
        PushedExecScenario::OutputOpenAtDeadline
            | PushedExecScenario::OutputOpenAtFinalPoll
            | PushedExecScenario::OutputOpenWhenCancelled
            | PushedExecScenario::OutputOpenWhenResumableCancelled
            | PushedExecScenario::OutputOpenWhenTerminated
            | PushedExecScenario::OutputOpenWhenTerminatedBeforeYield
    );
    if output_stays_open || matches!(scenario, PushedExecScenario::OutputAfterExit) {
        output_ready.notified().await;
    }
    let mut process_read_requests = 0;
    match scenario {
        PushedExecScenario::OutputAfterExit
        | PushedExecScenario::OutputAfterRecoveredExit
        | PushedExecScenario::OutputOpenAtDeadline
        | PushedExecScenario::OutputOpenAtFinalPoll
        | PushedExecScenario::OutputOpenWhenCancelled
        | PushedExecScenario::OutputOpenWhenResumableCancelled
        | PushedExecScenario::OutputOpenWhenTerminated
        | PushedExecScenario::OutputOpenWhenTerminatedBeforeYield => {
            send_exec_server_json(
                &mut websocket,
                json!({
                    "method": "process/output",
                    "params": {
                        "processId": &process_id,
                        "seq": 1,
                        "stream": "stdout",
                        "chunk": BASE64_STANDARD.encode("pushed "),
                    }
                }),
            )
            .await;
            let mut exit = json!({
                "method": "process/exited",
                "params": {
                    "processId": &process_id,
                    "seq": 2,
                    "exitCode": 0,
                }
            });
            if !matches!(scenario, PushedExecScenario::OutputAfterRecoveredExit) {
                exit["params"]["sandboxDenied"] = json!(false);
            }
            send_exec_server_json(&mut websocket, exit).await;
            if matches!(scenario, PushedExecScenario::OutputAfterRecoveredExit) {
                let read = read_exec_server_json(&mut websocket, STARTUP_TIMEOUT).await;
                assert_eq!(read["method"], "process/read");
                process_read_requests += 1;
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": read["id"],
                        "result": {
                            "chunks": [],
                            "nextSeq": 3,
                            "exited": true,
                            "exitCode": 0,
                            "closed": false,
                            "failure": null,
                            "sandboxDenied": false,
                        }
                    }),
                )
                .await;
            }
            if matches!(scenario, PushedExecScenario::OutputAfterExit) {
                // Keep the tail in transit until the initial collection yields.
                output_ready.notified().await;
            }
            // Model foreground output delayed in transit beyond the local post-exit grace.
            // An active final poll must also outlive the five-second background drain.
            tokio::time::sleep(
                if matches!(scenario, PushedExecScenario::OutputOpenAtFinalPoll) {
                    Duration::from_secs(6)
                } else {
                    Duration::from_millis(250)
                },
            )
            .await;
            if !matches!(scenario, PushedExecScenario::OutputOpenAtDeadline) {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "method": "process/output",
                        "params": {
                            "processId": &process_id,
                            "seq": 3,
                            "stream": "stdout",
                            "chunk": BASE64_STANDARD.encode("remote output\n"),
                        }
                    }),
                )
                .await;
            }
            if !output_stays_open || matches!(scenario, PushedExecScenario::OutputOpenAtFinalPoll) {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "method": "process/closed",
                        "params": { "processId": &process_id, "seq": 4 }
                    }),
                )
                .await;
            }
        }
        PushedExecScenario::Complete
        | PushedExecScenario::CredentialMasking
        | PushedExecScenario::CredentialMaskingCustomProvidersUnsupported
        | PushedExecScenario::CredentialMaskingUnsupportedShell
        | PushedExecScenario::CredentialMaskingUnsupported
        | PushedExecScenario::DenyWin
        | PushedExecScenario::DenyWinUnchanged
        | PushedExecScenario::DenyOldLinux
        | PushedExecScenario::DenyOldLinuxWithRoot(_)
        | PushedExecScenario::DenyLinux
        | PushedExecScenario::SavedRuleWithSlashTmp(_)
        | PushedExecScenario::CodexPath
        | PushedExecScenario::CodexPathDefaultFeature
        | PushedExecScenario::CodexPathDisabledFeature
        | PushedExecScenario::CodexPathWithExplicitOverride
        | PushedExecScenario::UnusableCodexPath
        | PushedExecScenario::ElevatedPowerShell => {
            let encoded_output = BASE64_STANDARD.encode(COMPLETE_OUTPUT);
            for message in [
                json!({
                    "method": "process/output",
                    "params": {
                        "processId": &process_id,
                        "seq": 1,
                        "stream": "stdout",
                        "chunk": encoded_output,
                    }
                }),
                json!({
                    "method": "process/exited",
                    "params": {
                        "processId": &process_id,
                        "seq": 2,
                        "exitCode": 0,
                        "sandboxDenied": false,
                    }
                }),
                json!({
                    "method": "process/closed",
                    "params": { "processId": &process_id, "seq": 3 }
                }),
            ] {
                send_exec_server_json(&mut websocket, message).await;
            }
        }
        PushedExecScenario::RejectedLongWindowsDangerousCommand => {
            panic!("dangerous command must not reach the executor")
        }
        PushedExecScenario::DirectDenied { output_closed } => {
            send_exec_server_json(
                &mut websocket,
                json!({"method": "process/output", "params": {
                    "processId": &process_id, "seq": 1, "stream": "stderr",
                    "chunk": BASE64_STANDARD.encode(DENIED_OUTPUT),
                }}),
            )
            .await;
            send_exec_server_json(
                &mut websocket,
                json!({
                    "method": "process/exited",
                    "params": {
                        "processId": &process_id,
                        "seq": 2,
                        "exitCode": if output_closed { 0 } else { 1 },
                        "sandboxDenied": true,
                    }
                }),
            )
            .await;
            if output_closed {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "method": "process/closed",
                        "params": { "processId": &process_id, "seq": 3 }
                    }),
                )
                .await;
            }
        }
        PushedExecScenario::SandboxedInterceptedPatch
        | PushedExecScenario::SandboxedDirectPatch
        | PushedExecScenario::SandboxedDirectPatchDenied
        | PushedExecScenario::SandboxedDirectPatchRetry => {
            panic!("cross-platform sandboxed patches must use the remote filesystem")
        }
        PushedExecScenario::UnsandboxedInterceptedPatch
        | PushedExecScenario::FullDiskInterceptedPatch => {
            panic!("unsandboxed intercepted patches must write through the remote filesystem")
        }
        PushedExecScenario::LegacyExit => {
            send_exec_server_json(
                &mut websocket,
                json!({
                    "method": "process/exited",
                    "params": {
                        "processId": &process_id,
                        "seq": 1,
                        "exitCode": 1,
                    }
                }),
            )
            .await;
        }
        PushedExecScenario::ReplayGap => {}
    }

    let mut pending_drain_response = None;
    loop {
        let wait = if output_stays_open {
            STARTUP_TIMEOUT
        } else {
            Duration::from_secs(/*secs*/ 5)
        };
        let request = tokio::select! {
            request = read_exec_server_json(&mut websocket, wait) => request,
            _ = output_ready.notified(), if pending_drain_response.is_some() => {
                send_exec_server_json(
                    &mut websocket,
                    pending_drain_response.take().expect("pending final read"),
                ).await;
                continue;
            }
        };
        match request["method"].as_str() {
            Some("fs/getMetadata") => {
                // Starting the polling turn still needs filesystem metadata while the read waits.
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "error": { "code": -32004, "message": "not found" }
                    }),
                )
                .await;
            }
            Some("process/read") => {
                process_read_requests += 1;
                let result = match scenario {
                    PushedExecScenario::OutputOpenAtDeadline => {
                        assert_eq!(request["params"]["afterSeq"], 2);
                        // Hold the final read until a later poll yields its buffered output.
                        // The tail remains recoverable even after that poll's deadline.
                        drain_read_ready.notify_one();
                        json!({
                            "chunks": [{
                                "seq": 3,
                                "stream": "stdout",
                                "chunk": BASE64_STANDARD.encode("remote output\n"),
                            }],
                            "nextSeq": 4,
                            "exited": true,
                            "exitCode": 0,
                            "closed": false,
                            "failure": null,
                            "sandboxDenied": false,
                        })
                    }
                    PushedExecScenario::OutputOpenWhenResumableCancelled => json!({
                        "chunks": [],
                        "nextSeq": 4,
                        "exited": true,
                        "exitCode": 0,
                        "closed": false,
                        "failure": null,
                        "sandboxDenied": false,
                    }),
                    PushedExecScenario::OutputAfterExit
                    | PushedExecScenario::OutputAfterRecoveredExit
                    | PushedExecScenario::OutputOpenAtFinalPoll
                    | PushedExecScenario::OutputOpenWhenCancelled
                    | PushedExecScenario::OutputOpenWhenTerminated
                    | PushedExecScenario::OutputOpenWhenTerminatedBeforeYield => {
                        panic!("unexpected read after the delayed-output sequence")
                    }
                    PushedExecScenario::Complete
                    | PushedExecScenario::CredentialMasking
                    | PushedExecScenario::CredentialMaskingCustomProvidersUnsupported
                    | PushedExecScenario::CredentialMaskingUnsupportedShell
                    | PushedExecScenario::CredentialMaskingUnsupported
                    | PushedExecScenario::CodexPath
                    | PushedExecScenario::CodexPathDefaultFeature
                    | PushedExecScenario::CodexPathDisabledFeature
                    | PushedExecScenario::CodexPathWithExplicitOverride
                    | PushedExecScenario::UnusableCodexPath => json!({
                        "chunks": [{
                            "seq": 1,
                            "stream": "stdout",
                            "chunk": BASE64_STANDARD.encode(COMPLETE_OUTPUT),
                        }],
                        "nextSeq": 4,
                        "exited": true,
                        "exitCode": 0,
                        "closed": true,
                        "failure": null,
                        "sandboxDenied": false,
                    }),
                    PushedExecScenario::DirectDenied { output_closed } => json!({
                        "chunks": [],
                        "nextSeq": if output_closed { 4 } else { 3 },
                        "exited": true,
                        "exitCode": if output_closed { 0 } else { 1 },
                        "closed": output_closed,
                        "failure": null,
                        "sandboxDenied": true,
                    }),
                    PushedExecScenario::DenyWin
                    | PushedExecScenario::DenyWinUnchanged
                    | PushedExecScenario::DenyOldLinux
                    | PushedExecScenario::DenyOldLinuxWithRoot(_)
                    | PushedExecScenario::DenyLinux
                    | PushedExecScenario::SavedRuleWithSlashTmp(_)
                    | PushedExecScenario::ElevatedPowerShell => {
                        panic!("completed remote PowerShell must not read a remote process")
                    }
                    PushedExecScenario::RejectedLongWindowsDangerousCommand => {
                        panic!("dangerous command must not read a remote process")
                    }
                    PushedExecScenario::SandboxedInterceptedPatch
                    | PushedExecScenario::SandboxedDirectPatch
                    | PushedExecScenario::SandboxedDirectPatchDenied
                    | PushedExecScenario::SandboxedDirectPatchRetry => {
                        panic!("cross-platform sandboxed patches must not read a remote process")
                    }
                    PushedExecScenario::UnsandboxedInterceptedPatch
                    | PushedExecScenario::FullDiskInterceptedPatch => {
                        panic!("unsandboxed intercepted patches must not read a remote process")
                    }
                    PushedExecScenario::LegacyExit => json!({
                        "chunks": [],
                        "nextSeq": 3,
                        "exited": true,
                        "exitCode": 1,
                        "closed": true,
                        "failure": null,
                        "sandboxDenied": true,
                    }),
                    PushedExecScenario::ReplayGap => {
                        let chunks = (1..=REPLAY_OUTPUT_EVENT_COUNT)
                            .map(|seq| {
                                json!({
                                    "seq": seq,
                                    "stream": replay_stream(seq),
                                    "chunk": BASE64_STANDARD.encode(replay_output(seq)),
                                })
                            })
                            .collect::<Vec<_>>();
                        json!({
                            "chunks": chunks,
                            "nextSeq": REPLAY_OUTPUT_EVENT_COUNT + 2,
                            "exited": true,
                            "exitCode": 0,
                            "closed": false,
                            "failure": null,
                            "sandboxDenied": false,
                        })
                    }
                };
                let response = json!({ "id": request["id"], "result": result });
                if matches!(scenario, PushedExecScenario::OutputOpenAtDeadline) {
                    pending_drain_response = Some(response);
                } else {
                    send_exec_server_json(&mut websocket, response).await;
                }
                if matches!(scenario, PushedExecScenario::ReplayGap) && process_read_requests == 1 {
                    send_exec_server_json(
                        &mut websocket,
                        json!({
                            "method": "process/closed",
                            "params": {
                                "processId": &process_id,
                                "seq": REPLAY_OUTPUT_EVENT_COUNT + 2,
                            }
                        }),
                    )
                    .await;
                }
            }
            Some("process/terminate") => {
                send_exec_server_json(
                    &mut websocket,
                    json!({
                        "id": request["id"],
                        "result": { "running": false }
                    }),
                )
                .await;
                return PushedExecServerResult {
                    process_read_requests,
                    process_start,
                };
            }
            method => panic!("unexpected exec-server request: {method:?}"),
        }
    }
}

#[test_case(PushedExecScenario::Complete, ManagedNetworkScenario::None, false ; "complete_event_stream")]
#[test_case(PushedExecScenario::OutputAfterExit, ManagedNetworkScenario::None, false ; "output_after_exit")]
#[test_case(PushedExecScenario::OutputAfterRecoveredExit, ManagedNetworkScenario::None, false ; "output_after_recovered_exit")]
#[test_case(PushedExecScenario::OutputOpenAtDeadline, ManagedNetworkScenario::None, /*foreign_cwd*/ false ; "output_open_at_deadline")]
#[test_case(PushedExecScenario::OutputOpenAtFinalPoll, ManagedNetworkScenario::None, /*foreign_cwd*/ false ; "output_open_at_final_poll")]
#[test_case(PushedExecScenario::OutputOpenWhenCancelled, ManagedNetworkScenario::None, /*foreign_cwd*/ false ; "output_open_when_cancelled")]
#[test_case(PushedExecScenario::OutputOpenWhenResumableCancelled, ManagedNetworkScenario::None, /*foreign_cwd*/ false ; "output_open_when_resumable_cancelled")]
#[test_case(PushedExecScenario::OutputOpenWhenTerminated, ManagedNetworkScenario::None, /*foreign_cwd*/ false ; "output_open_when_terminated")]
#[test_case(PushedExecScenario::OutputOpenWhenTerminatedBeforeYield, ManagedNetworkScenario::None, /*foreign_cwd*/ false ; "output_open_when_terminated_before_yield")]
#[test_case(PushedExecScenario::CodexPath, ManagedNetworkScenario::None, false ; "codex_path_is_exported_before_nested_command")]
#[test_case(PushedExecScenario::CodexPathDefaultFeature, ManagedNetworkScenario::None, false ; "codex_path_is_not_exported_by_default")]
#[test_case(PushedExecScenario::CodexPathDisabledFeature, ManagedNetworkScenario::None, false ; "disabled_codex_path_preserves_original_login_command")]
#[test_case(PushedExecScenario::CodexPathWithExplicitOverride, ManagedNetworkScenario::None, false ; "explicit_path_override_preserves_original_login_command")]
#[test_case(PushedExecScenario::UnusableCodexPath, ManagedNetworkScenario::None, false ; "unusable_codex_path_preserves_requested_login_shell")]
#[test_case(PushedExecScenario::DirectDenied { output_closed: false }, ManagedNetworkScenario::None, false ; "direct_sandbox_denial")]
#[test_case(PushedExecScenario::DirectDenied { output_closed: true }, ManagedNetworkScenario::None, false ; "direct_sandbox_denial_with_closed_output")]
#[test_case(PushedExecScenario::LegacyExit, ManagedNetworkScenario::None, false ; "legacy_exit_metadata")]
#[test_case(PushedExecScenario::ReplayGap, ManagedNetworkScenario::None, false ; "truncated_event_replay")]
#[test_case(PushedExecScenario::Complete, ManagedNetworkScenario::Enabled { policy_callbacks: true }, false ; "managed_network_uses_executor_proxy_launch")]
#[test_case(PushedExecScenario::CredentialMasking, ManagedNetworkScenario::Enabled { policy_callbacks: true }, false ; "credential_masking_launches_on_supported_executor")]
#[test_case(PushedExecScenario::CredentialMaskingCustomProvidersUnsupported, ManagedNetworkScenario::Enabled { policy_callbacks: true }, false ; "configured_credential_provider_warns_and_runs_on_old_executor")]
#[test_case(PushedExecScenario::CredentialMaskingUnsupported, ManagedNetworkScenario::Enabled { policy_callbacks: true }, false ; "credential_masking_warns_and_runs_unsupported_executor")]
#[test_case(PushedExecScenario::CredentialMaskingUnsupportedShell, ManagedNetworkScenario::Enabled { policy_callbacks: true }, false ; "credential_masking_warns_and_runs_unsupported_shell")]
#[test_case(PushedExecScenario::Complete, ManagedNetworkScenario::Enabled { policy_callbacks: false }, false ; "strict_managed_allowlist_omits_policy_callbacks")]
#[test_case(PushedExecScenario::Complete, ManagedNetworkScenario::Disabled, false ; "disabled_managed_network_omits_executor_proxy_launch")]
#[cfg_attr(not(windows), test_case(PushedExecScenario::Complete, ManagedNetworkScenario::Enabled { policy_callbacks: true }, true ; "foreign_windows_managed_network_preserves_approval_registration"))]
#[cfg_attr(not(windows), test_case(PushedExecScenario::Complete, ManagedNetworkScenario::None, true ; "foreign_windows_workspace_sandbox"))]
#[test_case(PushedExecScenario::DenyWin, ManagedNetworkScenario::None, true ; "old_windows_deny_read_allows_approved_escalation")]
#[test_case(PushedExecScenario::DenyWinUnchanged, ManagedNetworkScenario::None, true ; "old_windows_deny_read_keeps_unmaterializable_policy_unchanged")]
#[cfg_attr(not(windows), test_case(PushedExecScenario::DenyOldLinux, ManagedNetworkScenario::None, false ; "old_linux_deny_read_rejects_approved_escalation"))]
#[cfg_attr(not(windows), test_case(PushedExecScenario::DenyOldLinuxWithRoot(FileSystemAccessMode::Deny), ManagedNetworkScenario::None, false ; "old_linux_deny_read_keeps_root_deny_unchanged"))]
#[cfg_attr(not(windows), test_case(PushedExecScenario::DenyOldLinuxWithRoot(FileSystemAccessMode::Write), ManagedNetworkScenario::None, false ; "device_only_linux_deny_read_rejects_unchanged_writable_root_metadata"))]
#[cfg_attr(not(windows), test_case(PushedExecScenario::DenyLinux, ManagedNetworkScenario::None, false ; "linux_deny_read_allows_approved_escalation"))]
#[test_case(PushedExecScenario::SavedRuleWithSlashTmp(SavedRuleExecutor::OldLinux), ManagedNetworkScenario::None, false ; "saved_escalation_with_slash_tmp_denial_keeps_baseline_on_old_linux")]
#[test_case(PushedExecScenario::SavedRuleWithSlashTmp(SavedRuleExecutor::Linux), ManagedNetworkScenario::None, false ; "saved_escalation_with_slash_tmp_denial_reviews_and_widens_on_linux")]
#[test_case(PushedExecScenario::SavedRuleWithSlashTmp(SavedRuleExecutor::Windows), ManagedNetworkScenario::None, true ; "saved_escalation_with_slash_tmp_denial_bypasses_on_windows")]
#[test_case(PushedExecScenario::SavedRuleWithSlashTmp(SavedRuleExecutor::OldWindows), ManagedNetworkScenario::None, true ; "saved_escalation_with_slash_tmp_denial_bypasses_on_legacy_windows")]
#[test_case(PushedExecScenario::ElevatedPowerShell, ManagedNetworkScenario::None, true ; "windows_elevated_powershell_disables_profile")]
#[cfg_attr(not(windows), test_case(PushedExecScenario::RejectedLongWindowsDangerousCommand, ManagedNetworkScenario::None, true ; "remote_windows_dangerous_command_rejection_is_bounded"))]
#[cfg_attr(not(windows), test_case(PushedExecScenario::SandboxedInterceptedPatch, ManagedNetworkScenario::None, true ; "foreign_windows_intercepted_patch_is_sandboxed"))]
#[cfg_attr(not(windows), test_case(PushedExecScenario::SandboxedDirectPatch, ManagedNetworkScenario::None, true ; "foreign_windows_direct_patch_is_sandboxed"))]
#[cfg_attr(not(windows), test_case(PushedExecScenario::SandboxedDirectPatchDenied, ManagedNetworkScenario::None, true ; "foreign_windows_direct_patch_denial_requests_approval"))]
#[cfg_attr(not(windows), test_case(PushedExecScenario::SandboxedDirectPatchRetry, ManagedNetworkScenario::None, true ; "foreign_windows_direct_patch_denial_approval_retries_unsandboxed"))]
#[cfg_attr(not(windows), test_case(PushedExecScenario::UnsandboxedInterceptedPatch, ManagedNetworkScenario::None, true ; "foreign_windows_unsandboxed_intercepted_patch_succeeds"))]
#[cfg_attr(not(windows), test_case(PushedExecScenario::FullDiskInterceptedPatch, ManagedNetworkScenario::None, true ; "foreign_windows_full_disk_intercepted_patch_succeeds"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_command_consumes_pushed_remote_process_events(
    scenario: PushedExecScenario,
    managed_network: ManagedNetworkScenario,
    foreign_cwd: bool,
) -> Result<()> {
    let finish_at_deadline = matches!(scenario, PushedExecScenario::OutputOpenAtDeadline);
    let finish_at_final_poll = matches!(scenario, PushedExecScenario::OutputOpenAtFinalPoll);
    let resumable_cancel = matches!(
        scenario,
        PushedExecScenario::OutputOpenWhenResumableCancelled
    );
    let cancel_after_exit =
        resumable_cancel || matches!(scenario, PushedExecScenario::OutputOpenWhenCancelled);
    let output_after_yield = matches!(scenario, PushedExecScenario::OutputAfterExit);
    let terminate_initial_collection = matches!(
        scenario,
        PushedExecScenario::OutputOpenWhenTerminatedBeforeYield
    );
    let terminate_after_exit = terminate_initial_collection
        || matches!(scenario, PushedExecScenario::OutputOpenWhenTerminated);
    let explicit_path = "/user/configured/bin:/user/other/bin";
    let credential_masking = matches!(
        scenario,
        PushedExecScenario::CredentialMasking
            | PushedExecScenario::CredentialMaskingCustomProvidersUnsupported
            | PushedExecScenario::CredentialMaskingUnsupported
            | PushedExecScenario::CredentialMaskingUnsupportedShell
    );
    let managed_network_configured = !matches!(managed_network, ManagedNetworkScenario::None);
    let managed_network_enabled = matches!(managed_network, ManagedNetworkScenario::Enabled { .. });
    let policy_callbacks = matches!(
        managed_network,
        ManagedNetworkScenario::Enabled {
            policy_callbacks: true
        }
    );
    let saved_rule = if let PushedExecScenario::SavedRuleWithSlashTmp(target) = scenario {
        Some(target)
    } else {
        None
    };
    let deny_read = matches!(
        scenario,
        PushedExecScenario::DenyWin
            | PushedExecScenario::DenyWinUnchanged
            | PushedExecScenario::DenyOldLinux
            | PushedExecScenario::DenyOldLinuxWithRoot(_)
            | PushedExecScenario::DenyLinux
            | PushedExecScenario::SavedRuleWithSlashTmp(_)
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let server = start_mock_server().await;
    let tool_call = match scenario {
        PushedExecScenario::OutputOpenWhenCancelled => ev_function_call(
            CALL_ID, "exec_command", &json!({ "cmd": "pwd", "timeout_ms": 30_000 }).to_string(),
        ),
        _ if deny_read => ev_function_call(
            CALL_ID,
            "exec_command",
            &json!({
                "cmd": "codex-deny-read-escalation-test",
                "sandbox_permissions": "require_escalated",
                "justification": "Can I run outside the workspace?",
            })
            .to_string(),
        ),
        PushedExecScenario::SandboxedDirectPatch
        | PushedExecScenario::SandboxedDirectPatchDenied
        | PushedExecScenario::SandboxedDirectPatchRetry => ev_apply_patch_custom_tool_call(
            CALL_ID,
            "*** Begin Patch\n*** Update File: secret.txt\n@@\n-old\n+new\n*** End Patch",
        ),
        PushedExecScenario::CodexPathWithExplicitOverride | PushedExecScenario::UnusableCodexPath => ev_function_call(
            CALL_ID,
            "exec_command",
            &json!({
                "cmd": "sh -c 'command -v rg'",
                "login": true,
                "yield_time_ms": 1_000,
            })
            .to_string(),
        ),
        PushedExecScenario::CredentialMasking => ev_function_call(
            CALL_ID,
            "exec_command",
            &json!({ "cmd": "pwd", "login": false, "yield_time_ms": 1_000 }).to_string(),
        ),
        _ => ev_function_call(
            CALL_ID,
            "exec_command",
            &json!({
                "cmd": match scenario {
                    PushedExecScenario::SandboxedInterceptedPatch => {
                        "apply_patch <<'PATCH'\n*** Begin Patch\n*** Update File: secret.txt\n@@\n-old\n+new\n*** End Patch\nPATCH".to_string()
                    }
                    PushedExecScenario::UnsandboxedInterceptedPatch
                    | PushedExecScenario::FullDiskInterceptedPatch => {
                        "apply_patch <<'PATCH'\n*** Begin Patch\n*** Add File: allowed.txt\n+allowed\n*** End Patch\nPATCH".to_string()
                    }
                    PushedExecScenario::RejectedLongWindowsDangerousCommand => format!(
                        "Remove-Item test -Force; {}",
                        "Write-Output filler; ".repeat(2_000)
                    ),
                    PushedExecScenario::CodexPath
                    | PushedExecScenario::CodexPathDefaultFeature
                    | PushedExecScenario::CodexPathDisabledFeature => "sh -c 'command -v rg'".to_string(),
                    PushedExecScenario::DirectDenied { .. } => "sh probe.sh --token private-value".to_string(),
                    _ => "pwd".to_string(),
                },
                "tty": output_after_yield,
                "yield_time_ms": if resumable_cancel || terminate_initial_collection { 30_000 } else { 1_000 },
            })
            .to_string(),
        ),
    };
    let mut responses = vec![
        sse(vec![
            ev_response_created("resp-1"),
            tool_call,
            ev_completed("resp-1"),
        ]),
        sse(vec![
            ev_response_created("resp-2"),
            ev_assistant_message("msg-2", "done"),
            ev_completed("resp-2"),
        ]),
    ];
    if cancel_after_exit {
        responses.truncate(/*len*/ 1);
    }
    if output_after_yield || finish_at_final_poll {
        responses.insert(
            /*index*/ 1,
            sse(vec![
                ev_response_created("resp-poll"),
                ev_function_call(
                    POLL_CALL_ID,
                    "write_stdin",
                    &json!({
                        "session_id": 1000,
                        // Exit is already observed; skip stdin but still collect the tail.
                        "chars": if output_after_yield { "ignored\n" } else { "" },
                        // The final poll receives output after the five-second background drain.
                        "yield_time_ms": if finish_at_final_poll { 10_000 } else { 1_000 },
                    })
                    .to_string(),
                ),
                ev_completed("resp-poll"),
            ]),
        );
    }
    if finish_at_deadline {
        for call_id in [DRAIN_POLL_CALL_ID, POLL_CALL_ID] {
            responses.push(sse(vec![
                ev_response_created(call_id),
                ev_function_call(
                    call_id,
                    "write_stdin",
                    &json!({ "session_id": 1000, "chars": "", "yield_time_ms": 1_000 }).to_string(),
                ),
                ev_completed(call_id),
            ]));
        }
        responses.push(sse(vec![
            ev_response_created("resp-drained"),
            ev_assistant_message("msg-drained", "done"),
            ev_completed("resp-drained"),
        ]));
    }
    if let Some(target) = saved_rule {
        wiremock::Mock::given(wiremock::matchers::header("x-openai-subagent", "guardian"))
            .respond_with(core_test_support::responses::sse_response(sse(vec![
                ev_assistant_message("guardian", r#"{"outcome":"allow"}"#),
                ev_completed("guardian"),
            ])))
            .expect(u64::from(target == SavedRuleExecutor::Linux))
            .mount(&server)
            .await;
    }
    let response_mock = mount_sse_sequence(&server, responses).await;
    let exec_server_url = format!("ws://{}", listener.local_addr()?);
    let process_start_ms = Arc::new(OnceLock::new());
    let windows_backend = match (scenario, foreign_cwd) {
        (PushedExecScenario::ElevatedPowerShell, true) => Some("windowsRestrictedToken"),
        (PushedExecScenario::Complete, true) => Some("windowsMxc"),
        _ => None,
    };
    let output_ready = Arc::new(tokio::sync::Notify::new());
    let drain_read_ready = Arc::new(tokio::sync::Notify::new());
    let exec_server = tokio::spawn(serve_exec_with_pushed_events(
        listener,
        scenario,
        Arc::clone(&process_start_ms),
        windows_backend,
        Arc::clone(&output_ready),
        Arc::clone(&drain_read_ready),
    ));
    let mut builder = test_codex().with_exec_server_url(exec_server_url);
    if managed_network_configured {
        let cloud_config_bundle = match managed_network {
            ManagedNetworkScenario::Enabled {
                policy_callbacks: true,
            } => managed_network_requirements_loader(),
            ManagedNetworkScenario::Enabled {
                policy_callbacks: false,
            } => CloudConfigBundleFixture::loader_with_enterprise_requirement(
                r#"
[experimental_network]
enabled = true
allow_local_binding = true
managed_allowed_domains_only = true

[experimental_network.domains]
"allowed.example.com" = "allow"
"#,
            ),
            ManagedNetworkScenario::Disabled => {
                CloudConfigBundleFixture::loader_with_enterprise_requirement(
                    r#"
[experimental_network]
enabled = false
"#,
                )
            }
            ManagedNetworkScenario::None => unreachable!("managed network is not configured"),
        };
        builder = builder
            .with_cloud_config_bundle(cloud_config_bundle)
            .with_pre_build_hook(move |home| {
                let provider_config = if matches!(
                    scenario,
                    PushedExecScenario::CredentialMaskingCustomProvidersUnsupported
                ) {
                    r#"[features.network_proxy.credentials.vendor]
env = ["VENDOR_TOKEN"]
patterns = ["vendor_[a-z]{8}"]
url_prefix_from_env = "VENDOR_BASE_URL"
auth = ["bearer"]
"#
                } else {
                    ""
                };
                fs::write(
                    home.join("config.toml"),
                    format!(
                        r#"default_permissions = "workspace"

[permissions.workspace.filesystem]
":minimal" = "read"

[permissions.workspace.network]
enabled = true
mode = "full"
allow_local_binding = true

[features]
hooks = true
credential_masking = {credential_masking}
{provider_config}

[hooks]

[[hooks.PermissionRequest]]

[[hooks.PermissionRequest.hooks]]
type = "command"
command = "unused"
timeout = 900
"#
                    ),
                )
                .expect("write managed-network test config");
            });
    }
    if matches!(scenario, PushedExecScenario::OutputOpenWhenCancelled) {
        builder = builder.with_cloud_config_bundle(
            CloudConfigBundleFixture::loader_with_enterprise_requirement(
                "[features]\nunified_exec = false\nshell_tool = true\n",
            ),
        );
    }
    let mut builder = builder.with_config(move |config| {
        config.project_doc_max_bytes = 0;
        if saved_rule.is_some() {
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            let dir = config.codex_home.join("rules");
            fs::create_dir_all(&dir).expect("create rules directory");
            fs::write(
                dir.join("default.rules"),
                r#"prefix_rule(pattern=["codex-deny-read-escalation-test"], decision="allow")"#,
            )
            .expect("write allow rule");
        }
        if matches!(scenario, PushedExecScenario::CodexPathDisabledFeature) {
            config
                .features
                .disable(Feature::LoginShellPackagePath)
                .expect("disable login shell package PATH");
        } else if !matches!(scenario, PushedExecScenario::CodexPathDefaultFeature) {
            config
                .features
                .enable(Feature::LoginShellPackagePath)
                .expect("enable login shell package PATH");
        }
        if matches!(scenario, PushedExecScenario::CodexPathWithExplicitOverride) {
            config
                .permissions
                .shell_environment_policy
                .r#set
                .insert("PATH".to_string(), explicit_path.to_string());
        }
        if matches!(scenario, PushedExecScenario::ElevatedPowerShell) || (foreign_cwd && deny_read)
        {
            config.set_windows_elevated_sandbox_enabled(/*value*/ true);
        }
        if managed_network_configured {
            #[cfg(windows)]
            config.set_windows_sandbox_enabled(/*value*/ true);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config.bypass_hook_trust = true;
        }
    });
    let test = expect_startup(builder.build(&server)).await;

    let turn_permission_profile = if managed_network_configured {
        test.session_configured.permission_profile.clone()
    } else if saved_rule.is_some() {
        let mut filesystem = FileSystemSandboxPolicy::read_only();
        filesystem.entries.push(FileSystemSandboxEntry::new(
            FileSystemPath::Special {
                value: FileSystemSpecialPath::SlashTmp,
            },
            FileSystemAccessMode::Deny,
        ));
        PermissionProfile::from_runtime_permissions(&filesystem, NetworkSandboxPolicy::Enabled)
    } else if deny_read {
        let mut filesystem = FileSystemSandboxPolicy::read_only();
        if let PushedExecScenario::DenyOldLinuxWithRoot(access) = scenario {
            filesystem.entries[0].access = access;
        }
        filesystem.entries.extend(
            [
                FileSystemPath::Special {
                    value: FileSystemSpecialPath::project_roots(Some("secret.txt".into())),
                },
                FileSystemPath::GlobPattern {
                    pattern: project_roots_glob_pattern("*.token".as_ref()),
                },
            ]
            .map(|path| FileSystemSandboxEntry::new(path, FileSystemAccessMode::Deny)),
        );
        if matches!(scenario, PushedExecScenario::DenyWinUnchanged) {
            filesystem.entries.push(FileSystemSandboxEntry::new(
                FileSystemPath::Special {
                    value: FileSystemSpecialPath::Tmpdir,
                },
                FileSystemAccessMode::Deny,
            ));
        }
        if matches!(
            scenario,
            PushedExecScenario::DenyOldLinuxWithRoot(FileSystemAccessMode::Write)
        ) {
            let cwd = PathUri::parse("file:///workspace")?;
            let context = FileSystemSandboxPolicyContext {
                cwd: &cwd,
                workspace_roots: std::slice::from_ref(&cwd),
                user_home_dir: None,
                temporary_directories: None,
            };
            filesystem = filesystem.for_approved_command(&context);
            assert_eq!(filesystem.for_approved_command(&context), filesystem);
        }
        PermissionProfile::from_runtime_permissions(&filesystem, NetworkSandboxPolicy::Enabled)
    } else if matches!(scenario, PushedExecScenario::FullDiskInterceptedPatch) {
        PermissionProfile::from_runtime_permissions(
            &FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry::new(
                FileSystemPath::Special {
                    value: FileSystemSpecialPath::Root,
                },
                FileSystemAccessMode::Write,
            )]),
            NetworkSandboxPolicy::Enabled,
        )
    } else if foreign_cwd
        && matches!(
            scenario,
            PushedExecScenario::Complete | PushedExecScenario::ElevatedPowerShell
        )
    {
        let mut file_system = PermissionProfile::workspace_write().file_system_sandbox_policy();
        file_system.entries.extend([
            FileSystemSandboxEntry::new(
                FileSystemPath::Path {
                    path: "file:///C:/workspace/blocked".parse()?,
                },
                FileSystemAccessMode::Deny,
            ),
            FileSystemSandboxEntry::new(
                FileSystemPath::GlobPattern {
                    pattern: r"C:\workspace\private\**".into(),
                },
                FileSystemAccessMode::Deny,
            ),
        ]);
        PermissionProfile::from_runtime_permissions(&file_system, NetworkSandboxPolicy::Restricted)
    } else if foreign_cwd && !matches!(scenario, PushedExecScenario::UnsandboxedInterceptedPatch) {
        PermissionProfile::workspace_write()
    } else {
        PermissionProfile::Disabled
    };
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(turn_permission_profile.clone(), test.config.cwd.as_path());
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "run a one-shot remote command".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: (foreign_cwd || deny_read).then(|| {
                    let cwd = PathUri::parse(if foreign_cwd {
                        "file:///C:/workspace"
                    } else {
                        "file:///workspace"
                    })
                    .expect("valid executor cwd");
                    let mut workspace_roots = vec![cwd.clone()];
                    if foreign_cwd {
                        workspace_roots.push(
                            PathUri::parse("file:///D:/other-workspace")
                                .expect("valid Windows workspace root"),
                        );
                    }
                    TurnEnvironmentRequests::new(
                        test.config.cwd.clone(),
                        vec![TurnEnvironmentRequest {
                            environment_id: codex_exec_server::REMOTE_ENVIRONMENT_ID.to_string(),
                            cwd,
                            workspace_roots,
                            config: EnvironmentConfigState::FromThread,
                        }],
                    )
                }),
                approval_policy: Some(
                    if managed_network_configured
                        || matches!(
                            scenario,
                            PushedExecScenario::SandboxedDirectPatchDenied
                                | PushedExecScenario::SandboxedDirectPatchRetry
                        )
                        || deny_read
                    {
                        AskForApproval::OnRequest
                    } else {
                        AskForApproval::Never
                    },
                ),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                collaboration_mode: Some(CollaborationMode {
                    mode: ModeKind::Default,
                    settings: Settings {
                        model: test.session_configured.model.clone(),
                        reasoning_effort: None,
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            }),
        )
        .await?;
    let mut saw_exec_command_begin = false;
    let mut item_started_at_ms = None;
    let mut exec_command_begin_command = None;
    let mut saw_patch_denial_approval = false;
    let mut command_end = None;
    let mut stopped = false;
    let mut turn_finished = false;
    let mut drain_poll_started = false;
    let wait_for_end =
        finish_at_deadline || finish_at_final_poll || cancel_after_exit || terminate_after_exit;
    let event_timeout = if finish_at_deadline
        || finish_at_final_poll
        || terminate_after_exit
        || resumable_cancel
        || output_after_yield
    {
        STARTUP_TIMEOUT
    } else {
        Duration::from_secs(/*secs*/ 5)
    };
    if !managed_network_enabled {
        loop {
            let event = timeout(event_timeout, test.codex.next_event())
                .await
                .context("turn should complete")??
                .msg;
            match event {
                EventMsg::ItemStarted(event) if event.item.id() == CALL_ID => {
                    item_started_at_ms = Some(event.started_at_ms);
                }
                EventMsg::ExecCommandBegin(event) if event.call_id == CALL_ID => {
                    if windows_backend.is_some() {
                        let received_at_ms = *process_start_ms.get().expect("process/start");
                        let started_at_ms = item_started_at_ms.expect("command ItemStarted");
                        assert!((1..=received_at_ms).contains(&started_at_ms));
                        assert_eq!(event.started_at_ms, started_at_ms);
                    }
                    saw_exec_command_begin = true;
                    exec_command_begin_command = Some(event.command);
                    if cancel_after_exit || output_after_yield || terminate_initial_collection {
                        // Storage follows the streaming subscription, so the fixture's
                        // exit and tail cannot race ahead of the cancellation trigger.
                        timeout(STARTUP_TIMEOUT, async {
                            while test.codex.list_background_terminals().await.is_empty() {
                                tokio::task::yield_now().await;
                            }
                        })
                        .await?;
                        output_ready.notify_one();
                    }
                }
                EventMsg::ExecApprovalRequest(approval) if deny_read => {
                    assert_eq!(approval.call_id, CALL_ID);
                    test.codex
                        .submit(Op::ExecApproval {
                            id: approval.effective_approval_id(),
                            turn_id: None,
                            decision: ReviewDecision::Approved,
                        })
                        .await?;
                }
                EventMsg::ApplyPatchApprovalRequest(approval)
                    if matches!(
                        scenario,
                        PushedExecScenario::SandboxedDirectPatchDenied
                            | PushedExecScenario::SandboxedDirectPatchRetry
                    ) =>
                {
                    saw_patch_denial_approval = true;
                    test.codex
                        .submit(Op::PatchApproval {
                            id: approval.call_id,
                            decision: if matches!(
                                scenario,
                                PushedExecScenario::SandboxedDirectPatchRetry
                            ) {
                                ReviewDecision::Approved
                            } else {
                                ReviewDecision::Denied {
                                    rejection: "denied by test".to_string(),
                                }
                            },
                        })
                        .await?;
                }
                EventMsg::ExecCommandOutputDelta(event)
                    if (cancel_after_exit || terminate_after_exit)
                        && event.call_id == CALL_ID
                        && !stopped
                        && String::from_utf8_lossy(&event.chunk).contains("remote output") =>
                {
                    // The exit precedes this output in the executor event stream.
                    if cancel_after_exit {
                        test.codex.submit(Op::Interrupt).await?;
                    } else {
                        assert!(
                            test.codex
                                .terminate_background_terminal(/*process_id*/ 1000)
                                .await
                        );
                    }
                    stopped = true;
                }
                EventMsg::RawResponseItem(raw)
                    if finish_at_deadline
                        && matches!(&raw.item, ResponseItem::FunctionCallOutput { call_id, .. } if call_id.as_deref() == Some(DRAIN_POLL_CALL_ID)) =>
                {
                    output_ready.notify_one();
                }
                EventMsg::RawResponseItem(raw)
                    if ((terminate_after_exit && !terminate_initial_collection)
                        || finish_at_deadline
                        || finish_at_final_poll
                        || output_after_yield)
                        && matches!(&raw.item, ResponseItem::FunctionCallOutput { call_id, .. } if call_id.as_deref() == Some(CALL_ID)) =>
                {
                    // Release exit/output only after the initial exec_command yielded.
                    output_ready.notify_one();
                }
                EventMsg::ExecCommandEnd(event) if event.call_id == CALL_ID => {
                    command_end = Some(event);
                }
                EventMsg::TurnAborted(_) if cancel_after_exit => {
                    turn_finished = true;
                }
                EventMsg::TurnComplete(_) if finish_at_deadline && !drain_poll_started => {
                    timeout(STARTUP_TIMEOUT, drain_read_ready.notified()).await?;
                    test.codex
                        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                            text: "Poll the command.".into(),
                            text_elements: Vec::new(),
                        }]))
                        .await?;
                    drain_poll_started = true;
                }
                EventMsg::TurnComplete(_) if !cancel_after_exit => turn_finished = true,
                _ => {}
            }
            if turn_finished && (!wait_for_end || command_end.is_some()) {
                break;
            }
        }
    }
    if wait_for_end {
        assert_eq!(
            command_end
                .as_ref()
                .map(|end| (end.exit_code, end.aggregated_output.as_str())),
            Some((0, COMPLETE_OUTPUT))
        );
        assert!(test.codex.list_background_terminals().await.is_empty());
    }
    if matches!(
        scenario,
        PushedExecScenario::DenyOldLinux
            | PushedExecScenario::DenyOldLinuxWithRoot(FileSystemAccessMode::Write)
    ) {
        let request = response_mock.last_request().context("upgrade response")?;
        let (output, _) = request
            .function_call_output_content_and_success(CALL_ID)
            .context("upgrade output")?;
        assert!(
            output
                .expect("upgrade rejection should include output")
                .contains("upgrade the exec-server")
        );
        assert!(process_start_ms.get().is_none());
        exec_server.abort();
        return Ok(());
    }
    if matches!(
        scenario,
        PushedExecScenario::RejectedLongWindowsDangerousCommand
    ) {
        let request = response_mock
            .last_request()
            .context("model should receive the dangerous-command rejection")?;
        let (output, success) = request
            .function_call_output_content_and_success(CALL_ID)
            .context("dangerous-command rejection should be model visible")?;
        assert_ne!(success, Some(true));
        let output = output.context("dangerous-command rejection should contain text")?;
        assert!(output.len() < 1_000);
        assert!(output.contains("chars truncated"));
        exec_server.abort();
        return Ok(());
    }
    if matches!(
        scenario,
        PushedExecScenario::SandboxedDirectPatchDenied
            | PushedExecScenario::SandboxedDirectPatchRetry
    ) {
        assert!(
            saw_patch_denial_approval,
            "executor-managed sandbox denial should request patch approval"
        );
        let exec_server_result = timeout(Duration::from_secs(5), exec_server)
            .await
            .context("fake exec-server should observe the denied patch write")??;
        assert_eq!(exec_server_result.process_start["method"], "fs/writeFile");
        if matches!(scenario, PushedExecScenario::SandboxedDirectPatchRetry) {
            assert_eq!(
                exec_server_result.process_start["params"]["sandbox"],
                Value::Null
            );
            let request = response_mock
                .last_request()
                .context("model should receive the approved patch result")?;
            let (output, success) = request
                .custom_tool_call_output_content_and_success(CALL_ID)
                .context("approved patch result should be model visible")?;
            assert_ne!(success, Some(false));
            assert!(
                output
                    .context("approved patch result should contain text")?
                    .contains("Success. Updated the following files:")
            );
        }
        return Ok(());
    }
    if matches!(
        scenario,
        PushedExecScenario::SandboxedInterceptedPatch | PushedExecScenario::SandboxedDirectPatch
    ) {
        assert!(!saw_exec_command_begin);
        let request = response_mock
            .last_request()
            .context("model should receive the sandboxed patch result")?;
        let (output, success) = if matches!(scenario, PushedExecScenario::SandboxedDirectPatch) {
            request.custom_tool_call_output_content_and_success(CALL_ID)
        } else {
            request.function_call_output_content_and_success(CALL_ID)
        }
        .context("sandboxed patch result should be model visible")?;
        assert_ne!(success, Some(false));
        assert!(
            output
                .context("sandboxed patch result should contain text")?
                .contains("Success. Updated the following files:")
        );
        let exec_server_result = timeout(Duration::from_secs(5), exec_server)
            .await
            .context("fake exec-server should observe the sandboxed patch write")??;
        let write_request = exec_server_result.process_start;
        assert_eq!(write_request["method"], "fs/writeFile");
        assert_eq!(
            write_request["params"]["path"],
            "file:///C:/workspace/secret.txt"
        );
        assert_eq!(
            write_request["params"]["sandbox"]["windowsSandboxLevel"],
            "restricted-token"
        );
        assert_eq!(
            write_request["params"]["sandbox"]["workspaceRoots"],
            json!(["file:///C:/workspace", "file:///D:/other-workspace"])
        );
        assert_eq!(
            BASE64_STANDARD.decode(
                write_request["params"]["dataBase64"]
                    .as_str()
                    .expect("filesystem write should include encoded contents")
            )?,
            b"new\n"
        );
        return Ok(());
    }
    if matches!(
        scenario,
        PushedExecScenario::UnsandboxedInterceptedPatch
            | PushedExecScenario::FullDiskInterceptedPatch
    ) {
        let request = response_mock
            .last_request()
            .context("model should receive the unrestricted patch result")?;
        let (output, success) = request
            .function_call_output_content_and_success(CALL_ID)
            .context("unrestricted patch result should be model visible")?;
        assert_ne!(success, Some(false));
        let output = output.context("unrestricted patch result should contain text")?;
        assert!(
            output.contains("Success. Updated the following files:"),
            "unrestricted intercepted patch failed: {output}"
        );
        let exec_server_result = timeout(Duration::from_secs(5), exec_server)
            .await
            .context("fake exec-server should observe the unrestricted patch write")??;
        let write_request = exec_server_result.process_start;
        assert_eq!(write_request["method"], "fs/writeFile");
        assert_eq!(
            write_request["params"]["path"],
            "file:///C:/workspace/allowed.txt"
        );
        assert_eq!(write_request["params"]["sandbox"], Value::Null);
        assert_eq!(
            BASE64_STANDARD.decode(
                write_request["params"]["dataBase64"]
                    .as_str()
                    .expect("filesystem write should include encoded contents")
            )?,
            b"allowed\n"
        );
        return Ok(());
    }
    let cleanup_timeout = if managed_network_enabled {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(5)
    };
    let exec_server_result = timeout(cleanup_timeout, exec_server)
        .await
        .context("fake exec-server should observe process cleanup")??;
    assert_eq!(
        exec_server_result.process_start["params"]["metadata"],
        json!({
            "threadId": test.session_configured.thread_id,
            "toolCallId": CALL_ID,
        }),
    );
    if resumable_cancel {
        assert_eq!(exec_server_result.process_read_requests, 1);
        // The producer is closed without another poll; its unread output stays collectable.
        assert!(
            test.codex
                .terminate_background_terminal(/*process_id*/ 1000)
                .await
        );
    }
    if cancel_after_exit || terminate_after_exit {
        assert!(stopped);
        assert_eq!(
            exec_server_result.process_read_requests,
            usize::from(resumable_cancel)
        );
        if !terminate_initial_collection {
            return Ok(());
        }
    }
    if foreign_cwd && !managed_network_configured && !deny_read {
        let permissions = response_mock.requests()[0]
            .message_input_texts("developer")
            .join("\n")
            .lines()
            .filter(|line| {
                line.contains("`sandbox_mode`")
                    || line.starts_with(" The writable root")
                    || line.starts_with("- path `")
                    || line.starts_with("- glob `")
            })
            .collect::<Vec<_>>()
            .join("\n");
        insta::allow_duplicates! {
            insta::assert_snapshot!(permissions, @r#"
            Filesystem sandboxing defines which files can be read or written. `sandbox_mode` is `workspace-write`: The sandbox permits reading files, and editing files in `cwd` and `writable_roots`. Editing files in other directories requires approval. Network access is restricted.
             The writable roots are `C:\workspace`, `D:\other-workspace`.
            - path `C:\workspace\blocked`
            - glob `C:\workspace\private\**`
            "#);
        }
    }
    if matches!(scenario, PushedExecScenario::CodexPath) {
        let argv = &exec_server_result.process_start["params"]["argv"];
        assert_eq!(argv[0], "/bin/zsh");
        assert_eq!(argv[1], "-lc");
        let script = argv[2]
            .as_str()
            .context("shell command should contain a script")?;
        assert!(script.contains("export PATH=/executor/codex-path"));
        assert!(script.contains("export PATH=/executor/extra-tools"));
        assert!(script.ends_with("; sh -c 'command -v rg'"));
        assert_eq!(script.lines().count(), 1);
        assert_eq!(
            exec_command_begin_command,
            Some(vec![
                "/bin/zsh".to_string(),
                "-lc".to_string(),
                "sh -c 'command -v rg'".to_string()
            ])
        );
    } else if matches!(
        scenario,
        PushedExecScenario::CodexPathDefaultFeature
            | PushedExecScenario::CodexPathDisabledFeature
            | PushedExecScenario::CodexPathWithExplicitOverride
            | PushedExecScenario::UnusableCodexPath
    ) {
        let params = &exec_server_result.process_start["params"];
        let expected = vec!["/bin/zsh", "-lc", "sh -c 'command -v rg'"];
        assert_eq!(params["argv"], json!(expected));
        assert_eq!(
            exec_command_begin_command,
            Some(expected.into_iter().map(str::to_string).collect())
        );
        if matches!(scenario, PushedExecScenario::CodexPathWithExplicitOverride) {
            assert_eq!(params["envPolicy"]["set"]["PATH"], explicit_path);
        }
    } else if matches!(scenario, PushedExecScenario::Complete)
        && !foreign_cwd
        && !managed_network_configured
    {
        assert_eq!(
            exec_server_result.process_start["params"]["argv"],
            json!(["/bin/zsh", "-lc", "pwd"])
        );
    }
    let windows_rule = matches!(
        saved_rule,
        Some(SavedRuleExecutor::Windows | SavedRuleExecutor::OldWindows)
    );
    if windows_rule {
        assert_eq!(
            exec_server_result.process_start["params"]["sandbox"],
            Value::Null
        );
    } else if foreign_cwd {
        let params = &exec_server_result.process_start["params"];
        assert_eq!(params["cwd"], "file:///C:/workspace");
        assert_eq!(params["sandbox"]["cwd"], "file:///C:/workspace");
        assert_eq!(
            params["sandbox"]["workspaceRoots"],
            json!(["file:///C:/workspace", "file:///D:/other-workspace"])
        );
        if matches!(scenario, PushedExecScenario::ElevatedPowerShell) {
            assert_eq!(params["sandbox"]["windowsSandboxLevel"], "elevated");
            assert!(
                params["argv"]
                    .as_array()
                    .is_some_and(|argv| argv.iter().any(|arg| arg == "-NoProfile")),
                "elevated remote PowerShell must not load a user profile"
            );
        } else if deny_read {
            assert_eq!(params["sandbox"]["windowsSandboxLevel"], "elevated");
        } else {
            assert_eq!(params["sandbox"]["windowsSandboxLevel"], "restricted-token");
        }
    }
    if deny_read && !windows_rule {
        let params = &exec_server_result.process_start["params"];
        let params: ExecParams = serde_json::from_value(params.clone())?;
        let sandbox = params.sandbox.context("sandbox with denied reads")?;
        let context = sandbox.policy_context();
        let policy = sandbox.permissions.file_system_sandbox_policy();
        let policy = policy.materialize_project_roots_with_path_uris(context.workspace_roots);
        if matches!(
            scenario,
            PushedExecScenario::DenyWinUnchanged
                | PushedExecScenario::DenyOldLinuxWithRoot(_)
                | PushedExecScenario::SavedRuleWithSlashTmp(SavedRuleExecutor::OldLinux)
        ) {
            let baseline = turn_permission_profile.file_system_sandbox_policy();
            assert_eq!(
                policy,
                baseline.materialize_project_roots_with_path_uris(context.workspace_roots)
            );
            assert!(!policy.can_write_path(&context.cwd.join("../outside")?, &context));
        } else {
            let matcher =
                ReadDenyMatcher::from_context(&policy, &context).context("denied reads")?;
            assert!(policy.can_write_path(&context.cwd.join("../outside")?, &context));
            let denied_paths: &[&str] = if saved_rule.is_some() {
                &["/tmp/secret"]
            } else {
                &["secret.txt", "private.token"]
            };
            for root in context.workspace_roots {
                for path in denied_paths {
                    assert!(matcher.is_read_denied_uri(&root.join(path)?, &context));
                }
            }
        }
    }
    if managed_network_enabled {
        let params = &exec_server_result.process_start["params"];
        assert_eq!(params["enforceManagedNetwork"], true);
        assert_eq!(params["managedNetwork"], Value::Null);
        assert_eq!(params["env"]["HTTP_PROXY"], Value::Null);
        assert_eq!(params["networkProxy"]["proxy"]["enabled"], true);
        assert_eq!(
            params["networkProxy"]["proxy"]["credentialMasking"],
            if matches!(
                scenario,
                PushedExecScenario::CredentialMasking
                    | PushedExecScenario::CredentialMaskingUnsupportedShell
            ) {
                json!(true)
            } else {
                Value::Null
            }
        );
        assert_eq!(params["networkProxy"]["proxy"]["mode"], "full");
        assert_eq!(
            params["networkProxy"]["proxy"]["credentialProviders"],
            Value::Null
        );
        assert_eq!(
            params["networkProxy"]["policyDecisionTimeoutMs"].as_u64(),
            policy_callbacks.then_some(1_000_000)
        );
        assert_eq!(params["networkProxy"]["environmentId"], "remote");
        assert!(params["networkProxy"]["executionId"].as_str().is_some());
        timeout(Duration::from_secs(5), async {
            while response_mock.requests().len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("model should receive the remote exec output")?;
        if matches!(
            scenario,
            PushedExecScenario::CredentialMaskingUnsupportedShell
                | PushedExecScenario::CredentialMaskingUnsupported
                | PushedExecScenario::CredentialMaskingCustomProvidersUnsupported
        ) {
            let shell = if matches!(
                scenario,
                PushedExecScenario::CredentialMaskingUnsupportedShell
            ) {
                "/bin/sh"
            } else {
                "/bin/bash"
            };
            assert_eq!(params["argv"], json!([shell, "-lc", "pwd"]));
            let warning = core_test_support::wait_for_event(&test.codex, |event| {
                matches!(event, EventMsg::Warning(warning) if warning.message.starts_with("Credential masking is unavailable"))
            })
            .await;
            let EventMsg::Warning(warning) = warning else {
                unreachable!("waited for a credential masking warning")
            };
            if matches!(
                scenario,
                PushedExecScenario::CredentialMaskingUnsupportedShell
            ) {
                insta::assert_snapshot!(warning.message, @"Credential masking is unavailable for shell `sh` on environment `remote`. This command will run with unmasked credentials.");
            } else if matches!(
                scenario,
                PushedExecScenario::CredentialMaskingCustomProvidersUnsupported
            ) {
                insta::assert_snapshot!(warning.message, @"Credential masking is unavailable for this network proxy configuration on environment `remote`. This command will run with unmasked credentials.");
            } else {
                insta::assert_snapshot!(warning.message, @"Credential masking is unavailable on environment `remote` because its exec-server does not support it. This command will run with unmasked credentials.");
            }
            let request = response_mock
                .last_request()
                .context("remote exec response")?;
            assert!(
                request
                    .function_call_output_text(CALL_ID)
                    .context("remote exec output")?
                    .contains(COMPLETE_OUTPUT)
            );
        }
        return Ok(());
    }
    if matches!(managed_network, ManagedNetworkScenario::Disabled) {
        let params = &exec_server_result.process_start["params"];
        assert_eq!(params["enforceManagedNetwork"], false);
        assert_eq!(params["managedNetwork"], Value::Null);
        assert_eq!(params["networkProxy"], Value::Null);
        assert_eq!(params["env"]["HTTP_PROXY"], Value::Null);
    }
    let request = response_mock
        .last_request()
        .context("model should receive the exec_command output")?;
    let output_call_id = if output_after_yield || finish_at_final_poll || finish_at_deadline {
        let (initial, _) = request
            .function_call_output_content_and_success(CALL_ID)
            .context("initial collection")?;
        let initial = initial.context("initial output")?;
        assert!(initial.contains("Process running with session ID 1000"));
        if output_after_yield {
            assert!(initial.contains("pushed "));
        }
        assert!(
            !test
                .codex
                .terminate_background_terminal(/*process_id*/ 1000)
                .await
        );
        POLL_CALL_ID
    } else {
        CALL_ID
    };
    if finish_at_deadline {
        let (pending, _) = request
            .function_call_output_content_and_success(DRAIN_POLL_CALL_ID)
            .context("poll during the final read should yield")?;
        let pending = pending.context("poll should contain buffered output")?;
        assert!(pending.contains("Process running with session ID 1000"));
        assert!(pending.contains("pushed "));
    }
    let (output, success) = request
        .function_call_output_content_and_success(output_call_id)
        .context("exec_command output should be model visible")?;
    let output = output.context("exec_command output should contain text")?;
    let process_read_requests = exec_server_result.process_read_requests;
    match scenario {
        PushedExecScenario::OutputAfterExit
        | PushedExecScenario::OutputAfterRecoveredExit
        | PushedExecScenario::OutputOpenAtDeadline
        | PushedExecScenario::OutputOpenAtFinalPoll
        | PushedExecScenario::OutputOpenWhenCancelled
        | PushedExecScenario::OutputOpenWhenResumableCancelled
        | PushedExecScenario::OutputOpenWhenTerminated
        | PushedExecScenario::OutputOpenWhenTerminatedBeforeYield => {
            assert_ne!(success, Some(false));
            assert!(saw_exec_command_begin);
            assert!(output.contains("Process exited with code 0"));
            assert!(
                output.contains(if output_after_yield || finish_at_deadline {
                    "remote output\n"
                } else {
                    COMPLETE_OUTPUT
                }),
                "missing remote output tail: {output}"
            );
            assert_eq!(
                process_read_requests,
                usize::from(matches!(
                    scenario,
                    PushedExecScenario::OutputAfterRecoveredExit
                        | PushedExecScenario::OutputOpenAtDeadline
                ))
            );
        }
        PushedExecScenario::Complete
        | PushedExecScenario::CredentialMasking
        | PushedExecScenario::CredentialMaskingCustomProvidersUnsupported
        | PushedExecScenario::CredentialMaskingUnsupportedShell
        | PushedExecScenario::CredentialMaskingUnsupported
        | PushedExecScenario::DenyWin
        | PushedExecScenario::DenyWinUnchanged
        | PushedExecScenario::DenyOldLinux
        | PushedExecScenario::DenyOldLinuxWithRoot(_)
        | PushedExecScenario::DenyLinux
        | PushedExecScenario::SavedRuleWithSlashTmp(_)
        | PushedExecScenario::CodexPath
        | PushedExecScenario::CodexPathDefaultFeature
        | PushedExecScenario::CodexPathDisabledFeature
        | PushedExecScenario::CodexPathWithExplicitOverride
        | PushedExecScenario::UnusableCodexPath
        | PushedExecScenario::ElevatedPowerShell => {
            assert_ne!(success, Some(false));
            assert!(saw_exec_command_begin);
            assert!(output.contains("Process exited with code 0"));
            assert!(output.contains(COMPLETE_OUTPUT));
            assert_eq!(process_read_requests, 0, "unexpected compatibility read");
        }
        PushedExecScenario::RejectedLongWindowsDangerousCommand => {
            unreachable!("dangerous command returned early")
        }
        PushedExecScenario::DirectDenied { output_closed } => {
            let code = if output_closed { 0 } else { 1 };
            let end = command_end.context("denied command was lost")?;
            assert_eq!(end.command, ["/bin/zsh", "-lc", "[REDACTED_SECRET]"]);
            assert_eq!(exec_command_begin_command.as_ref(), Some(&end.command));
            assert_eq!(
                (end.status, end.exit_code, end.aggregated_output.as_str()),
                (ExecCommandStatus::Failed, code, "Command denied by sandbox")
            );
            assert!(output.contains(DENIED_OUTPUT));
            assert!(output.contains(&format!("Process exited with code {code}")));
            assert_eq!(process_read_requests, 0, "unexpected compatibility read");
        }
        PushedExecScenario::SandboxedInterceptedPatch
        | PushedExecScenario::SandboxedDirectPatch
        | PushedExecScenario::SandboxedDirectPatchDenied
        | PushedExecScenario::SandboxedDirectPatchRetry => {
            unreachable!("sandboxed patch returned early")
        }
        PushedExecScenario::UnsandboxedInterceptedPatch
        | PushedExecScenario::FullDiskInterceptedPatch => {
            unreachable!("unsandboxed intercepted patch returned early")
        }
        PushedExecScenario::LegacyExit => {
            assert!(saw_exec_command_begin);
            assert_eq!(
                command_end.map(|end| (end.status, end.exit_code)),
                Some((ExecCommandStatus::Failed, 1))
            );
            assert!(output.contains("Process exited with code 1"));
            assert_eq!(process_read_requests, 1, "expected compatibility read");
        }
        PushedExecScenario::ReplayGap => {
            assert_ne!(success, Some(false));
            assert!(saw_exec_command_begin);
            assert_eq!(output.matches(RECOVERED_OUTPUT).count(), 1);
            assert_eq!(output.matches(RETAINED_OUTPUT).count(), 1);
            assert_eq!(process_read_requests, 1, "expected replay recovery read");
        }
    }

    Ok(())
}

#[path = "network_approval_completion.rs"]
mod network_approval_completion;

#[path = "guardian_sandbox_retry.rs"]
mod guardian_sandbox_retry;
