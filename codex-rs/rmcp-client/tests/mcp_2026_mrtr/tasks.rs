//! SEP-2663 Tasks share the caller's input routing and never replay the originating tool.

use super::*;
use anyhow::Context;
use codex_rmcp_client::McpRequestEdits;
use codex_rmcp_client::McpRequestHook;
use codex_rmcp_client::McpRequestLike;
use codex_rmcp_client::MetadataEdit;
use codex_rmcp_client::RequestScope;
use codex_rmcp_client::ToolCallOptions;
use codex_rmcp_client::ToolCallTimeout;
use codex_rmcp_client::request_error_code;
use pretty_assertions::assert_eq;
use rmcp::model::DEFAULT_MRTR_MAX_ROUNDS;
use rmcp::model::TASKS_EXTENSION_ID;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tokio::sync::Notify;
use wiremock::matchers::body_partial_json;

struct MethodHook;

impl McpRequestHook for MethodHook {
    fn prepare<'a>(
        &'a self,
        request: McpRequestLike<'a>,
    ) -> futures::future::BoxFuture<'a, anyhow::Result<McpRequestEdits>> {
        Box::pin(async move {
            let mut edits = McpRequestEdits::default();
            edits
                .headers
                .insert("x-test-method", request.method.parse()?);
            if request.method == "tools/call" {
                edits.meta.push(MetadataEdit::Set {
                    path: vec!["example.com/tool".into()],
                    value: json!(true),
                });
            }
            Ok(edits)
        })
    }
}

async fn check_task_hooks(server: &MockServer) -> anyhow::Result<()> {
    for request in server
        .received_requests()
        .await
        .context("request recording disabled")?
    {
        let body = request.body_json::<Value>()?;
        let method = body["method"].as_str().context("missing JSON-RPC method")?;
        assert_eq!(request.headers["x-test-method"], method);
        assert_eq!(
            body["params"]["_meta"].get("example.com/tool").is_some(),
            method == "tools/call"
        );
    }
    Ok(())
}

fn task_status(status: &str) -> Value {
    json!({
        "resultType": "complete", "taskId": "research-7", "status": status,
        "createdAt": "2026-07-29T01:02:03Z", "lastUpdatedAt": "2026-07-29T01:02:04Z",
        "ttlMs": null, "pollIntervalMs": 1,
    })
}

async fn server(respond: impl Fn(&Value) -> Value + Send + Sync + 'static) -> MockServer {
    server_with_id("research-7".to_owned(), respond).await
}

async fn server_with_id(
    task_id: String,
    respond: impl Fn(&Value) -> Value + Send + Sync + 'static,
) -> MockServer {
    // A late tasks/cancel can reach the next test if the listener is pooled.
    let server = MockServer::builder().start().await;
    let calls = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(move |request: &Request| {
            let Ok(body) = request.body_json::<Value>() else {
                return ResponseTemplate::new(400);
            };
            if body["method"] == "server/discover" {
                return result_response(&body, json!({
                    "resultType": "complete",
                    "supportedVersions": [MODERN_VERSION],
                    "capabilities": {"tools": {}, "extensions": {(TASKS_EXTENSION_ID): {}}},
                    "_meta": {"io.modelcontextprotocol/serverInfo": {"name":"mrtr-test","version":"1.0.0"}},
                    "ttlMs": 0, "cacheScope": "private",
                }));
            }
            if body["method"] == "notifications/cancelled" {
                return ResponseTemplate::new(202);
            }
            let meta = &body["params"]["_meta"];
            let caps = &meta["io.modelcontextprotocol/clientCapabilities"];
            assert_eq!(caps["extensions"][TASKS_EXTENSION_ID], json!({}));
            assert!(caps["elicitation"].is_object());
            assert_eq!(meta["requestContext"], "caller");
            if body["method"] == "tools/call" {
                assert_eq!(calls.fetch_add(1, Ordering::SeqCst), 0, "replayed tools/call");
                let mut seed = task_status("working");
                seed["resultType"] = json!("task");
                seed["taskId"] = json!(task_id);
                return result_response(&body, seed);
            }
            assert_eq!(body["params"]["taskId"], task_id);
            assert_eq!(
                request.headers.get("mcp-name").and_then(|value| value.to_str().ok()),
                Some(task_id.as_str())
            );
            result_response(&body, respond(&body))
        })
        .mount(&server)
        .await;
    server
}

