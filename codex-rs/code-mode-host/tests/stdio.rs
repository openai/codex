#![allow(clippy::expect_used)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use codex_code_mode::CellId;
use codex_code_mode::CodeModeNestedToolCall;
use codex_code_mode::CodeModeOutputTruncation;
use codex_code_mode::CodeModeSession;
use codex_code_mode::CodeModeSessionCellExecutionLimits;
use codex_code_mode::CodeModeSessionDelegate;
use codex_code_mode::CodeModeSessionOptions;
use codex_code_mode::CodeModeSessionProvider;
use codex_code_mode::CodeModeToolKind;
use codex_code_mode::CodeModeToolResult;
use codex_code_mode::ExecuteRequest;
use codex_code_mode::FunctionCallOutputContentItem;
use codex_code_mode::NotificationFuture;
use codex_code_mode::RuntimeResponse;
use codex_code_mode::ToolDefinition;
use codex_code_mode::ToolInvocationFuture;
use codex_code_mode::WaitOutcome;
use codex_code_mode::WaitRequest;
use codex_code_mode::host::MAX_FRAME_BYTES;
use codex_core::ProcessOwnedGrpcCodeModeSessionProvider;
use codex_protocol::ToolName;
use pretty_assertions::assert_eq;
use serde_json::json;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[path = "support/recording_delegate.rs"]
mod recording_delegate;

use recording_delegate::RecordingDelegate;
use recording_delegate::cell_id;

#[derive(Debug, Eq, PartialEq)]
enum CallbackEvent {
    Started(String),
    CellClosed(CellId),
}

struct CancellationDelegate {
    events_tx: mpsc::UnboundedSender<CallbackEvent>,
    fast_tool_release: Semaphore,
    slow_tool_started: Semaphore,
    slow_cancellation: OnceLock<CancellationToken>,
}

struct OversizedResultDelegate;

impl CodeModeSessionDelegate for OversizedResultDelegate {
    fn invoke_tool<'a>(
        &'a self,
        _invocation: CodeModeNestedToolCall,
        _cancellation_token: CancellationToken,
    ) -> ToolInvocationFuture<'a> {
        Box::pin(async { Ok(CodeModeToolResult::from(json!("x".repeat(MAX_FRAME_BYTES)))) })
    }

    fn notify<'a>(
        &'a self,
        _call_id: String,
        _cell_id: CellId,
        _text: String,
        _cancellation_token: CancellationToken,
    ) -> NotificationFuture<'a> {
        Box::pin(async { Ok(()) })
    }

    fn cell_closed(&self, _cell_id: &CellId) {}
}

impl CancellationDelegate {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<CallbackEvent>) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                events_tx,
                fast_tool_release: Semaphore::new(/*permits*/ 0),
                slow_tool_started: Semaphore::new(/*permits*/ 0),
                slow_cancellation: OnceLock::new(),
            }),
            events_rx,
        )
    }

    async fn slow_tool_cancelled(&self) {
        self.slow_cancellation
            .get()
            .expect("slow tool has started")
            .cancelled()
            .await;
    }
}

impl CodeModeSessionDelegate for CancellationDelegate {
    fn invoke_tool<'a>(
        &'a self,
        invocation: CodeModeNestedToolCall,
        cancellation_token: CancellationToken,
    ) -> ToolInvocationFuture<'a> {
        Box::pin(async move {
            let tool_name = invocation.tool_name.name.clone();
            if tool_name == "tool_call_barrier" {
                let permit = self
                    .slow_tool_started
                    .acquire()
                    .await
                    .map_err(|_| "slow tool barrier closed".to_string())?;
                permit.forget();
                return Ok(CodeModeToolResult::from(json!({ "tool": tool_name })));
            }
            if tool_name == "tool_call_slow" {
                self.slow_cancellation
                    .set(cancellation_token)
                    .expect("slow tool runs once");
                let _ = self.events_tx.send(CallbackEvent::Started(tool_name));
                self.slow_tool_started.add_permits(1);
                // The client can drop the callback as soon as it cancels the token.
                // The test observes the token independently of this future.
                return std::future::pending().await;
            }
            let _ = self
                .events_tx
                .send(CallbackEvent::Started(tool_name.clone()));
            let permit = self
                .fast_tool_release
                .acquire()
                .await
                .map_err(|_| "fast tool release closed".to_string())?;
            permit.forget();
            Ok(CodeModeToolResult::from(json!({ "tool": tool_name })))
        })
    }

    fn notify<'a>(
        &'a self,
        _call_id: String,
        _cell_id: CellId,
        _text: String,
        _cancellation_token: CancellationToken,
    ) -> NotificationFuture<'a> {
        Box::pin(async { Ok(()) })
    }

    fn cell_closed(&self, cell_id: &CellId) {
        let _ = self
            .events_tx
            .send(CallbackEvent::CellClosed(cell_id.clone()));
    }
}

