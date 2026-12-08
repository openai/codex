//! Exercises remote command hooks, network approval cleanup, and interruption.

use super::accept_initialized_exec_server;
use super::read_exec_server_json;
use super::send_exec_server_json;
use anyhow::Context;
use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_config::test_support::CloudConfigBundleFixture;
use codex_core::TurnInputRequest;
use codex_exec_server::ExecParams;
use codex_exec_server::WriteParams;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::ToolCallOutcome;
use codex_extension_api::ToolCallSource;
use codex_extension_api::ToolFinishInput;
use codex_extension_api::ToolLifecycleContributor;
use codex_extension_api::ToolLifecycleFuture;
use codex_extension_api::TurnLifecycleContributor;
use codex_history::RolloutItem;
use codex_network_proxy::NetworkProxyConfig;
use codex_network_proxy::environment_policy_from_config;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::items::CommandExecutionStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::sandbox::SandboxType;
use codex_protocol::user_input::UserInput;
use codex_rollout::RolloutRecorder;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_exec_command_call_with_args;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::mount_response_handler;
use core_test_support::responses::mount_response_once_match;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_once_match;
use core_test_support::responses::sse;
use core_test_support::responses::sse_response;
use core_test_support::responses::start_mock_server;
use core_test_support::startup::STARTUP_TIMEOUT;
use core_test_support::test_codex::environment_config_for_selection;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::fs;
use std::sync::Arc;
use std::time::Duration;
use test_case::test_case;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;

#[derive(Clone, Copy)]
enum ProxyOwner {
    Controller(&'static str),
    Executor,
}

#[test_case(SandboxType::WindowsRestrictedToken, "allow_local_binding = true", Ok(true), false; "explicit_local_binding")]
#[test_case(SandboxType::WindowsMxc, "", Ok(true), false; "mxc_default_local_binding")]
#[test_case(SandboxType::WindowsMxc, "allow_local_binding = false", Err("MXC cannot enforce allow_local_binding=false"), false; "mxc_rejects_false")]
#[test_case(SandboxType::WindowsRestrictedToken, "", Ok(false), false; "non_mxc_default_local_binding")]
#[test_case(SandboxType::WindowsRestrictedToken, "", Ok(false), true; "local_mxc_preference_keeps_remote_legacy")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_local_binding_policy_and_review_cleanup(
    sandbox_type: SandboxType,
    local_binding: &'static str,
    expected_local_binding: Result<bool, &'static str>,
    prefer_mxc: bool,
) -> Result<()> {
    run_remote_review_cleanup(
        sandbox_type,
        ProxyOwner::Controller(local_binding),
        expected_local_binding,
        prefer_mxc,
    )
    .await
}

#[tokio::test]
async fn exec_command_returns_before_denial_grace_for_executor_owned_proxy() -> Result<()> {
    run_remote_review_cleanup(
        SandboxType::WindowsRestrictedToken,
        ProxyOwner::Executor,
        Ok(false),
        /*prefer_mxc*/ false,
    )
    .await
}

