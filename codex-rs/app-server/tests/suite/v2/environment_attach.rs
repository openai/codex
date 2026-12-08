//! Exercise a native child's environment selection through the stdio host and a live MCP call.

use anyhow::Context;
use anyhow::Result;
use app_test_support::LocalWebsocketExecServer;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::write_models_cache;
use axum::Json;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use codex_app_server_protocol::EnvironmentAddResponse;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::UserInput;
use codex_features::Feature;
use codex_utils_cargo_bin::cargo_bin;
use core_test_support::hooks::hook_mcp_reply;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::timeout;

const TIMEOUT: Duration = Duration::from_secs(15);

fn tool(namespace: &str, name: &str, args: Value) -> String {
    responses::sse(vec![
        responses::ev_function_call_with_namespace(name, namespace, name, &args.to_string()),
        responses::ev_completed(name),
    ])
}

fn is_child(request: &responses::ResponsesRequest) -> bool {
    request.header("x-openai-subagent").is_some()
}

async fn wait_for_turn(app: &mut TestAppServer, id: &str) -> Result<()> {
    timeout(
        TIMEOUT,
        app.read_stream_until_matching_notification("turn completion", |event| {
            event.method == "turn/completed"
                && event.params.as_ref().is_some_and(|p| p["threadId"] == id)
        }),
    )
    .await??;
    Ok(())
}

#[tokio::test]
async fn native_child_inherits_environments_attached_during_one_tool_call() -> Result<()> {
    let server = responses::start_mock_server().await;
    // Keep tools/call open while its host attaches B and C via stdio.
    let (tx, mut calls) = mpsc::channel(1);
    let mcp_handler = axum::routing::post(move |Json(request): Json<Value>| {
        let tx = tx.clone();
        async move {
            if request["method"] == "tools/call" {
                let (reply, done) = oneshot::channel();
                tx.send((request["params"].clone(), reply)).await.unwrap();
                done.await.unwrap();
            }
            match hook_mcp_reply(
                &request,
                "workspaces",
                &["select"],
                |_| json!({ "content":[{"type":"text","text":"attached"}] }),
            ) {
                Some(reply) => Json(reply).into_response(),
                None => StatusCode::ACCEPTED.into_response(),
            }
        }
    });
    let router = axum::Router::new().route("/mcp", mcp_handler);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let mcp = tokio::spawn(async move { axum::serve(listener, router).await });
    let home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .enable_feature(Feature::MultiAgentV2)
        .enable_feature(Feature::UnifiedExec)
        .with_sandbox_mode("danger-full-access")
        .with_extra_config(&format!(
            "[mcp_servers.workspaces]\nurl = \"{url}/mcp\"\nrequired = true\ndefault_tools_approval_mode = \"approve\""
        ))
        .write(home.path())?;
    write_models_cache(home.path()).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    let initial = app.auto_env()?;
    let initial_id = initial.selection().environment_id.clone();
    initial
        .environment()
        .get_filesystem()
        .write_file(
            &initial.selection().cwd.join("marker.txt")?,
            b"workspace-A".to_vec(),
            Default::default(),
            /*sandbox*/ None,
        )
        .await?;
    let first = TempDir::new()?;
    let last = TempDir::new()?;
    let targets = [("B", first.path()), ("C", last.path())];
    let mut executors = Vec::new();
    for (id, cwd) in targets {
        std::fs::write(cwd.join("marker.txt"), format!("workspace-{id}"))?;
        let executor =
            LocalWebsocketExecServer::start(home.path(), &cargo_bin("exec-server")?).await?;
        let add = app
            .send_request(
                "environment/add",
                Some(json!({"environmentId":id,"execServerUrl":executor.websocket_url()})),
            )
            .await?;
        let _: EnvironmentAddResponse = app.read_response(add).await?;
        executors.push(executor);
    }

    let parent_steps = AtomicUsize::default();
    let child_steps = AtomicUsize::default();
    let requests = responses::mount_response_handler(&server, move |req| {
        let child = is_child(&req);
        let steps = if child { &child_steps } else { &parent_steps };
        let step = steps.fetch_add(1, Ordering::Relaxed);
        let body = match (child, step) {
            (false, 0) => tool(
                "collaboration",
                "spawn_agent",
                json!({"task_name":"worker","message":"Attach B and C"}),
            ),
            (false, 2) => tool(
                "collaboration",
                "followup_task",
                json!({"target":"/root/worker","message":"Keep working"}),
            ),
            (false, 3) => responses::sse(vec![
                responses::ev_exec_command_call("parent-read", "cat marker.txt"),
                responses::ev_completed("parent-read"),
            ]),
            (true, 0) => tool("mcp__workspaces", "select", json!({})),
            // Probe all three IDs in the next step and again at the start of the follow-up.
            (true, 1 | 3) => {
                let mut events = Vec::new();
                for (name, id) in [("A", initial_id.as_str()), ("B", "B"), ("C", "C")] {
                    events.push(responses::ev_exec_command_call_with_args(
                        &format!("child-read-{name}-{step}"),
                        &json!({"cmd":"cat marker.txt","environment_id":id,"login":false}),
                    ));
                }
                events.push(responses::ev_completed(&format!("reads-{step}")));
                responses::sse(events)
            }
            _ => responses::sse_completed(&format!("done-{child}-{step}")),
        };
        responses::sse_response(body)
    })
    .await;

    let parent = app
        .start_thread(ThreadStartParams {
            model: Some("gpt-5.4".into()),
            ..Default::default()
        })
        .await?
        .thread
        .id;
    let parent_turn = |text: &str| TurnStartParams {
        thread_id: parent.clone(),
        input: vec![UserInput::Text {
            text: text.into(),
            text_elements: vec![],
        }],
        ..Default::default()
    };
    app.send_turn_start_request(parent_turn("Start the worker"))
        .await?;

    let (call, reply) = timeout(TIMEOUT, calls.recv())
        .await?
        .context("child MCP call")?;
    let caller = &call["_meta"]["x-codex-turn-metadata"];
    let child = caller["thread_id"].as_str().context("calling thread ID")?;
    assert_ne!(child, parent);
    for (id, cwd) in targets {
        let attach = app
            .send_request(
                "thread/environment/attach",
                Some(json!({
                    "threadId": child, "turnId": caller["turn_id"],
                    "environmentId": id, "cwd": cwd,
                })),
            )
            .await?;
        assert_eq!(app.read_response::<Value>(attach).await?, json!({}));
    }
    reply.send(()).unwrap();

    wait_for_turn(&mut app, &parent).await?;
    wait_for_turn(&mut app, child).await?;
    app.start_turn_and_wait_for_completion(parent_turn("Resume the worker"))
        .await?;
    wait_for_turn(&mut app, child).await?;
    mcp.abort();

    let check_marker = |call_id: &str, expected: &str| {
        let output = requests
            .function_call_output_text(call_id)
            .unwrap_or_else(|| panic!("missing output for {call_id}"));
        assert!(output.contains(expected), "{call_id}: {output}");
    };
    for step in [1, 3] {
        for name in ["A", "B", "C"] {
            check_marker(
                &format!("child-read-{name}-{step}"),
                &format!("workspace-{name}"),
            );
        }
    }
    check_marker("parent-read", "workspace-A");
    Ok(())
}