fn execute_request(source: &str) -> ExecuteRequest {
    ExecuteRequest {
        tool_call_id: "call-1".to_string(),
        namespace_instructions: HashMap::new(),
        enabled_tools: Vec::new(),
        source: source.to_string(),
        yield_time_ms: None,
        max_output_tokens: None,
    }
}

async fn execute(
    session: &Arc<dyn CodeModeSession>,
    request: ExecuteRequest,
    delegate: Arc<dyn CodeModeSessionDelegate>,
) -> RuntimeResponse {
    session
        .execute(request, delegate.clone(), /*preempt*/ None)
        .await
        .expect("start execution")
        .initial_response()
        .await
        .expect("initial response")
}

async fn execute_to_terminal(
    session: &Arc<dyn CodeModeSession>,
    request: ExecuteRequest,
    delegate: Arc<dyn CodeModeSessionDelegate>,
) -> RuntimeResponse {
    let started = session
        .execute(request, delegate.clone(), /*preempt*/ None)
        .await
        .expect("start execution");
    let mut response = started.initial_response().await.expect("initial response");
    loop {
        match response {
            RuntimeResponse::Yielded { cell_id, .. } => {
                response = match session
                    .wait(
                        WaitRequest {
                            cell_id,
                            yield_time_ms: 60_000,
                            max_output_tokens: None,
                        },
                        /*preempt*/ None,
                    )
                    .await
                    .expect("wait for terminal response")
                {
                    WaitOutcome::LiveCell(response) | WaitOutcome::MissingCell(response) => {
                        response
                    }
                };
            }
            response => return response,
        }
    }
}

async fn next_callback_event(
    events_rx: &mut mpsc::UnboundedReceiver<CallbackEvent>,
) -> CallbackEvent {
    tokio::time::timeout(Duration::from_secs(5), events_rx.recv())
        .await
        .expect("callback event timeout")
        .expect("callback event stream closed")
}

#[tokio::test]
async fn interrupt_yields_observations_without_stopping_the_cell() {
    let provider = ProcessOwnedGrpcCodeModeSessionProvider::with_host_program(
        codex_utils_cargo_bin::cargo_bin("codex-code-mode-host").expect("host binary"),
    );
    let session = provider.create_session().await.expect("create session");
    let (delegate, mut events) = CancellationDelegate::new();
    let mut request = execute_request("await tools.block({}); text('done');");
    request.yield_time_ms = Some(60_000);
    request.enabled_tools = vec![ToolDefinition {
        name: "block".to_string(),
        tool_name: ToolName::plain("block"),
        description: String::new(),
        kind: CodeModeToolKind::Function,
        input_schema: None,
        signature: None,
        input_schema_max_bytes: None,
        output_schema: None,
    }];
    let signal = CancellationToken::new();
    let started = session
        .execute(request, delegate.clone(), Some(signal.clone()))
        .await
        .expect("start execution");
    let cell_id = started.cell_id.clone();
    assert_eq!(
        next_callback_event(&mut events).await,
        CallbackEvent::Started("block".to_string())
    );
    signal.cancel();
    let initial = tokio::time::timeout(Duration::from_secs(5), started.initial_response())
        .await
        .expect("yield initial observation")
        .expect("initial response");
    assert!(matches!(initial, RuntimeResponse::Yielded { .. }));
    let signal = CancellationToken::new();
    signal.cancel(); // The interrupt may precede host admission.
    let request = WaitRequest {
        cell_id: cell_id.clone(),
        yield_time_ms: 60_000,
        max_output_tokens: None,
    };
    let response =
        tokio::time::timeout(Duration::from_secs(5), session.wait(request, Some(signal)))
            .await
            .expect("yield wait observation")
            .expect("wait response");
    assert!(matches!(
        response,
        WaitOutcome::LiveCell(RuntimeResponse::Yielded { .. })
    ));

    delegate.fast_tool_release.add_permits(1);
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        session.wait(
            WaitRequest {
                cell_id,
                yield_time_ms: 60_000,
                max_output_tokens: None,
            },
            /*preempt*/ None,
        ),
    )
    .await
    .expect("cell completes")
    .expect("completion response");
    assert!(matches!(
        response,
        WaitOutcome::LiveCell(RuntimeResponse::Result {
            error_text: None,
            ..
        })
    ));
    session.shutdown().await.expect("shutdown session");
}