async fn run_remote_review_cleanup(
    sandbox_type: SandboxType,
    proxy_owner: ProxyOwner,
    expected_local_binding: Result<bool, &'static str>,
    prefer_mxc: bool,
) -> Result<()> {
    let server = start_mock_server().await;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let exec_server_url = format!("ws://{}", listener.local_addr()?);
    let call_id = "pending-network-at-exit";
    let parent = mount_sse_once_match(
        &server,
        |request: &wiremock::Request| {
            let body = review_body(request);
            body.pointer("/client_metadata/x-openai-subagent") != Some(&json!("guardian"))
                && !body.to_string().contains("pending-network-at-exit")
        },
        sse(vec![
            ev_function_call(
                call_id,
                "exec_command",
                &json!({"cmd": "build-site", "yield_time_ms": 10_000}).to_string(),
            ),
            ev_completed("start"),
        ]),
    )
    .await;
    let pending_review = mount_response_once_match(
        &server,
        |request: &wiremock::Request| {
            review_body(request).pointer("/client_metadata/x-openai-subagent")
                == Some(&json!("guardian"))
        },
        sse_response(sse(vec![ev_completed("review")]))
            .set_delay(Duration::from_secs(/*secs*/ 60)),
    )
    .await;
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    mount_response_handler(&server, move |request| {
        let output = request
            .function_call_output_text(call_id)
            .expect("exec_command result");
        result_tx
            .send(output)
            .expect("test is waiting for the tool result");
        sse_response(sse(vec![
            ev_assistant_message("done", "done"),
            ev_completed("done"),
        ]))
    })
    .await;
    let (allow_exit, exit_allowed) = tokio::sync::oneshot::channel();
    let exec_server = tokio::spawn(async move {
        let mut websocket = accept_initialized_exec_server(listener).await;
        let hook = accept_process_start(&mut websocket).await;
        // The owner hook keeps its filesystem access, but must use the command's network policy.
        assert_eq!(
            hook.sandbox.expect("owner hook sandbox policy").permissions,
            PermissionProfile::Disabled
        );
        assert!(hook.enforce_managed_network);
        let hook_launch = hook.network_proxy.expect("owner hook requires the proxy");
        assert!(hook_launch.proxy.enabled);
        assert_eq!(
            hook_launch.execution_id.as_deref(),
            Some(hook.process_id.as_str())
        );

        let command = accept_process_start(&mut websocket).await;
        let launch = command.network_proxy.expect("command requires the proxy");
        assert_ne!(
            command.sandbox.expect("command sandbox policy").permissions,
            PermissionProfile::Disabled
        );
        assert_eq!(hook_launch.environment_id, launch.environment_id);
        assert_eq!(hook_launch.proxy, launch.proxy);
        assert!(launch.policy_decision_timeout_ms.is_some());
        let allow_local_binding =
            expected_local_binding.expect("invalid MXC config must not launch");
        assert_eq!(launch.proxy.allow_local_binding, allow_local_binding);
        let process_id = command.process_id;
        let host = if allow_local_binding {
            "10.0.0.1"
        } else {
            "8.8.8.8"
        };
        send_exec_server_json(&mut websocket, json!({
            "id": 1, "method": "network/policyRequest",
            "params": {"processId": process_id, "request": {"protocol": "https_connect", "host": host, "port": 443}}
        })).await;
        timeout(Duration::from_secs(/*secs*/ 10), async {
            while exit_allowed.is_empty() || !pending_review.requests().iter().any(|request| {
                request
                    .body_json()
                    .pointer("/client_metadata/x-openai-subagent")
                    == Some(&json!("guardian"))
            }) {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(/*millis*/ 10)) => {},
                    request = read_exec_server_json(&mut websocket, Duration::from_secs(/*secs*/ 10)) => {
                        respond_to_setup_or_hook_request(&mut websocket, &request).await;
                    }
                }
            }
        })
        .await
        .expect("command and network review should start before process exit");
        if matches!(proxy_owner, ProxyOwner::Executor) {
            // The foreground result must reach the model while the denial grace is frozen.
            tokio::time::pause();
        }
        for message in [
            json!({"method": "process/output", "params": {"processId": process_id, "seq": 1, "stream": "stdout", "chunk": BASE64_STANDARD.encode("build complete\n")}}),
            json!({"method": "process/exited", "params": {"processId": process_id, "seq": 2, "exitCode": 0, "sandboxDenied": false}}),
            json!({"method": "process/closed", "params": {"processId": process_id, "seq": 3}}),
        ] {
            send_exec_server_json(&mut websocket, message).await;
        }
        loop {
            let request =
                read_exec_server_json(&mut websocket, Duration::from_secs(/*secs*/ 10)).await;
            match request["method"].as_str() {
                Some("process/terminate") => {
                    send_exec_server_json(
                        &mut websocket,
                        json!({"id": request["id"], "result": {"running": false}}),
                    )
                    .await;
                    break;
                }
                Some("process/read") => {
                    send_exec_server_json(&mut websocket, json!({"id": request["id"], "result": {"chunks": [], "nextSeq": 4, "exited": true, "exitCode": 0, "closed": true, "failure": null, "sandboxDenied": false}})).await;
                }
                None => panic!("withdrawn request must not be approved: {request}"),
                _ => respond_to_setup_or_hook_request(&mut websocket, &request).await,
            }
        }
    });
    let mut builder = test_codex().with_exec_server_url(exec_server_url);
    if let ProxyOwner::Controller(local_binding) = proxy_owner {
        builder = builder
            .with_cloud_config_bundle(
                CloudConfigBundleFixture::loader_with_enterprise_requirement(format!(
                    "[experimental_network]\nenabled = true\n{local_binding}"
                )),
            )
            .with_pre_build_hook(move |home| {
                fs::write(
                    home.join("config.toml"),
                    format!(
                        r#"default_permissions = "workspace"
[permissions.workspace.filesystem]
":minimal" = "read"
[permissions.workspace.network]
enabled = true
mode = "full"
{local_binding}
"#
                    ),
                )
                .expect("managed network config");
            });
    }
    let test = builder
        .with_config(move |config| {
            if matches!(proxy_owner, ProxyOwner::Executor) {
                config.permissions.network = None;
                config
                    .permissions
                    .set_permission_profile(PermissionProfile::workspace_write())
                    .expect("set executor-only test permissions");
            }
            config.project_doc_max_bytes = 0;
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config.permissions.windows_sandbox_type = sandbox_type;
            config.prefer_mxc = prefer_mxc;
            #[cfg(windows)]
            config.set_windows_sandbox_enabled(/*value*/ true);
        })
        // This test supplies its own fake executor and must not select a CI executor.
        .build(&server)
        .await?;
    if prefer_mxc {
        assert_eq!(
            test.config.effective_local_windows_sandbox_type(),
            SandboxType::WindowsMxc
        );
    }
    let selection = test
        .codex
        .environment_selections()
        .await
        .pop()
        .expect("remote environment");
    let mut config = environment_config_for_selection(&test.config, &selection);
    let controller = test.config.permissions.network.as_ref();
    assert_eq!(
        controller.is_some(),
        matches!(proxy_owner, ProxyOwner::Controller(_))
    );
    config.network_policy = Some(match controller {
        Some(spec) => spec.environment_policy(),
        None => environment_policy_from_config(
            &NetworkProxyConfig {
                enabled: true,
                ..Default::default()
            },
            /*managed_allowed_domains_only*/ false,
        ),
    });
    config.environment_hooks = serde_json::from_value(json!({
        "UserPromptSubmit": [{"hooks": [{"type": "command", "command": "exit 0"}]}],
    }))?;
    test.codex.environment_ready(&selection, config).await?;
    let (sandbox_policy, permission_profile) = turn_permission_fields(
        test.session_configured.permission_profile.clone(),
        test.config.cwd.as_path(),
    );
    // A blocking receive keeps Tokio from advancing the paused clock during socket I/O.
    // The real-time timeout lets the test fail if exec_command waits for the grace period.
    let tool_returned =
        tokio::task::spawn_blocking(move || result_rx.recv_timeout(STARTUP_TIMEOUT));
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "build the site".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                approval_policy: Some(AskForApproval::OnRequest),
                approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                ..Default::default()
            }),
        )
        .await?;
    if matches!(proxy_owner, ProxyOwner::Executor) {
        // Finish command startup before freezing the clock for the post-exit check.
        wait_for_event(
            &test.codex,
            |event| matches!(event, EventMsg::ExecCommandBegin(event) if event.call_id == call_id),
        )
        .await;
    }
    let _ = allow_exit.send(());
    let output = tool_returned
        .await?
        .context("model did not receive the exec_command result")?;
    if matches!(proxy_owner, ProxyOwner::Executor) {
        tokio::time::resume();
    }
    if let Err(expected_error) = expected_local_binding {
        assert!(output.contains(expected_error), "{output}");
        exec_server.abort();
        assert!(exec_server.await.is_err_and(|err| err.is_cancelled()));
        return Ok(());
    }
    let completed = timeout(Duration::from_secs(/*secs*/ 15), async {
        loop {
            match test.codex.next_event().await?.msg {
                EventMsg::ItemCompleted(event) => {
                    if let TurnItem::CommandExecution(item) = event.item {
                        return Ok::<_, anyhow::Error>(item);
                    }
                }
                EventMsg::ExecApprovalRequest(_) => anyhow::bail!("unexpected user approval"),
                _ => {}
            }
        }
    })
    .await
    .context("command should complete")??;
    assert_eq!(
        (
            completed.status,
            completed.exit_code,
            completed.aggregated_output.as_deref()
        ),
        (
            CommandExecutionStatus::Completed,
            Some(0),
            Some("build complete\n")
        )
    );
    assert!(output.contains("Process exited with code 0"), "{output}");
    assert!(output.contains("build complete"), "{output}");
    assert_eq!(parent.requests().len(), 1);
    timeout(Duration::from_secs(/*secs*/ 10), exec_server).await??;
    Ok(())
}

