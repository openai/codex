//! Exercise negotiated MCP Tasks through the public app-server API.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ThreadStartParams;
use codex_features::Feature;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use rmcp::model::TASKS_EXTENSION_ID;
use serde_json::Value;
use serde_json::json;
use tempfile::TempDir;
use wiremock::Mock;
use wiremock::Request;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_stays_on_the_original_mcp_tool_item() -> Result<()> {
    use app_test_support::create_final_assistant_message_sse_response;
    use codex_app_server_protocol::JSONRPCMessage;
    use codex_app_server_protocol::McpToolCallProgressNotification;
    use codex_app_server_protocol::TurnStartParams;
    use codex_app_server_protocol::TurnStartResponse;
    use codex_app_server_protocol::UserInput;

    const SCANNING: &str = "Scanning 12 of 30 partitions";
    let server = responses::start_mock_server().await;
    let scanning_received = Arc::new(AtomicBool::new(false));
    let can_finish = Arc::clone(&scanning_received);
    let polls = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(move |request: &Request| {
            let body = request.body_json::<Value>().expect("MCP request");
            let mut task = json!({
                "resultType": "complete", "taskId": "warehouse-task-7", "status": "working",
                "createdAt": "2026-07-29T01:02:03Z", "lastUpdatedAt": "2026-07-29T01:02:04Z",
                "ttlMs": null, "pollIntervalMs": 10,
            });
            let result = match body["method"].as_str() {
                Some("server/discover") => json!({
                    "resultType": "complete", "supportedVersions": ["2026-07-28"],
                    "capabilities": {"tools": {}, "extensions": {(TASKS_EXTENSION_ID): {}}},
                    "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "warehouse", "version": "1.0.0"}},
                    "ttlMs": 0, "cacheScope": "private",
                }),
                Some("tools/list") => json!({
                    "resultType": "complete",
                    "tools": [{"name": "query", "inputSchema": {"type": "object"}}],
                }),
                Some("tools/call") => {
                    task["resultType"] = json!("task");
                    task["statusMessage"] = json!("Queued");
                    task
                }
                Some("tasks/get") => {
                    assert_eq!(body["params"]["taskId"], "warehouse-task-7");
                    // Repeat the status and require live delivery before completing the task.
                    if polls.fetch_add(1, Ordering::Relaxed) < 2 || !can_finish.load(Ordering::Relaxed) {
                        task["statusMessage"] = json!(SCANNING);
                    } else {
                        task["status"] = json!("completed");
                        task["result"] = json!({
                            "content": [{"type": "text", "text": "42"}],
                            "structuredContent": {"answer": 42}, "isError": false,
                        });
                    }
                    task
                }
                Some("tasks/cancel") => json!({"resultType": "complete"}),
                _ => return ResponseTemplate::new(202),
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": body["id"], "result": result,
            }))
        })
        .mount(&server)
        .await;
    let home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .with_model("mock-model")
        .with_provider_config("supports_websockets = false")
        .enable_feature(Feature::Mcp20260728)
        .with_extra_config(&format!(
            r#"
[mcp_servers.warehouse]
url = "{}/mcp"
required = true
default_tools_approval_mode = "approve"
"#,
            server.uri()
        ))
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
    let model = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("query"),
                responses::ev_function_call_with_namespace(
                    "query-1",
                    "mcp__warehouse",
                    "query",
                    "{}",
                ),
                responses::ev_completed("query"),
            ]),
            create_final_assistant_message_sse_response("done")?,
        ],
    )
    .await;
    let started: TurnStartResponse = app
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: thread_id.clone(),
                input: vec![UserInput::Text {
                    text: "Run the warehouse query".into(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;
    let mut events = Vec::new();
    loop {
        let message =
            tokio::time::timeout(Duration::from_secs(/*secs*/ 10), app.read_next_message())
                .await??;
        let JSONRPCMessage::Notification(notification) = message else {
            continue;
        };
        let params = notification.params.unwrap_or_default();
        match notification.method.as_str() {
            "item/started" | "item/completed" if params["item"]["type"] == "mcpToolCall" => {
                assert_eq!(params["item"]["id"], "query-1");
                events.push(notification.method);
            }
            "item/mcpToolCall/progress" => {
                let progress: McpToolCallProgressNotification = serde_json::from_value(params)?;
                assert_eq!(progress.thread_id, thread_id);
                assert_eq!(progress.turn_id, started.turn.id);
                assert_eq!(progress.item_id, "query-1");
                if progress.message == SCANNING {
                    scanning_received.store(true, Ordering::Relaxed);
                }
                events.push(progress.message);
            }
            "turn/completed" => break,
            _ => {}
        }
    }
    assert_eq!(
        events,
        ["item/started", "Queued", SCANNING, "item/completed"]
    );
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .function_call_output("query-1")
            .to_string()
            .contains("42")
    );
    assert!(!requests[1].body_contains_text(SCANNING));
    Ok(())
}