async fn call(client: &RmcpClient) -> anyhow::Result<rmcp::model::CallToolResult> {
    client
        .call_tool(
            "research".into(),
            /*arguments*/ None,
            |_| Ok(Some(json!({"requestContext": "caller"}))),
            Some(Duration::from_secs(/*secs*/ 5)),
        )
        .await
}

#[tokio::test]
async fn task_elicits_input_then_returns_the_original_tool_result() -> anyhow::Result<()> {
    let step = AtomicUsize::new(0);
    let server =
        server(
            move |body| match (body["method"].as_str(), step.fetch_add(1, Ordering::SeqCst)) {
                // A stale read after the update must not repeat the prompt.
                (Some("tasks/get"), 0 | 2) => {
                    let mut status = task_status("input_required");
                    status["inputRequests"] = json!({"confirm": elicitation_request("form")});
                    status
                }
                (Some("tasks/update"), 1) => {
                    assert_eq!(
                        body["params"]["inputResponses"],
                        json!({"confirm": {
                            "action":"accept", "content":{"confirmed":true},
                            "_meta":{"clientContext":"preserved"},
                        }})
                    );
                    json!({
                        "resultType": "complete",
                        "_meta": {"io.modelcontextprotocol/serverInfo": {"name":"mrtr-test","version":"1.0.0"}},
                    })
                }
                (Some("tasks/get"), 3) => {
                    let mut status = task_status("completed");
                    status["result"] =
                        json!({"content":[],"structuredContent":{"answer":42},"isError":false});
                    status
                }
                other => panic!("unexpected task RPC or order: {other:?}"),
            },
        )
        .await;
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let client = create_client_with_hook(
        &server,
        Arc::clone(&inputs),
        Some(McpRequestHookProvider::new(Arc::new(MethodHook))),
    )
    .await?;
    let result = call(&client).await?;
    assert_eq!(result.structured_content, Some(json!({"answer":42})));
    assert_eq!(*inputs.lock().unwrap(), vec!["form"]);
    check_task_hooks(&server).await?;
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn progress_tracks_status_changes_without_replaying_messages_or_terminal_results()
-> anyhow::Result<()> {
    let step = AtomicUsize::new(0);
    let server =
        server(
            move |body| match (body["method"].as_str(), step.fetch_add(1, Ordering::SeqCst)) {
                (Some("tasks/get"), 0 | 1) => {
                    let mut status = task_status("working");
                    status["statusMessage"] = json!("Scanning");
                    status
                }
                (Some("tasks/get"), 2 | 6) => task_status("working"),
                (Some("tasks/get"), 3) => {
                    let mut status = task_status("input_required");
                    status["inputRequests"] = json!({"confirm": elicitation_request("form")});
                    status
                }
                (Some("tasks/update"), 4) => json!({"resultType":"complete"}),
                (Some("tasks/get"), 5) => {
                    let mut status = task_status("input_required");
                    status["inputRequests"] = json!({"confirm": elicitation_request("form")});
                    status["statusMessage"] = json!("Applying answer");
                    status
                }
                (Some("tasks/get"), 7) => {
                    let mut status = task_status("completed");
                    status["statusMessage"] = json!("Finished");
                    status["result"] = json!({"content":[],"structuredContent":{"answer":42}});
                    status
                }
                other => panic!("unexpected task RPC or order: {other:?}"),
            },
        )
        .await;
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let client = create_client(&server, Arc::clone(&inputs)).await?;
    let updates = Mutex::new(Vec::new());
    let result = client
        .call_tool_with_admission(
            "research".into(),
            /*arguments*/ None,
            |_| Ok(Some(json!({"requestContext": "caller"}))),
            ToolCallOptions {
                timeout: ToolCallTimeout::Overall(Some(Duration::from_secs(/*secs*/ 5))),
                on_progress: Some(&|message| {
                    updates.lock().unwrap().push(message);
                    Box::pin(async {})
                }),
            },
            /*send_elicitation*/ None,
            || Ok(()),
        )
        .await?;
    assert_eq!(
        *updates.lock().unwrap(),
        [
            "Working",
            "Scanning",
            "Waiting for input",
            "Applying answer",
            "Working"
        ]
    );
    assert_eq!(*inputs.lock().unwrap(), vec!["form"]);
    assert_eq!(result.structured_content, Some(json!({"answer":42})));
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn completed_tasks_preserve_tool_receipts() -> anyhow::Result<()> {
    for (reply, expected) in [
        (json!({}), Some(json!({"content": []}))),
        (
            json!({"resultType": "complete"}),
            Some(json!({"resultType": "complete", "content": []})),
        ),
        (
            json!({"content": null, "_meta": {"receipt": "issued"}}),
            Some(json!({"content": [], "_meta": {"receipt": "issued"}})),
        ),
        (
            json!({"_meta": {"receipt": "issued"}}),
            Some(json!({"content": [], "_meta": {"receipt": "issued"}})),
        ),
        (
            json!({"resultType": "complete", "_meta": {"receipt": "issued"}}),
            Some(json!({"resultType": "complete", "content": [], "_meta": {"receipt": "issued"}})),
        ),
        (
            json!({"content": [], "skills": []}),
            Some(json!({"content": []})),
        ),
        (json!({"other": true}), None),
        (json!({"resultType": "unknown", "_meta": {}}), None),
        (json!({"content": false, "_meta": {}}), None),
    ] {
        let server = server(move |body| {
            assert_eq!(body["method"], "tasks/get");
            let mut status = task_status("completed");
            status["result"] = reply.clone();
            status
        })
        .await;
        let client = create_client(&server, Arc::default()).await?;
        let result = call(&client).await;
        match expected {
            Some(expected) => assert_eq!(serde_json::to_value(result?)?, expected),
            None => assert_eq!(
                result.unwrap_err().to_string(),
                "invalid MCP task tool result"
            ),
        }
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn successive_input_rounds_keep_the_same_opaque_task_id() -> anyhow::Result<()> {
    // Each update answers an independent request on the task.
    const ROUNDS: usize = DEFAULT_MRTR_MAX_ROUNDS + 1;
    let next = AtomicUsize::new(0);
    let server = server_with_id("opaque/".repeat(700), move |body| {
        let round = next.load(Ordering::SeqCst);
        let key = format!("confirm-{round}");
        match body["method"].as_str() {
            Some("tasks/get") => {
                let mut status = if round == ROUNDS {
                    let mut status = task_status("completed");
                    status["result"] = json!({"content":[]});
                    status
                } else {
                    let mut status = task_status("input_required");
                    status["inputRequests"] = json!({(key): elicitation_request("form")});
                    status
                };
                status["taskId"] = body["params"]["taskId"].clone();
                status
            }
            Some("tasks/update") => {
                assert_eq!(body["params"]["inputResponses"][&key]["action"], "accept");
                next.fetch_add(1, Ordering::SeqCst);
                json!({"resultType":"complete"})
            }
            other => panic!("unexpected task RPC: {other:?}"),
        }
    })
    .await;
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let client = create_client(&server, Arc::clone(&inputs)).await?;
    call(&client).await?;
    assert_eq!(*inputs.lock().unwrap(), vec!["form"; ROUNDS]);
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn server_cancellation_dismisses_a_pending_task_prompt() -> anyhow::Result<()> {
    for answer_during_poll in [false, true] {
        let polls = AtomicUsize::new(0);
        let (sender, mut prompts) = tokio::sync::mpsc::unbounded_channel();
        let prompts_ready = Arc::new(Notify::new());
        let notify = Arc::clone(&prompts_ready);
        let server = server(move |body| {
            assert_eq!(body["method"], "tasks/get");
            let poll = polls.fetch_add(1, Ordering::SeqCst);
            if poll == 2 {
                if answer_during_poll {
                    notify.notify_one();
                }
                return task_status("cancelled");
            }
            let mut status = task_status("input_required");
            status["statusMessage"] = json!(format!("Confirm step {poll}"));
            status["inputRequests"] = json!({"confirm": elicitation_request("form")});
            status
        })
        .await;
        let client = create_client(&server, Arc::default()).await?;
        let elicit: SendElicitation = Box::new(move |_, _| {
            let (reply, response) = tokio::sync::oneshot::channel::<()>();
            sender.send(reply).unwrap();
            let notify = Arc::clone(&prompts_ready);
            async move {
                let _response = response;
                notify.notified().await;
                Ok(ElicitationResponse {
                    action: ElicitationAction::Accept,
                    content: Some(json!({"confirmed": true})),
                    meta: None,
                })
            }
            .boxed()
        });
        let updates = Mutex::new(Vec::new());
        let result = tokio::time::timeout(
            Duration::from_secs(/*secs*/ 5),
            client.call_tool_with_admission(
                "research".into(),
                /*arguments*/ None,
                |_| Ok(Some(json!({"requestContext": "caller"}))),
                ToolCallOptions {
                    timeout: ToolCallTimeout::Overall(None),
                    on_progress: Some(&|message| {
                        updates.lock().unwrap().push(message);
                        Box::pin(async {})
                    }),
                },
                Some(Arc::new(elicit)),
                || Ok(()),
            ),
        )
        .await?;
        assert_eq!(result.unwrap_err().to_string(), "MCP task was cancelled");
        assert_eq!(
            *updates.lock().unwrap(),
            ["Working", "Confirm step 0", "Confirm step 1"]
        );
        assert!(prompts.try_recv()?.is_closed());
        assert!(prompts.is_empty(), "the same input must not prompt twice");
        client.shutdown().await;
    }
    Ok(())
}

async fn cancellable_task_server() -> (MockServer, Arc<Notify>, Arc<Notify>) {
    let polled = Arc::new(Notify::new());
    let cancelled = Arc::new(Notify::new());
    let server = server({
        let polled = Arc::clone(&polled);
        let cancelled = Arc::clone(&cancelled);
        move |body| match body["method"].as_str() {
            Some("tasks/get") => {
                polled.notify_one();
                task_status("working")
            }
            Some("tasks/cancel") => {
                cancelled.notify_one();
                json!({"resultType":"complete"})
            }
            other => panic!("unexpected RPC: {other:?}"),
        }
    })
    .await;
    (server, polled, cancelled)
}

#[tokio::test]
async fn releasing_a_lease_waits_for_task_cancellation_without_polling_the_caller()
-> anyhow::Result<()> {
    let (server, polled, cancelled) = cancellable_task_server().await;
    let client = create_client(&server, Arc::default()).await?;
    let lease = RequestScope::new(tokio::runtime::Handle::current(), Default::default());
    let mut pending = Box::pin(lease.scope(call(&client)));
    let timeout = Duration::from_secs(/*secs*/ 5);
    tokio::select! {
        result = &mut pending => anyhow::bail!("unexpected completion: {result:?}"),
        result = tokio::time::timeout(timeout, polled.notified()) => result?,
    }
    // Release must observe tasks/cancel before the caller resumes or drops.
    tokio::time::timeout(timeout, lease.cancel_and_wait()).await?;
    assert!(cancelled.notified().now_or_never().is_some());
    drop(pending);
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn dropping_an_unconsumed_task_response_cancels_the_task() -> anyhow::Result<()> {
    // Observe the worker's wake without letting the caller take the response.
    struct ResultReady(Notify);
    impl std::task::Wake for ResultReady {
        fn wake(self: Arc<Self>) {
            self.0.notify_one();
        }
    }

    for shared in [true, false] {
        let (server, polled, cancelled) = cancellable_task_server().await;
        let client = create_client(&server, Arc::default()).await?;
        let lease = RequestScope::new(tokio::runtime::Handle::current(), Default::default());
        let mut pending = if shared {
            lease.scope(call(&client)).boxed()
        } else {
            call(&client).boxed()
        };
        let ready = Arc::new(ResultReady(Notify::new()));
        let waker = Arc::clone(&ready).into();
        assert!(
            pending
                .as_mut()
                .poll(&mut std::task::Context::from_waker(&waker))
                .is_pending()
        );
        let timeout = Duration::from_secs(/*secs*/ 5);
        tokio::time::timeout(timeout, ready.0.notified()).await?;
        drop(pending);
        if shared {
            tokio::time::timeout(timeout, lease.cancel_and_wait()).await?;
            assert!(cancelled.notified().now_or_never().is_some());
        } else {
            tokio::time::timeout(timeout, cancelled.notified()).await?;
        }
        assert!(polled.notified().now_or_never().is_none());
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn dropping_a_pending_task_requests_cancellation() -> anyhow::Result<()> {
    let (server, polled, cancelled) = cancellable_task_server().await;
    let client = create_client_with_hook(
        &server,
        Arc::default(),
        Some(McpRequestHookProvider::new(Arc::new(MethodHook))),
    )
    .await?;
    tokio::select! {
        result = call(&client) => anyhow::bail!("unexpected completion: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), polled.notified()) => result?,
    }
    tokio::time::timeout(Duration::from_secs(/*secs*/ 5), cancelled.notified()).await?;
    check_task_hooks(&server).await?;
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn accepted_tasks_release_admission_and_stop_on_shutdown() -> anyhow::Result<()> {
    let minute = Duration::from_secs(/*secs*/ 60);
    for timeout in [
        ToolCallTimeout::PerRequest {
            initial: minute,
            follow_up: minute,
        },
        ToolCallTimeout::Overall(Some(minute)),
    ] {
        let server = server(|body| panic!("unexpected task RPC: {body}")).await;
        Mock::given(body_partial_json(json!({"method": "tools/call"})))
            .respond_with(move |request: &Request| {
                let mut seed = task_status("working");
                seed["resultType"] = json!("task");
                seed["pollIntervalMs"] = json!(minute.as_millis());
                result_response(&request.body_json().unwrap(), seed)
            })
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        let client = create_client(&server, Arc::default()).await?;
        let catalog = tokio::sync::Semaphore::new(/*permits*/ 1);
        let permit = catalog.try_acquire()?;
        let call = client.call_tool_with_admission(
            "research".into(),
            /*arguments*/ None,
            |_| Ok(Some(json!({"requestContext": "caller"}))),
            timeout,
            /*send_elicitation*/ None,
            move || {
                let _catalog_permit = &permit;
                Ok(())
            },
        );
        // A refresh can acquire the permit only after the client drops admission.
        let shutdown = async {
            let _refresh = catalog.acquire().await.unwrap();
            client.shutdown().await;
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
            tokio::join!(call, shutdown)
        })
        .await?;
        assert_eq!(
            request_error_code(&result.unwrap_err()),
            Some("transport_closed")
        );
        server.verify().await;
    }
    Ok(())
}

#[tokio::test]
async fn unexpected_handle_never_returns_another_tasks_result() -> anyhow::Result<()> {
    let server = server(|body| {
        if body["method"] == "tasks/cancel" {
            return json!({"resultType":"complete"});
        }
        let mut status = task_status("completed");
        status["taskId"] = json!("someone-else");
        status["result"] = json!({"content":[]});
        status
    })
    .await;
    let client = create_client(&server, Arc::default()).await?;
    let error = call(&client).await.expect_err("must match accepted handle");
    assert!(error.to_string().contains("identity changed"), "{error:?}");
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn unnegotiated_tasks_are_rejected_without_polling() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(|request: &Request| {
            let Ok(body) = request.body_json::<Value>() else {
                return ResponseTemplate::new(400);
            };
            match body["method"].as_str() {
                Some("server/discover") => discover_response(&body),
                Some("tools/call") => {
                    let caps =
                        &body["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"];
                    assert!(caps["extensions"].get(TASKS_EXTENSION_ID).is_none());
                    let mut seed = task_status("working");
                    seed["resultType"] = json!("task");
                    result_response(&body, seed)
                }
                other => panic!("unexpected RPC: {other:?}"),
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let client = create_client(&server, Arc::default()).await?;
    let error = call(&client).await.expect_err("unnegotiated task");
    assert_eq!(request_error_code(&error), Some("unexpected_response"));
    client.shutdown().await;
    server.verify().await;
    Ok(())
}

#[tokio::test]
async fn explicit_timeout_bounds_the_whole_poll_loop() -> anyhow::Result<()> {
    let cancelled = Arc::new(Notify::new());
    let server = server({
        let cancelled = Arc::clone(&cancelled);
        move |body| match body["method"].as_str() {
            Some("tasks/get") => task_status("working"),
            Some("tasks/cancel") => {
                cancelled.notify_one();
                json!({"resultType":"complete"})
            }
            other => panic!("unexpected RPC: {other:?}"),
        }
    })
    .await;
    let client = create_client(&server, Arc::default()).await?;
    let result = tokio::time::timeout(
        Duration::from_secs(/*secs*/ 5),
        client.call_tool(
            "research".into(),
            /*arguments*/ None,
            |_| Ok(Some(json!({"requestContext": "caller"}))),
            Some(Duration::from_millis(/*millis*/ 500)),
        ),
    )
    .await?;
    let error = result.expect_err("working task must time out");
    assert_eq!(request_error_code(&error), Some("request_timeout"));
    tokio::time::timeout(Duration::from_secs(/*secs*/ 5), cancelled.notified()).await?;
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn transient_poll_failure_retries_only_the_accepted_task() -> anyhow::Result<()> {
    let server = server(|_| {
        let mut status = task_status("completed");
        status["result"] = json!({"content":[],"structuredContent":{"answer":42}});
        status
    })
    .await;
    Mock::given(body_partial_json(json!({
        "method": "tasks/get", "params": {"taskId": "research-7"}
    })))
    .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "1"))
    .with_priority(1)
    .up_to_n_times(1)
    .expect(1)
    .mount(&server)
    .await;

    let client = create_client(&server, Arc::default()).await?;
    let started = tokio::time::Instant::now();
    // The retry delay exhausts the budget left after tools/call preparation,
    // but fits the fresh budget for tasks/get.
    let result = client
        .call_tool_with_admission(
            "research".into(),
            /*arguments*/ None,
            |_| Ok(Some(json!({"requestContext": "caller"}))),
            ToolCallTimeout::PerRequest {
                initial: Duration::from_secs(/*secs*/ 1),
                follow_up: Duration::from_secs(/*secs*/ 5),
            },
            /*send_elicitation*/ None,
            || Ok(()),
        )
        .await?;
    assert!(started.elapsed() >= Duration::from_secs(/*secs*/ 1));
    assert_eq!(result.structured_content, Some(json!({"answer":42})));
    client.shutdown().await;
    let methods = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.body_json::<Value>().unwrap()["method"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        methods,
        ["server/discover", "tools/call", "tasks/get", "tasks/get"]
    );
    Ok(())
}

#[tokio::test]
async fn oversized_error_response_does_not_start_another_poll() -> anyhow::Result<()> {
    let server = server(|_| json!({"resultType":"complete"})).await;
    Mock::given(body_partial_json(json!({"method":"tasks/get"})))
        .respond_with(
            ResponseTemplate::new(503)
                .set_body_raw(vec![b' '; 8 * 1024 * 1024 + 1], "application/json"),
        )
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    let client = create_client(&server, Arc::default()).await?;
    let error = call(&client).await.unwrap_err();
    assert_eq!(request_error_code(&error), Some("transport_error"));
    assert!(
        format!("{error:?}").contains("response body exceeds"),
        "{error:?}"
    );
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn poll_retries_are_bounded_and_keep_only_the_transport_category() -> anyhow::Result<()> {
    for (status, polls) in [(200, 1), (400, 1), (503, 3)] {
        let server = server(|body| {
            assert_eq!(body["method"], "tasks/cancel");
            json!({"resultType": "complete"})
        })
        .await;
        Mock::given(body_partial_json(json!({"method": "tasks/get"})))
            .respond_with(
                ResponseTemplate::new(status)
                    .set_body_raw("private upstream details", "text/plain; key=private"),
            )
            .with_priority(1)
            .expect(polls)
            .mount(&server)
            .await;

        let client = create_client(&server, Arc::default()).await?;
        let error = call(&client).await.unwrap_err();
        assert_eq!(request_error_code(&error), Some("transport_error"));
        assert!(!format!("{error:?}").contains("private"));
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn poll_scope_error_keeps_the_category_without_the_challenge_details() -> anyhow::Result<()> {
    let server = server(|_| json!({"resultType":"complete"})).await;
    Mock::given(body_partial_json(json!({"method":"tasks/get"})))
        .respond_with(ResponseTemplate::new(403).insert_header(
            "WWW-Authenticate",
            r#"Bearer error="insufficient_scope", scope="private:read", error_description="private details""#,
        ))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    let client = create_client(&server, Arc::default()).await?;
    let error = call(&client).await.unwrap_err();
    assert_eq!(request_error_code(&error), Some("transport_error"));
    assert!(error.to_string().contains("Insufficient scope"));
    assert!(!format!("{error:?}").contains("private"));
    assert!(!format!("{error:#?}").contains("private"));
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn retry_after_cannot_extend_the_poll_budget() -> anyhow::Result<()> {
    let server = server(|_| json!({"resultType":"complete"})).await;
    Mock::given(body_partial_json(json!({"method":"tasks/get"})))
        .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "3600"))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    let client = create_client(&server, Arc::default()).await?;
    let result = tokio::time::timeout(
        Duration::from_secs(/*secs*/ 5),
        client.call_tool_with_admission(
            "research".into(),
            /*arguments*/ None,
            |_| Ok(Some(json!({"requestContext": "caller"}))),
            ToolCallTimeout::PerRequest {
                initial: Duration::from_secs(/*secs*/ 1),
                follow_up: Duration::from_secs(/*secs*/ 1),
            },
            /*send_elicitation*/ None,
            || Ok(()),
        ),
    )
    .await?;
    assert_eq!(
        request_error_code(&result.unwrap_err()),
        Some("transport_error")
    );
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn poll_rpc_errors_keep_the_code_without_private_details() -> anyhow::Result<()> {
    for status in [400, 500] {
        let server = server(|_| json!({"resultType":"complete"})).await;
        Mock::given(body_partial_json(json!({"method":"tasks/get"})))
            .respond_with(move |request: &Request| {
                let body = request.body_json::<Value>().expect("JSON-RPC request");
                ResponseTemplate::new(status).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "error": {"code": -32602, "message": "private message", "data": {"key": "private value"}}
                }))
            })
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        let client = create_client(&server, Arc::default()).await?;
        let error = call(&client).await.unwrap_err();
        assert_eq!(codex_rmcp_client::mcp_error(&error).unwrap().code.0, -32602);
        assert!(!format!("{error:?}").contains("private"));
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn failed_task_preserves_the_protocol_error() -> anyhow::Result<()> {
    let expected =
        rmcp::ErrorData::invalid_params("unknown cohort", Some(json!({"id": "private-key"})));
    let response = serde_json::to_value(&expected)?;
    let server = server(move |body| {
        assert_eq!(body["method"], "tasks/get");
        let mut status = task_status("failed");
        status["error"] = response.clone();
        status
    })
    .await;
    let client = create_client(&server, Arc::default()).await?;
    let error = call(&client).await.unwrap_err();
    assert_eq!(codex_rmcp_client::mcp_error(&error), Some(&expected));
    assert_eq!(request_error_code(&error), Some("protocol_error"));
    let trace = format!("{error:?}");
    assert!(!trace.contains("unknown cohort"));
    assert!(!trace.contains("private-key"));
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn task_update_keeps_the_rpc_timeout_and_auth_challenge() -> anyhow::Result<()> {
    for expired in [true, false] {
        let server = server(|body| {
            if body["method"] == "tasks/cancel" {
                return json!({"resultType":"complete"});
            }
            assert_eq!(body["method"], "tasks/get");
            let mut status = task_status("input_required");
            status["inputRequests"] = json!({"confirm": elicitation_request("form")});
            status
        })
        .await;
        let response = if expired {
            ResponseTemplate::new(401).insert_header("WWW-Authenticate", "Bearer realm=warehouse")
        } else {
            ResponseTemplate::new(200).set_delay(Duration::from_secs(/*secs*/ 5))
        };
        Mock::given(body_partial_json(json!({"method":"tasks/update"})))
            .respond_with(response)
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        let client = create_client(&server, Arc::default()).await?;
        let result = client
            .call_tool_with_admission(
                "research".into(),
                /*arguments*/ None,
                |_| Ok(Some(json!({"requestContext": "caller"}))),
                ToolCallTimeout::PerRequest {
                    initial: Duration::from_secs(/*secs*/ 1),
                    follow_up: Duration::from_secs(/*secs*/ 1),
                },
                /*send_elicitation*/ None,
                || Ok(()),
            )
            .await;
        if expired {
            assert_eq!(
                result?.meta.unwrap()["mcp/www_authenticate"],
                json!(["Bearer realm=warehouse"])
            );
        } else {
            assert_eq!(
                request_error_code(&result.unwrap_err()),
                Some("request_timeout")
            );
        }
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn poll_interval_can_exceed_a_per_request_timeout() -> anyhow::Result<()> {
    let polls = AtomicUsize::new(0);
    let server = server(move |body| {
        assert_eq!(body["method"], "tasks/get");
        if polls.fetch_add(1, Ordering::SeqCst) == 0 {
            let mut status = task_status("working");
            status["pollIntervalMs"] = json!(750);
            return status;
        }
        let mut status = task_status("completed");
        status["result"] = json!({"content":[],"structuredContent":{"done":true}});
        status
    })
    .await;
    let client = create_client(&server, Arc::default()).await?;
    let result = tokio::time::timeout(
        Duration::from_secs(/*secs*/ 5),
        client.call_tool_with_admission(
            "research".into(),
            /*arguments*/ None,
            |_| Ok(Some(json!({"requestContext": "caller"}))),
            ToolCallTimeout::PerRequest {
                initial: Duration::from_millis(/*millis*/ 500),
                follow_up: Duration::from_millis(/*millis*/ 500),
            },
            /*send_elicitation*/ None,
            || Ok(()),
        ),
    )
    .await??;
    assert_eq!(result.structured_content, Some(json!({"done":true})));
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn changing_inputs_keep_open_prompts_and_collected_answers() -> anyhow::Result<()> {
    let prompts = Arc::new(AtomicUsize::new(0));
    let shown = Arc::clone(&prompts);
    let step = AtomicUsize::new(0);
    let server = server(move |body| {
        let mut status = task_status("input_required");
        let form = elicitation_request("form");
        match (step.fetch_add(1, Ordering::SeqCst), body["method"].as_str()) {
            (0, Some("tasks/get")) => status["inputRequests"] = json!({"a": form}),
            (1, Some("tasks/get")) => status["inputRequests"] = json!({"a": form, "b": form}),
            (2, Some("tasks/get")) => {
                // B was shown while A was still open. Now withdraw A and keep B's answer.
                assert_eq!(shown.load(Ordering::SeqCst), 2);
                status["inputRequests"] = json!({"b": form, "c": form});
            }
            (3, Some("tasks/update")) => {
                assert_eq!(
                    body["params"]["inputResponses"],
                    json!({
                        "b": {"action": "accept", "content": {"confirmed": true}},
                        "c": {"action": "accept", "content": {"confirmed": false}},
                    })
                );
                return json!({"resultType": "complete"});
            }
            (4, Some("tasks/get")) => {
                status = task_status("completed");
                status["result"] = json!({"content": []});
            }
            other => panic!("unexpected task RPC or order: {other:?}"),
        }
        status
    })
    .await;
    let client = create_client(&server, Arc::default()).await?;
    let elicit: SendElicitation = Box::new(move |_, _| {
        let index = prompts.fetch_add(1, Ordering::SeqCst);
        async move {
            if index == 0 {
                return std::future::pending().await;
            }
            Ok(ElicitationResponse {
                action: ElicitationAction::Accept,
                content: Some(json!({"confirmed": index == 1})),
                meta: None,
            })
        }
        .boxed()
    });
    tokio::time::timeout(
        Duration::from_secs(/*secs*/ 5),
        client.call_tool_with_elicitation(
            "research".into(),
            /*arguments*/ None,
            |_| Ok(Some(json!({"requestContext": "caller"}))),
            /*timeout*/ None,
            Arc::new(elicit),
        ),
    )
    .await??;
    client.shutdown().await;
    Ok(())
}