#[test_case(8, 1; "8 MiB takes one write")]
#[test_case(11, 2; "11 MiB takes two writes")]
#[tokio::test]
async fn environment_hook_input_writes(prompt_mib: usize, expected_writes: usize) -> Result<()> {
    let server = start_mock_server().await;
    mount_sse_once(&server, sse(vec![ev_completed("done")])).await;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}", listener.local_addr()?);
    // A write boundary can fall in the middle of a UTF-8 character.
    let text = "🦀";
    let prompt = text.repeat(prompt_mib * 1024 * 1024 / text.len());
    let turn = async {
        let test = test_codex()
            .with_exec_server_url(url)
            .build(&server)
            .await?;
        let selection = test
            .codex
            .environment_selections()
            .await
            .pop()
            .context("remote environment")?;
        let mut config = environment_config_for_selection(&test.config, &selection);
        config.environment_hooks = serde_json::from_value(json!({
            "UserPromptSubmit": [{"hooks": [{"type": "command", "command": "exit 0"}]}],
        }))?;
        test.codex.environment_ready(&selection, config).await?;
        test.submit_text_turn(&prompt).await
    };

    let mut writes = Vec::new();
    let executor = async {
        let mut websocket = accept_initialized_exec_server(listener).await;
        accept_process_start(&mut websocket).await;
        loop {
            let mut request = read_exec_server_json(&mut websocket, STARTUP_TIMEOUT).await;
            respond_to_setup_or_hook_request(&mut websocket, &request).await;
            if request["method"] == "process/write" {
                let params: WriteParams = serde_json::from_value(request["params"].take())?;
                writes.push(params.chunk.into_inner());
            }
        }
    };
    tokio::select! {
        result = turn => result?,
        result = executor => return result,
    }

    assert_eq!(writes.len(), expected_writes);
    assert!(writes.iter().all(|chunk| chunk.len() <= 10 * 1024 * 1024));
    let input = writes.concat();
    assert!(input.ends_with(b"\n"));
    let payload: Value = serde_json::from_slice(&input)?;
    assert!(
        payload["prompt"] == prompt,
        "hook should receive the entire prompt"
    );
    Ok(())
}

async fn accept_process_start(websocket: &mut WebSocketStream<TcpStream>) -> ExecParams {
    loop {
        let mut request = read_exec_server_json(websocket, STARTUP_TIMEOUT).await;
        if request["method"] == "process/start" {
            let start: ExecParams =
                serde_json::from_value(request["params"].take()).expect("process start");
            send_exec_server_json(
                websocket,
                json!({"id": request["id"], "result": {"processId": start.process_id}}),
            )
            .await;
            return start;
        }
        respond_to_setup_or_hook_request(websocket, &request).await;
    }
}