#[tokio::test]
async fn session_execution_limits_are_isolated_on_a_shared_process_host() {
    let provider: Arc<dyn CodeModeSessionProvider> =
        Arc::new(ProcessOwnedGrpcCodeModeSessionProvider::with_host_program(
            codex_utils_cargo_bin::cargo_bin("codex-code-mode-host").expect("host binary"),
        ));
    let limited = provider
        .create_session_with_limits(CodeModeSessionCellExecutionLimits {
            max_yield_time_ms: Some(1),
            max_heap_size_bytes: None,
        })
        .await
        .expect("create limited session");
    let other = provider
        .create_session_with_limits(CodeModeSessionCellExecutionLimits {
            max_yield_time_ms: Some(1_000),
            max_heap_size_bytes: None,
        })
        .await
        .expect("create independently limited session");

    let response = tokio::time::timeout(
        Duration::from_secs(5),
        execute(
            &limited,
            execute_request("await new Promise(() => {});"),
            Arc::new(RecordingDelegate::default()),
        ),
    )
    .await
    .expect("session limit should bound the default execution wait");
    assert_eq!(
        response,
        RuntimeResponse::Yielded {
            code_mode_host_duration: response.code_mode_host_duration(),
            cell_id: cell_id("1"),
            content_items: Vec::new(),
        }
    );
    let actual = tokio::time::timeout(
        Duration::from_secs(5),
        limited.wait(
            WaitRequest {
                cell_id: cell_id("1"),
                yield_time_ms: 60_000,
                max_output_tokens: None,
            },
            /*preempt*/ None,
        ),
    )
    .await
    .expect("session limit should bound explicit waits")
    .expect("wait for yielded cell");
    assert_eq!(
        actual,
        WaitOutcome::LiveCell(RuntimeResponse::Yielded {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: cell_id("1"),
            content_items: Vec::new(),
        })
    );

    limited
        .terminate(cell_id("1").into())
        .await
        .expect("terminate cell");
    limited.shutdown().await.expect("shutdown limited session");
    other
        .shutdown()
        .await
        .expect("shutdown independent session");
}