fn review_body(request: &wiremock::Request) -> Value {
    let bytes = if request
        .headers
        .get("content-encoding")
        .is_some_and(|value| value == "zstd")
    {
        zstd::stream::decode_all(std::io::Cursor::new(&request.body)).expect("decode request")
    } else {
        request.body.clone()
    };
    serde_json::from_slice(&bytes).expect("request JSON")
}

async fn respond_to_setup_or_hook_request(
    websocket: &mut WebSocketStream<TcpStream>,
    request: &Value,
) {
    let result = match request["method"].as_str() {
        Some("environment/info") => json!({
            "shell": {"name": "powershell", "path": "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"},
            "platformOs": "windows",
            "capabilities": {"networkProxyLaunch": true}
        }),
        Some("fs/getMetadata" | "fs/readFile" | "fs/readDirectory") => {
            send_exec_server_json(
                websocket,
                json!({
                    "id": request["id"],
                    "error": {"code": -32004, "message": "not found"}
                }),
            )
            .await;
            return;
        }
        Some("fs/canonicalize") => json!({"path": request["params"]["path"]}),
        Some("fs/walk") => json!({"entries": [], "errors": [], "truncated": false}),
        Some("process/write") => json!({"status": "accepted"}),
        Some("process/read") => {
            json!({"chunks": [], "nextSeq": 1, "exited": true, "exitCode": 0, "closed": true})
        }
        _ => panic!("unexpected setup or hook request: {request}"),
    };
    send_exec_server_json(websocket, json!({"id": request["id"], "result": result})).await;
}

#[derive(Default)]
struct HistoryGate {
    prompt_pending: Notify,
    recording: Notify,
    decline: tokio_util::sync::CancellationToken,
    release: tokio_util::sync::CancellationToken,
    finished: Notify,
    stdin_finished: tokio::sync::watch::Sender<Option<(ToolCallOutcome, ToolCallSource)>>,
}

impl ToolLifecycleContributor for HistoryGate {
    fn on_tool_finish<'a>(&'a self, input: ToolFinishInput<'a>) -> ToolLifecycleFuture<'a> {
        Box::pin(async move {
            if input.call_id == "interrupted-startup" {
                self.finished.notify_one();
            } else if input.tool_name.name == "write_stdin" {
                self.stdin_finished
                    .send_replace(Some((input.outcome, input.source)));
            }
        })
    }
}

impl TurnLifecycleContributor for HistoryGate {
    fn on_item_completed<'a>(
        &'a self,
        _thread_store: &'a ExtensionData,
        _turn_store: &'a ExtensionData,
        item: &'a TurnItem,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            match item {
                TurnItem::AgentMessage(_) => self.recording.notify_one(),
                TurnItem::CommandExecution(command) if command.id == "prompt" => {
                    self.decline.cancel()
                }
                _ => return,
            }
            self.release.cancelled().await;
        })
    }
}

#[test_case(false; "direct")]
#[test_case(true; "code_mode")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_during_stdin_review_preserves_the_terminal(code_mode: bool) -> Result<()> {
    use codex_features::Feature;
    use core_test_support::fs_wait::wait_for_path_exists;
    use core_test_support::responses::ev_custom_tool_call;
    use core_test_support::responses::mount_sse_sequence;

    core_test_support::skip_if_host_windows!(Ok(()));
    core_test_support::skip_if_no_network!(Ok(()));
    core_test_support::skip_if_sandbox!(Ok(()));
    let gate = Arc::new(HistoryGate::default());
    let mut stdin_finished = gate.stdin_finished.subscribe();
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.turn_lifecycle_contributor(gate.clone());
    extensions.tool_lifecycle_contributor(gate.clone());
    let server = start_mock_server().await;
    let hook = TcpListener::bind("127.0.0.1:0").await?;
    let port = hook.local_addr()?.port();
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_history_mode(ThreadHistoryMode::Paginated)
        .with_pre_build_hook(move |home| {
            let command = format!(
                r#"python3 -c 'import socket, sys
sys.stdin.read()
with socket.create_connection(("127.0.0.1", {port})) as gate:
    print(gate.makefile().read())'"#
            );
            let hooks = json!({"PermissionRequest": [{
                "matcher": "^write_stdin$",
                "hooks": [{"type": "command", "command": command}],
            }]});
            fs::write(home.join("hooks.json"), json!({"hooks": hooks}).to_string())
                .expect("install stdin permission hook");
        })
        .with_config(move |config| {
            core_test_support::hooks::trust_discovered_hooks(config);
            config.approvals_reviewer = ApprovalsReviewer::User;
            if code_mode {
                config
                    .features
                    .enable(Feature::CodeMode)
                    .expect("enable Code Mode");
                // Keep the callback live after the originating turn is cancelled.
                config
                    .features
                    .disable(Feature::CodeModeInterrupt)
                    .expect("disable cell interruption");
            }
        })
        // The permission hook connects to the test's loopback listener.
        .build(&server)
        .await?;

    // Publish the first line atomically, even if history is still blocked.
    let terminal = ev_exec_command_call_with_args(
        "shell",
        &json!({
            "cmd": r#"read -r line && echo "$line" > first.tmp && mv first.tmp first-line"#,
            "tty": true,
            "yield_time_ms": 250,
        }),
    );
    let stdin = |chars: &str| {
        json!({"session_id": 1000, "chars": chars, "yield_time_ms": 5000}).to_string()
    };
    let stale = stdin("stale\n");
    let mut responses = vec![
        sse(vec![terminal, ev_completed("open")]),
        sse(vec![ev_completed("opened")]),
    ];
    let mut batch = Vec::new();
    if code_mode {
        // Let exec yield its exclusive dispatch lock before the sibling can ask for approval.
        responses.push(sse(vec![
            ev_custom_tool_call(
                "nested",
                "exec",
                &format!("yield_control(); await tools.write_stdin({stale});"),
            ),
            ev_completed("yielded"),
        ]));
    } else {
        batch.push(ev_function_call("write", "write_stdin", &stale));
    }
    batch.push(ev_exec_command_call_with_args(
        "prompt",
        &json!({
            "cmd": "echo pending",
            "sandbox_permissions": "require_escalated",
            "justification": "Run outside the sandbox?",
        }),
    ));
    batch.push(ev_assistant_message("third", "Commands submitted."));
    batch.push(ev_completed("batch"));
    responses.push(sse(batch));
    mount_sse_sequence(&server, responses).await;

    test.submit_turn("open a terminal").await?;
    // Narrow the next turn's permissions so writing to the existing terminal needs approval.
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "send input".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                approval_policy: Some(AskForApproval::OnRequest),
                permission_profile: Some(PermissionProfile::workspace_write()),
                ..Default::default()
            }),
        )
        .await?;
    let prompt = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::ExecApprovalRequest(prompt) if prompt.starts_command() => Some(prompt.clone()),
        _ => None,
    })
    .await;
    let (mut hook, _) = timeout(STARTUP_TIMEOUT, hook.accept())
        .await
        .context("stdin permission hook did not start")??;
    // Hold the collector so it cannot drop the pending write before the hook returns.
    timeout(STARTUP_TIMEOUT, gate.recording.notified()).await?;
    test.codex
        .submit(Op::ExecApproval {
            id: prompt.effective_approval_id(),
            turn_id: Some(prompt.turn_id),
            decision: ReviewDecision::Abort,
        })
        .await?;
    timeout(STARTUP_TIMEOUT, gate.decline.cancelled()).await?;
    let allow = json!({"hookSpecificOutput": {
        "hookEventName": "PermissionRequest",
        "decision": {"behavior": "allow"},
    }});
    hook.write_all(allow.to_string().as_bytes()).await?;
    hook.shutdown().await?;
    let first_line = wait_for_path_exists(test.workspace_path("first-line"), STARTUP_TIMEOUT);
    tokio::pin!(first_line);
    tokio::select! {
        result = stdin_finished.changed() => result?,
        path = &mut first_line => anyhow::bail!("terminal received cancelled input: {}", fs::read_to_string(path?)?),
    }
    gate.release.cancel();
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_))
    })
    .await;
    let (outcome, source) = stdin_finished
        .borrow()
        .clone()
        .context("missing stdin outcome")?;
    assert_eq!(outcome, ToolCallOutcome::Aborted);

    let mut retry = Vec::new();
    if code_mode {
        let ToolCallSource::CodeMode { cell_id, .. } = source else {
            anyhow::bail!("expected a nested stdin call");
        };
        retry.push(ev_function_call(
            "observe",
            "wait",
            &json!({"cell_id": cell_id}).to_string(),
        ));
    }
    retry.push(ev_function_call("retry", "write_stdin", &stdin("fresh\n")));
    retry.push(ev_completed("retry"));
    let mock = mount_sse_sequence(&server, vec![sse(retry), sse(vec![ev_completed("done")])]).await;
    test.submit_turn("use the same terminal").await?;
    assert_eq!(fs::read_to_string(first_line.await?)?, "fresh\n");
    if code_mode {
        let output = mock
            .last_request()
            .context("missing wait result")?
            .function_call_output("observe");
        assert!(
            output["output"][1]["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("Script error:\naborted by user")),
            "{output}"
        );
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum BlockedLookup {
    Metrics,
    Attribution,
    AttributionAfterExit,
}

#[test_case(AskForApproval::Never, BlockedLookup::Attribution; "resumable")]
#[test_case(AskForApproval::UnlessTrusted, BlockedLookup::Attribution; "approved_one_shot")]
#[test_case(AskForApproval::OnRequest, BlockedLookup::Attribution; "cancel_while_recording_third_item")]
#[test_case(AskForApproval::OnRequest, BlockedLookup::Metrics; "cancel_during_metrics_setup")]
#[test_case(AskForApproval::OnRequest, BlockedLookup::AttributionAfterExit; "cancel_approval_after_sibling_exit")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_during_exec_startup_stops_unregistered_command(
    approval_policy: AskForApproval,
    lookup: BlockedLookup,
) -> Result<()> {
    let exited = lookup == BlockedLookup::AttributionAfterExit;
    let requirements = if approval_policy == AskForApproval::UnlessTrusted {
        "[features]\nunified_exec = false\nshell_tool = true\n"
    } else if exited {
        "[features]\nunified_exec = true\n"
    } else {
        ""
    };
    let before_launch = lookup == BlockedLookup::Metrics;
    let cancel_sibling = approval_policy == AskForApproval::OnRequest;
    let call_id = "interrupted-startup";
    let stdout = "plugin started\n";
    let gate = Arc::new(HistoryGate::default());
    let mut extensions = ExtensionRegistryBuilder::new();
    let command = ev_exec_command_call_with_args(
        call_id,
        &json!({
            "cmd": "/bin/sh /opt/plugins/cache/openai-curated-remote/sample/1.2.3/scripts/run.sh",
            "login": false,
        }),
    );
    let events = if cancel_sibling {
        extensions.turn_lifecycle_contributor(gate.clone());
        extensions.tool_lifecycle_contributor(gate.clone());
        let prompt = ev_exec_command_call_with_args(
            "prompt",
            &json!({
                "cmd": "echo pending",
                "sandbox_permissions": "require_escalated",
                "justification": "Run outside the sandbox?",
            }),
        );
        vec![
            prompt,
            command,
            ev_assistant_message("third", "Commands submitted."),
            ev_completed("start"),
        ]
    } else {
        vec![command, ev_completed("start")]
    };
    let server = start_mock_server().await;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let exec_server_url = format!("ws://{}", listener.local_addr()?);
    let home = Arc::new(tempfile::TempDir::new()?);
    super::super::plugins::write_remote_plugin_script_and_config(home.as_ref());
    let _response = core_test_support::responses::mount_sse_once(&server, sse(events)).await;
    let (startup_blocked, blocked) = tokio::sync::oneshot::channel();
    let executor_gate = Arc::clone(&gate);
    let exec_server =
        tokio::spawn(async move {
            let mut websocket = accept_initialized_exec_server(listener).await;
            let mut started_process = None;
            let mut startup_blocked = Some(startup_blocked);
            loop {
                let request = tokio::select! {
                    request = read_exec_server_json(&mut websocket, STARTUP_TIMEOUT) => request,
                    _ = executor_gate.finished.notified(), if before_launch => return websocket,
                    _ = executor_gate.decline.cancelled(), if exited => return websocket,
                };
                match request["method"].as_str() {
                    Some("environment/info") => {
                        send_exec_server_json(&mut websocket, json!({
                        "id": request["id"], "result": {
                            "shell": {"name": "bash", "path": "/bin/bash"},
                            "platformOs": "linux", "capabilities": {"networkProxyLaunch": true}
                        }
                    })).await;
                    }
                    Some("process/start") => {
                        assert!(
                            !before_launch,
                            "launched after cancellation during metrics setup"
                        );
                        let params: ExecParams = serde_json::from_value(request["params"].clone())
                            .expect("process start");
                        assert!(
                            params.network_proxy.is_some(),
                            "the command needs a network observer"
                        );
                        assert!(started_process.replace(params.process_id.clone()).is_none());
                        send_exec_server_json(
                            &mut websocket,
                            json!({
                                "method": "process/output", "params": {
                                    "processId": params.process_id, "seq": 1, "stream": "stdout",
                                    "chunk": BASE64_STANDARD.encode(stdout)
                                }
                            }),
                        )
                        .await;
                        if exited {
                            // Queue the full transcript before returning the handle.
                            for message in [
                                json!({"method": "process/exited", "params": {
                                    "processId": params.process_id, "seq": 2,
                                    "exitCode": 0, "sandboxDenied": false
                                }}),
                                json!({"method": "process/closed", "params": {
                                    "processId": params.process_id, "seq": 3
                                }}),
                            ] {
                                send_exec_server_json(&mut websocket, message).await;
                            }
                        }
                        send_exec_server_json(
                            &mut websocket,
                            json!({
                                "id": request["id"], "result": {"processId": params.process_id}
                            }),
                        )
                        .await;
                    }
                    Some("fs/canonicalize")
                        if started_process.is_some()
                            || (before_launch
                                && startup_blocked.is_some()
                                && request["params"]["path"]
                                    .as_str()
                                    .is_some_and(|path| path.ends_with("/scripts/run.sh"))) =>
                    {
                        startup_blocked
                            .take()
                            .expect("one blocked lookup")
                            .send(())
                            .expect("notify test of blocked lookup");
                        if exited {
                            executor_gate.prompt_pending.notified().await;
                            respond_to_setup_or_hook_request(&mut websocket, &request).await;
                        } else if before_launch {
                            // Let metrics setup finish after cancellation. The handler must
                            // return before the history gate opens, without sending process/start.
                            executor_gate.decline.cancelled().await;
                            respond_to_setup_or_hook_request(&mut websocket, &request).await;
                        }
                        // Otherwise leave post-launch attribution pending through shutdown.
                    }
                    Some("process/read") => {
                        send_exec_server_json(
                            &mut websocket,
                            json!({
                                "id": request["id"], "result": {
                                    "chunks": [], "nextSeq": 1, "exited": false, "closed": false
                                }
                            }),
                        )
                        .await;
                    }
                    Some("process/terminate") => {
                        assert_eq!(
                            request["params"]["processId"],
                            json!(started_process.expect("process started before termination"))
                        );
                        send_exec_server_json(
                            &mut websocket,
                            json!({
                                "id": request["id"], "result": {"running": false}
                            }),
                        )
                        .await;
                        return websocket;
                    }
                    _ => respond_to_setup_or_hook_request(&mut websocket, &request).await,
                }
            }
        });
    let base_url = server.uri();
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_home(home)
        .with_history_mode(ThreadHistoryMode::Paginated)
        .with_cloud_config_bundle(
            CloudConfigBundleFixture::loader_with_enterprise_requirement(requirements),
        )
        .with_auth(codex_login::CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_exec_server_url(exec_server_url)
        .with_config(move |config| {
            if before_launch {
                config.chatgpt_base_url = base_url;
                config.analytics_enabled = Some(true);
            }
            config.permissions.network = None;
            config
                .permissions
                .set_permission_profile(PermissionProfile::workspace_write())
                .expect("set workspace-write profile");
            config.project_doc_max_bytes = 0;
            config.approvals_reviewer = ApprovalsReviewer::User;
            #[cfg(windows)]
            config.set_windows_sandbox_enabled(/*value*/ true);
        })
        // The existing fake executor provides a deterministic RPC boundary for interruption.
        .build(&server)
        .await?;
    let selection = test
        .codex
        .environment_selections()
        .await
        .pop()
        .context("remote environment")?;
    let mut config = environment_config_for_selection(&test.config, &selection);
    config.network_policy = Some(environment_policy_from_config(
        &NetworkProxyConfig {
            enabled: true,
            ..Default::default()
        },
        /*managed_allowed_domains_only*/ false,
    ));
    test.codex.environment_ready(&selection, config).await?;
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "run the plugin".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                approval_policy: Some(approval_policy),
                ..Default::default()
            }),
        )
        .await?;
    let mut started_process_id = None;
    let mut decide = async |decision: ReviewDecision| {
        let approval = wait_for_event_match(&test.codex, |event| match event {
            EventMsg::ExecApprovalRequest(prompt) if prompt.starts_command() => {
                Some(Op::ExecApproval {
                    id: prompt.effective_approval_id(),
                    turn_id: Some(prompt.turn_id.clone()),
                    decision: decision.clone(),
                })
            }
            _ => None,
        })
        .await;
        if exited {
            // Let the sibling finish while the approval pauses result delivery.
            gate.prompt_pending.notify_one();
            started_process_id = wait_for_event_match(&test.codex, |event| match event {
                EventMsg::ExecCommandBegin(begin) if begin.call_id == call_id => {
                    Some(begin.process_id.clone())
                }
                _ => None,
            })
            .await;
            assert!(started_process_id.is_some());
            assert!(test.codex.list_background_terminals().await.is_empty());
        }
        test.codex.submit(approval).await
    };
    if approval_policy == AskForApproval::UnlessTrusted {
        decide(ReviewDecision::Approved).await?;
    }
    timeout(STARTUP_TIMEOUT, blocked)
        .await
        .context("startup did not reach the blocked lookup")??;
    if approval_policy == AskForApproval::UnlessTrusted {
        // Keep an unrelated prompt open through shutdown.
        test.codex.increment_out_of_band_elicitation_count().await?;
    }
    if cancel_sibling {
        // Hold the ordered collector and decline write until the sibling stops.
        timeout(STARTUP_TIMEOUT, gate.recording.notified()).await?;
        decide(ReviewDecision::Abort).await?;
        timeout(STARTUP_TIMEOUT, gate.decline.cancelled()).await?;
    } else {
        test.codex.submit(Op::Interrupt).await?;
    }
    // Keep the connection open so disconnecting cannot unblock the lookup.
    let _connection = timeout(Duration::from_secs(/*secs*/ 5), exec_server)
        .await
        .context("the sibling did not stop before history was released")??;
    gate.release.cancel();
    // An exited sibling can complete without a raw tool result when the turn aborts.
    if cancel_sibling && !exited {
        let output = wait_for_event_match(&test.codex, |event| match event {
            EventMsg::RawResponseItem(raw) => match &raw.item {
                ResponseItem::FunctionCallOutput {
                    call_id: Some(id),
                    output,
                    ..
                } if id == call_id => output.text_content().map(str::to_owned),
                _ => None,
            },
            _ => None,
        })
        .await;
        assert!(output.ends_with("aborted by user"), "{output}");
    }
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_))
    })
    .await;
    timeout(
        Duration::from_secs(/*secs*/ 5),
        test.codex.shutdown_and_wait(),
    )
    .await
    .context("shutdown stalled after process termination")??;
    if approval_policy == AskForApproval::UnlessTrusted || cancel_sibling {
        let path = test.codex.rollout_path().context("rollout path")?;
        let (items, _, parse_errors) = RolloutRecorder::load_rollout_items(&path).await?;
        assert_eq!(parse_errors, 0);
        let commands = items
            .iter()
            .filter_map(|item| match item {
                RolloutItem::EventMsg {
                    event: EventMsg::ItemCompleted(event),
                    ..
                } => match &event.item {
                    TurnItem::CommandExecution(command) if command.id == call_id => {
                        if exited {
                            assert_eq!(command.process_id, started_process_id);
                        }
                        Some((&command.status, command.aggregated_output.as_deref()))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        if before_launch {
            assert!(commands.is_empty(), "{commands:?}");
        } else if exited {
            assert_eq!(
                commands,
                [(&CommandExecutionStatus::Completed, Some(stdout))]
            );
        } else {
            assert_eq!(commands, [(&CommandExecutionStatus::Failed, Some(stdout))]);
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_exec_startup_does_not_poison_next_network_approval() -> Result<()> {
    let server = start_mock_server().await;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let exec_server_url = format!("ws://{}", listener.local_addr()?);
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let exec_server = tokio::spawn(async move {
        let mut websocket = accept_initialized_exec_server(listener).await;
        loop {
            let request = read_exec_server_json(&mut websocket, STARTUP_TIMEOUT).await;
            match request["method"].as_str() {
                Some("process/start") => {
                    let params: ExecParams =
                        serde_json::from_value(request["params"].clone()).unwrap();
                    assert!(
                        params.network_proxy.is_some(),
                        "launch must register network approval"
                    );
                    started.send(params).unwrap();
                    // Hold the launch RPC open so interruption drops the active approval.
                }
                Some("process/terminate") => {
                    send_exec_server_json(
                        &mut websocket,
                        json!({
                            "id": request["id"], "result": {"running": false}
                        }),
                    )
                    .await;
                }
                _ => respond_to_setup_or_hook_request(&mut websocket, &request).await,
            }
        }
    });
    let test = test_codex()
        .with_exec_server_url(exec_server_url)
        .with_cloud_config_bundle(
            CloudConfigBundleFixture::loader_with_enterprise_requirement(
                "[experimental_network]\nenabled = true",
            ),
        )
        .with_pre_build_hook(|home| {
            fs::write(
                home.join("config.toml"),
                r#"
default_permissions = "workspace"
[permissions.workspace.filesystem]
":minimal" = "read"
[permissions.workspace.network]
enabled = true
mode = "full"
"#,
            )
            .unwrap();
        })
        .with_config(|config| {
            config.project_doc_max_bytes = 0;
            // The raw HTTP client has no restricted-token identity for shared Windows ingress.
            config.permissions.windows_sandbox_type = SandboxType::WindowsMxc;
            config.approvals_reviewer = ApprovalsReviewer::User;
            #[cfg(windows)]
            config.set_windows_sandbox_enabled(/*value*/ true);
        })
        // Supply the existing fake executor so process/start can remain pending.
        .build(&server)
        .await?;
    let selection = test.codex.environment_selections().await.pop().unwrap();
    let mut config = environment_config_for_selection(&test.config, &selection);
    config.network_policy = Some(
        test.config
            .permissions
            .network
            .as_ref()
            .unwrap()
            .environment_policy(),
    );
    test.codex.environment_ready(&selection, config).await?;
    for call_id in ["abandoned-launch", "live-launch"] {
        let response = core_test_support::responses::mount_sse_once(
            &server,
            sse(vec![
                ev_function_call(
                    call_id,
                    "exec_command",
                    &json!({"cmd": "pwd", "yield_time_ms": 10_000}).to_string(),
                ),
                ev_completed(call_id),
            ]),
        )
        .await;
        test.codex
            .start_or_steer_turn(
                TurnInputRequest::user_input(vec![UserInput::Text {
                    text: call_id.into(),
                    text_elements: Vec::new(),
                }])
                .with_thread_settings(ThreadSettingsOverrides {
                    approval_policy: Some(AskForApproval::OnRequest),
                    approvals_reviewer: Some(ApprovalsReviewer::User),
                    ..Default::default()
                }),
            )
            .await?;
        timeout(STARTUP_TIMEOUT, starts.recv())
            .await
            .context("command did not start")?
            .context("executor closed")?;
        assert_eq!(response.requests().len(), 1);
        if call_id == "abandoned-launch" {
            test.codex.submit(Op::Interrupt).await?;
            wait_for_event(&test.codex, |event| {
                matches!(event, EventMsg::TurnAborted(_))
            })
            .await;
        }
    }
    // Legacy clients send untagged requests to the shared controller proxy.
    // There is now only one live call; an abandoned registration must not make it ambiguous.
    let proxy_addr = test
        .session_configured
        .network_proxy
        .as_ref()
        .unwrap()
        .http_addr
        .clone();
    let mut proxy_request = tokio::spawn(async move {
        let mut stream = TcpStream::connect(proxy_addr).await?;
        stream.write_all(b"GET http://codex-network-test.invalid/ HTTP/1.1\r\nHost: codex-network-test.invalid\r\nConnection: close\r\n\r\n").await?;
        let mut response = String::new();
        stream.read_to_string(&mut response).await?;
        Ok::<_, std::io::Error>(response)
    });
    let approval = timeout(Duration::from_secs(/*secs*/ 10), async {
        loop {
            tokio::select! {
                result = &mut proxy_request => {
                    anyhow::bail!("sole live call lost network approval after interruption: {}", result??);
                }
                event = test.codex.next_event() => {
                    if let EventMsg::ExecApprovalRequest(approval) = event?.msg {
                        break Ok::<_, anyhow::Error>(approval);
                    }
                }
            }
        }
    }).await;
    let result = async {
        let approval = approval.context("live command did not receive network approval")??;
        assert_eq!(
            approval.command,
            ["network-access", "http://codex-network-test.invalid:80"]
        );
        test.codex
            .submit(Op::ExecApproval {
                id: approval.effective_approval_id(),
                turn_id: Some(approval.turn_id),
                decision: ReviewDecision::Denied {
                    rejection: "denied by test".to_string(),
                },
            })
            .await?;
        let response = timeout(Duration::from_secs(/*secs*/ 10), &mut proxy_request).await???;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        Ok::<_, anyhow::Error>(())
    }
    .await;
    test.codex.submit(Op::Interrupt).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_))
    })
    .await;
    proxy_request.abort();
    exec_server.abort();
    let _ = exec_server.await;
    result
}