#[tokio::test]
async fn remote_session_persists_values_forwards_delegates_and_controls_cells() {
    let provider = ProcessOwnedGrpcCodeModeSessionProvider::with_host_program(
        codex_utils_cargo_bin::cargo_bin("codex-code-mode-host").expect("host binary"),
    );
    let delegate = Arc::new(RecordingDelegate::default());
    let first_delegate = Arc::new(RecordingDelegate::default());
    let session = provider
        .create_session()
        .await
        .expect("create remote session");

    let actual = execute(
        &session,
        execute_request(""),
        Arc::new(RecordingDelegate::default()),
    )
    .await;
    assert_eq!(
        actual,
        RuntimeResponse::Result {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: cell_id("1"),
            content_items: Vec::new(),
            result_buffered_for: Duration::ZERO,
            error_text: None,
        }
    );
    session.shutdown().await.expect("shutdown before reload");
    // Reloading a thread must not reuse cell IDs from its previous session.
    let session = provider
        .create_session()
        .await
        .expect("create replacement session");

    let actual = execute(
        &session,
        execute_request(r#"store("key", "persisted");"#),
        first_delegate.clone(),
    )
    .await;
    assert_eq!(
        actual,
        RuntimeResponse::Result {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: cell_id("g2:1"),
            content_items: Vec::new(),
            result_buffered_for: Duration::ZERO,
            error_text: None,
        }
    );

    let mut callback_request = execute_request(
        r#"
const echo = ALL_TOOLS.find(tool => tool.name === "echo");
text(echo);
const result = await tools[echo.name]({ value: String(load("key")) });
notify("notice");
text(result.value);
"#,
    );
    callback_request.tool_call_id = "call-2".to_string();
    callback_request.enabled_tools = vec![ToolDefinition {
        name: "echo".to_string(),
        tool_name: ToolName::plain("echo"),
        description: "Echo tool guidance".to_string(),
        kind: CodeModeToolKind::Function,
        input_schema: None,
        signature: Some("echo(args: { value: string }): Promise<unknown>;".to_string()),
        input_schema_max_bytes: None,
        output_schema: None,
    }];
    let actual = execute(&session, callback_request, delegate.clone()).await;
    assert_eq!(
        actual,
        RuntimeResponse::Result {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: cell_id("g2:2"),
            content_items: vec![
                FunctionCallOutputContentItem::InputText {
                    text: r#"{"name":"echo","description":"Echo tool guidance","signature":"echo(args: { value: string }): Promise<unknown>;"}"#.to_string(),
                },
                FunctionCallOutputContentItem::InputText {
                    text: "output".to_string(),
                },
            ],
            result_buffered_for: Duration::ZERO,
            error_text: None,
        }
    );
    assert_eq!(
        *delegate.invocations.lock().expect("invocations lock"),
        vec![CodeModeNestedToolCall {
            cell_id: cell_id("g2:2"),
            runtime_tool_call_id: "tool-1".to_string(),
            tool_name: ToolName::plain("echo"),
            tool_kind: CodeModeToolKind::Function,
            input: Some(json!({ "value": "persisted" })),
        }]
    );
    assert_eq!(
        *delegate.notifications.lock().expect("notifications lock"),
        vec![("call-2".to_string(), cell_id("g2:2"), "notice".to_string())]
    );

    let mut pending_request = execute_request("await new Promise(() => {});");
    pending_request.tool_call_id = "call-3".to_string();
    pending_request.yield_time_ms = Some(1);
    let actual = execute(&session, pending_request, delegate.clone()).await;
    assert_eq!(
        actual,
        RuntimeResponse::Yielded {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: cell_id("g2:3"),
            content_items: Vec::new(),
        }
    );
    let actual = session
        .wait(
            WaitRequest {
                cell_id: cell_id("g2:3"),
                yield_time_ms: 1,
                max_output_tokens: None,
            },
            /*preempt*/ None,
        )
        .await
        .expect("wait for cell");
    assert_eq!(
        actual,
        WaitOutcome::LiveCell(RuntimeResponse::Yielded {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: cell_id("g2:3"),
            content_items: Vec::new(),
        })
    );
    let actual = session
        .terminate(cell_id("g2:3").into())
        .await
        .expect("terminate cell");
    assert_eq!(
        actual,
        WaitOutcome::LiveCell(RuntimeResponse::Terminated {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: cell_id("g2:3"),
            content_items: Vec::new(),
        })
    );

    session.shutdown().await.expect("shutdown remote session");
    assert_eq!(
        *delegate.closed_cells.lock().expect("closed cells lock"),
        vec![cell_id("g2:2"), cell_id("g2:3")]
    );
    assert_eq!(
        *first_delegate
            .closed_cells
            .lock()
            .expect("closed cells lock"),
        vec![cell_id("g2:1")]
    );
}

#[tokio::test]
async fn dropping_long_wait_releases_observer_before_next_wait() {
    let provider = ProcessOwnedGrpcCodeModeSessionProvider::with_host_program(
        codex_utils_cargo_bin::cargo_bin("codex-code-mode-host").expect("host binary"),
    );
    let session = provider
        .create_session()
        .await
        .expect("create remote session");
    let mut request = execute_request("await new Promise(() => {});");
    request.yield_time_ms = Some(1);
    let started = session
        .execute(
            request,
            Arc::new(RecordingDelegate::default()),
            /*preempt*/ None,
        )
        .await
        .expect("start execution");
    let running_cell_id = started.cell_id.clone();
    let actual = started.initial_response().await.expect("initial response");
    assert_eq!(
        actual,
        RuntimeResponse::Yielded {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: running_cell_id.clone(),
            content_items: Vec::new(),
        }
    );

    let wait_session = Arc::clone(&session);
    let wait_cell_id = running_cell_id.clone();
    let first_wait = tokio::spawn(async move {
        wait_session
            .wait(
                WaitRequest {
                    cell_id: wait_cell_id,
                    yield_time_ms: 60_000,
                    max_output_tokens: None,
                },
                /*preempt*/ None,
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    first_wait.abort();
    let _ = first_wait.await;

    let actual = tokio::time::timeout(
        Duration::from_secs(2),
        session.wait(
            WaitRequest {
                cell_id: running_cell_id.clone(),
                yield_time_ms: 1,
                max_output_tokens: None,
            },
            /*preempt*/ None,
        ),
    )
    .await
    .expect("second wait timeout")
    .expect("second wait");
    assert_eq!(
        actual,
        WaitOutcome::LiveCell(RuntimeResponse::Yielded {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: running_cell_id.clone(),
            content_items: Vec::new(),
        })
    );
    session
        .terminate(running_cell_id.into())
        .await
        .expect("terminate cell");
    session.shutdown().await.expect("shutdown remote session");
}

#[tokio::test]
async fn unawaited_slow_tool_is_cancelled_after_parallel_tools_complete() {
    let provider = ProcessOwnedGrpcCodeModeSessionProvider::with_host_program(
        codex_utils_cargo_bin::cargo_bin("codex-code-mode-host").expect("host binary"),
    );
    let (delegate, mut events_rx) = CancellationDelegate::new();
    let session = provider
        .create_session()
        .await
        .expect("create remote session");
    let mut request = execute_request(
        r#"
await (async () => {
text("hello world");
yield_control();
await Promise.all([
    tools.tool_call_a({}),
    tools.tool_call_b({}),
]);
text("hello");
tools.tool_call_slow({});
await tools.tool_call_barrier({});
return;
})();
"#,
    );
    request.enabled_tools = [
        "tool_call_a",
        "tool_call_b",
        "tool_call_slow",
        "tool_call_barrier",
    ]
    .into_iter()
    .map(|name| ToolDefinition {
        name: name.to_string(),
        tool_name: ToolName::plain(name),
        description: String::new(),
        kind: CodeModeToolKind::Function,
        input_schema: None,
        signature: None,
        input_schema_max_bytes: None,
        output_schema: None,
    })
    .collect();

    let started = session
        .execute(request, delegate.clone(), /*preempt*/ None)
        .await
        .expect("start execution");
    let running_cell_id = started.cell_id.clone();
    let actual = started.initial_response().await.expect("initial response");
    assert_eq!(
        actual,
        RuntimeResponse::Yielded {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: running_cell_id.clone(),
            content_items: vec![FunctionCallOutputContentItem::InputText {
                text: "hello world".to_string(),
            }],
        }
    );

    let wait_session = Arc::clone(&session);
    let wait_cell_id = running_cell_id.clone();
    let wait_task = tokio::spawn(async move {
        wait_session
            .wait(
                WaitRequest {
                    cell_id: wait_cell_id,
                    yield_time_ms: 60_000,
                    max_output_tokens: None,
                },
                /*preempt*/ None,
            )
            .await
    });

    let mut parallel_tools = vec![
        next_callback_event(&mut events_rx).await,
        next_callback_event(&mut events_rx).await,
    ];
    parallel_tools.sort_by(|left, right| format!("{left:?}").cmp(&format!("{right:?}")));
    assert_eq!(
        parallel_tools,
        vec![
            CallbackEvent::Started("tool_call_a".to_string()),
            CallbackEvent::Started("tool_call_b".to_string()),
        ]
    );
    delegate.fast_tool_release.add_permits(2);

    assert_eq!(
        next_callback_event(&mut events_rx).await,
        CallbackEvent::Started("tool_call_slow".to_string())
    );
    delegate.slow_tool_cancelled().await;
    assert_eq!(
        next_callback_event(&mut events_rx).await,
        CallbackEvent::CellClosed(running_cell_id.clone())
    );
    let actual = wait_task
        .await
        .expect("wait task")
        .expect("wait for terminal response");
    assert_eq!(
        actual,
        WaitOutcome::LiveCell(RuntimeResponse::Result {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: running_cell_id,
            content_items: vec![FunctionCallOutputContentItem::InputText {
                text: "hello".to_string(),
            }],
            result_buffered_for: Duration::ZERO,
            error_text: None,
        })
    );
    session.shutdown().await.expect("shutdown remote session");
}

#[tokio::test]
async fn oversized_execute_request_does_not_close_the_shared_host() {
    let provider = ProcessOwnedGrpcCodeModeSessionProvider::with_host_program(
        codex_utils_cargo_bin::cargo_bin("codex-code-mode-host").expect("host binary"),
    );
    let session = provider
        .create_session()
        .await
        .expect("create remote session");
    let error = session
        .execute(
            execute_request(&"x".repeat(MAX_FRAME_BYTES)),
            Arc::new(RecordingDelegate::default()),
            /*preempt*/ None,
        )
        .await
        .err()
        .expect("oversized execute should fail");
    assert!(
        error.contains("exceeds the gRPC message limit"),
        "unexpected error: {error}"
    );

    let actual = execute(
        &session,
        execute_request(r#"text("still alive");"#),
        Arc::new(RecordingDelegate::default()),
    )
    .await;
    assert_eq!(
        actual,
        RuntimeResponse::Result {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: cell_id("1"),
            content_items: vec![FunctionCallOutputContentItem::InputText {
                text: "still alive".to_string(),
            }],
            result_buffered_for: Duration::ZERO,
            error_text: None,
        }
    );
    session.shutdown().await.expect("shutdown remote session");
}

#[tokio::test]
async fn oversized_delegate_payloads_fail_only_the_tool_call() {
    let provider = ProcessOwnedGrpcCodeModeSessionProvider::with_host_program(
        codex_utils_cargo_bin::cargo_bin("codex-code-mode-host").expect("host binary"),
    );
    let session = provider
        .create_session()
        .await
        .expect("create remote session");
    let tool = |name: &str| ToolDefinition {
        name: name.to_string(),
        tool_name: ToolName::plain(name),
        description: String::new(),
        kind: CodeModeToolKind::Function,
        input_schema: None,
        signature: None,
        input_schema_max_bytes: None,
        output_schema: None,
    };

    let mut oversized_argument = execute_request(&format!(
        r#"
try {{
    await tools.big_argument({{ value: "x".repeat({MAX_FRAME_BYTES}) }});
}} catch (_) {{
    text("argument rejected");
}}
"#
    ));
    oversized_argument.enabled_tools = vec![tool("big_argument")];
    oversized_argument.yield_time_ms = Some(60_000);
    let actual = execute_to_terminal(
        &session,
        oversized_argument,
        Arc::new(OversizedResultDelegate),
    )
    .await;
    assert_eq!(
        actual,
        RuntimeResponse::Result {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: cell_id("1"),
            content_items: vec![FunctionCallOutputContentItem::InputText {
                text: "argument rejected".to_string(),
            }],
            result_buffered_for: Duration::ZERO,
            error_text: None,
        }
    );

    let mut oversized_result = execute_request(
        r#"
try {
    await tools.big_result({});
} catch (_) {
    text("result rejected");
}
"#,
    );
    oversized_result.enabled_tools = vec![tool("big_result")];
    oversized_result.yield_time_ms = Some(60_000);
    let actual = execute_to_terminal(
        &session,
        oversized_result,
        Arc::new(OversizedResultDelegate),
    )
    .await;
    assert_eq!(
        actual,
        RuntimeResponse::Result {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: cell_id("2"),
            content_items: vec![FunctionCallOutputContentItem::InputText {
                text: "result rejected".to_string(),
            }],
            result_buffered_for: Duration::ZERO,
            error_text: None,
        }
    );

    let actual = execute(
        &session,
        execute_request(r#"text("still alive");"#),
        Arc::new(OversizedResultDelegate),
    )
    .await;
    assert_eq!(
        actual,
        RuntimeResponse::Result {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: cell_id("3"),
            content_items: vec![FunctionCallOutputContentItem::InputText {
                text: "still alive".to_string(),
            }],
            result_buffered_for: Duration::ZERO,
            error_text: None,
        }
    );
    session.shutdown().await.expect("shutdown remote session");
}

#[tokio::test]
async fn oversized_initial_response_does_not_close_the_shared_host() {
    let provider = ProcessOwnedGrpcCodeModeSessionProvider::with_host_program(
        codex_utils_cargo_bin::cargo_bin("codex-code-mode-host").expect("host binary"),
    );
    let session = provider
        .create_session()
        .await
        .expect("create remote session");
    let started = session
        .execute(
            execute_request(&format!(r#"text("x".repeat({MAX_FRAME_BYTES}));"#)),
            Arc::new(RecordingDelegate::default()),
            /*preempt*/ None,
        )
        .await
        .expect("start oversized response");
    let error = started
        .initial_response()
        .await
        .expect_err("oversized initial response should fail");
    assert!(
        error.contains("message length too large"),
        "unexpected error: {error}"
    );

    // The default session still returns raw output after the oversized gRPC message failed.
    let actual = execute(
        &session,
        ExecuteRequest {
            max_output_tokens: Some(5),
            yield_time_ms: Some(60_000),
            ..execute_request("text('x'.repeat(2 * 1024 * 1024));")
        },
        Arc::new(RecordingDelegate::default()),
    )
    .await;
    assert_eq!(
        actual,
        RuntimeResponse::Result {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: cell_id("2"),
            content_items: vec![FunctionCallOutputContentItem::InputText {
                text: "x".repeat(2 * 1024 * 1024),
            }],
            result_buffered_for: Duration::ZERO,
            error_text: None,
        }
    );
    session.shutdown().await.expect("shutdown remote session");

    // With Server truncation negotiated, a script error larger than the gRPC message limit still returns.
    let session = provider
        .create_session_with_options(CodeModeSessionOptions {
            output_truncation: CodeModeOutputTruncation::Server,
            ..Default::default()
        })
        .await
        .expect("open server-truncated session");
    let mut request = execute_request("throw 'begin:' + 'X'.repeat(65 * 1024 * 1024) + ':end';");
    request.max_output_tokens = Some(5);
    request.yield_time_ms = Some(60_000);
    let response = execute(&session, request, Arc::new(RecordingDelegate::default())).await;
    let RuntimeResponse::Result {
        content_items,
        error_text: Some(error),
        ..
    } = response
    else {
        panic!("expected completed error within the gRPC message limit");
    };
    assert!(error.starts_with("begin:") && error.ends_with(":end"));
    assert!(error.len() > 20 && error.len() <= 64 * 1024);
    assert!(
        matches!(content_items.last(), Some(FunctionCallOutputContentItem::InputText { text }) if text.ends_with(":end"))
    );
    session.shutdown().await.expect("shutdown remote session");
}

#[cfg(unix)]
#[tokio::test]
async fn child_process_loss_cleans_up_and_rebuilds_the_shared_host() {
    let host_program =
        codex_utils_cargo_bin::cargo_bin("codex-code-mode-host").expect("host binary");
    let proxy_dir = tempfile::tempdir().expect("create host proxy directory");
    let proxy_program = proxy_dir.path().join("host-proxy.sh");
    let pid_path = proxy_dir.path().join("host.pid");
    codex_utils_cargo_bin::write_executable(
        &proxy_program,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > '{}'\nexec '{}'\n",
            pid_path.display(),
            host_program.display()
        ),
    )
    .expect("write host proxy");
    let mut permissions = std::fs::metadata(&proxy_program)
        .expect("host proxy metadata")
        .permissions();
    permissions.set_mode(/*mode*/ 0o700);
    std::fs::set_permissions(&proxy_program, permissions).expect("make host proxy executable");

    let provider = ProcessOwnedGrpcCodeModeSessionProvider::with_host_program(proxy_program);
    let (delegate_a, mut events_a) = CancellationDelegate::new();
    let delegate_b = Arc::new(RecordingDelegate::default());
    let session_a = provider
        .create_session()
        .await
        .expect("create first remote session");
    let session_b = provider
        .create_session()
        .await
        .expect("create second remote session");

    let mut request_a = execute_request("await tools.tool_call_slow({});");
    request_a.yield_time_ms = Some(1);
    request_a.enabled_tools = vec![ToolDefinition {
        name: "tool_call_slow".to_string(),
        tool_name: ToolName::plain("tool_call_slow"),
        description: String::new(),
        kind: CodeModeToolKind::Function,
        input_schema: None,
        signature: None,
        input_schema_max_bytes: None,
        output_schema: None,
    }];
    let started_a = session_a
        .execute(request_a, delegate_a.clone(), /*preempt*/ None)
        .await
        .expect("start first cell");
    let cell_a = started_a.cell_id.clone();
    let actual = started_a
        .initial_response()
        .await
        .expect("first initial response");
    assert_eq!(
        actual,
        RuntimeResponse::Yielded {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: cell_a.clone(),
            content_items: Vec::new(),
        }
    );
    assert_eq!(
        next_callback_event(&mut events_a).await,
        CallbackEvent::Started("tool_call_slow".to_string())
    );

    let mut request_b = execute_request("await new Promise(() => {});");
    request_b.yield_time_ms = Some(1);
    let started_b = session_b
        .execute(request_b, delegate_b.clone(), /*preempt*/ None)
        .await
        .expect("start second cell");
    let cell_b = started_b.cell_id.clone();
    let actual = started_b
        .initial_response()
        .await
        .expect("second initial response");
    assert_eq!(
        actual,
        RuntimeResponse::Yielded {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: cell_b.clone(),
            content_items: Vec::new(),
        }
    );

    let wait_a_session = Arc::clone(&session_a);
    let wait_a_cell = cell_a.clone();
    let wait_a = tokio::spawn(async move {
        wait_a_session
            .wait(
                WaitRequest {
                    cell_id: wait_a_cell,
                    yield_time_ms: 60_000,
                    max_output_tokens: None,
                },
                /*preempt*/ None,
            )
            .await
    });
    let wait_b_session = Arc::clone(&session_b);
    let wait_b_cell = cell_b.clone();
    let wait_b = tokio::spawn(async move {
        wait_b_session
            .wait(
                WaitRequest {
                    cell_id: wait_b_cell,
                    yield_time_ms: 60_000,
                    max_output_tokens: None,
                },
                /*preempt*/ None,
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let pid = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(pid) = std::fs::read_to_string(&pid_path)
                && let Ok(pid) = pid.trim().parse::<u32>()
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("host pid timeout");
    let kill_status = std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .expect("kill host process");
    assert!(kill_status.success());

    assert!(
        tokio::time::timeout(Duration::from_secs(5), wait_a)
            .await
            .expect("first wait failure timeout")
            .expect("first wait task")
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(5), wait_b)
            .await
            .expect("second wait failure timeout")
            .expect("second wait task")
            .is_err()
    );
    delegate_a.slow_tool_cancelled().await;
    assert_eq!(
        next_callback_event(&mut events_a).await,
        CallbackEvent::CellClosed(cell_a)
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if delegate_b
                .closed_cells
                .lock()
                .expect("closed cells lock")
                .contains(&cell_b)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("unrelated session cleanup timeout");

    // The first operation reports the lost generation before a caller can run
    // new work against the replacement host.
    let reset = session_b
        .execute(
            execute_request("text('must not replay');"),
            delegate_b.clone(),
            /*preempt*/ None,
        )
        .await
        .err()
        .expect("report the lost session");
    assert!(
        reset.contains("Stored values and running cells were lost"),
        "{reset}"
    );

    let actual = execute(
        &session_b,
        execute_request(r#"text("replacement");"#),
        delegate_b.clone(),
    )
    .await;
    assert_eq!(
        actual,
        RuntimeResponse::Result {
            code_mode_host_duration: actual.code_mode_host_duration(),
            cell_id: cell_id("g3:1"),
            content_items: vec![FunctionCallOutputContentItem::InputText {
                text: "replacement".to_string(),
            }],
            result_buffered_for: Duration::ZERO,
            error_text: None,
        }
    );
    let stale_error = session_b
        .wait(
            WaitRequest {
                cell_id: cell_b.clone(),
                yield_time_ms: 1,
                max_output_tokens: None,
            },
            /*preempt*/ None,
        )
        .await
        .expect_err("stale cell should be rejected");
    assert!(stale_error.contains("stale code-mode host generation"));

    tokio::time::timeout(Duration::from_secs(5), session_a.shutdown())
        .await
        .expect("failed session shutdown timeout")
        .expect("shutdown failed session");
    tokio::time::timeout(Duration::from_secs(5), session_b.shutdown())
        .await
        .expect("unrelated session shutdown timeout")
        .expect("shutdown replacement session");

    assert!(matches!(
        events_a.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}
