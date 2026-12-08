//! Dynamic tool calls remain independent while waiting for client responses.

use super::*;
use codex_protocol::dynamic_tools::DynamicToolCallResult;
use pretty_assertions::assert_eq;

#[test_case::test_case(ToolMode::CodeMode; "exec")]
#[test_case::test_case(ToolMode::CodeModeOnly; "yield_then_wait")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_mode_dynamic_calls_share_one_blocking_stage(mode: ToolMode) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let yield_first = mode == ToolMode::CodeModeOnly;
    let observer = Arc::new(ResponseIdObserver::default());
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.tool_lifecycle_contributor(observer.clone());
    let mut builder = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_model_info_override("gpt-5.5", move |model_info| {
            model_info.use_responses_lite = true;
            model_info.tool_mode = Some(mode);
        })
        .with_config(|config| {
            config.features.enable(Feature::CodeMode).unwrap();
            config.features.enable(Feature::CriticalPathTiming).unwrap();
        });
    let mut test = builder.build_with_auto_env(&server).await?;
    let new_thread = test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
                name: "lookup".to_string(),
                description: "Look up a value by key.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "required": ["key"],
                    "additionalProperties": false,
                }),
                output_schema: None,
                defer_loading: false,
            })],
            ..StartThreadOptions::new(test.config.clone())
        })
        .await?;
    test.codex = new_thread.thread;
    test.session_configured = new_thread.session_configured;

    let code = r#"
const pending = Promise.all([
  tools.lookup({ key: "A" }),
  tools.lookup({ key: "B" }),
  tools.lookup({ key: "C" }).then(r => [r.isError, r.structuredContent.items, r.structuredContent.body.length]),
  tools.lookup({ key: "D" }),
  tools.lookup({ key: "E" }).then(r => r.structuredContent),
]);
YIELD_FIRST
const results = await pending;
await new Promise(resolve => setTimeout(resolve, 10));
text(JSON.stringify(results));
"#
    .replace("YIELD_FIRST", if yield_first { "yield_control();" } else { "" });
    responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_custom_tool_call("call-1", "exec", &code),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    if yield_first {
        responses::mount_sse_once(
            &server,
            sse(vec![
                ev_response_created("resp-wait"),
                responses::ev_function_call("call-wait", "wait", r#"{"cell_id":"1"}"#),
                ev_completed("resp-wait"),
            ]),
        )
        .await;
    }
    let reply = responses::mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-2"),
        ]),
    )
    .await;

    let start = Instant::now();
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Look up five values concurrently.".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;

    // No response is submitted until all calls are waiting for the client.
    let mut pending = Vec::new();
    for _ in 0..5 {
        pending.push(
            wait_for_event_match(&test.codex, |event| match event {
                EventMsg::DynamicToolCallRequest(request) => Some(request.clone()),
                _ => None,
            })
            .await,
        );
    }
    assert_ne!(pending[0].call_id, pending[1].call_id);

    if yield_first {
        tokio::time::timeout(Duration::from_secs(10), observer.wait_started.notified()).await?;
    }
    let held_start = Instant::now();
    let observe = codex_core::test_support::observe_turn_timing(&test.codex)
        .await
        .expect("active turn");
    // Sampling can outlast dispatch. Hold the replies until the turn is blocked on tools.
    let held_end = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let now = Instant::now();
            let [_, _, tools, _, unknown] = observe(held_start, now).expect("live Code Mode path");
            if !tools.is_zero() || !unknown.is_zero() {
                break now;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    for request in pending.into_iter().rev() {
        let key = request.arguments["key"].as_str().unwrap();
        let response = match key {
            "C" => DynamicToolCallResult::StructuredContent {
                success: true,
                structured_content: serde_json::json!({
                    "items": [{"id":"🌿","active":true,"value":null}],
                    "body": "x".repeat(1_100_000),
                }),
            },
            "D" => DynamicToolCallResult::Error {
                error_message: "value-D".to_owned(),
            },
            "E" => DynamicToolCallResult::StructuredContent {
                success: true,
                structured_content: serde_json::json!([{}, [], "\n\\\""]),
            },
            _ => DynamicToolCallResult::ContentItems(DynamicToolResponse {
                success: key == "A",
                content_items: vec![DynamicToolCallOutputContentItem::InputText {
                    text: format!(r#"{{"key":"{key}"}}"#),
                }],
            }),
        };
        test.codex
            .submit(Op::DynamicToolResult {
                id: request.call_id,
                response,
            })
            .await?;
    }
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let held = held_end - held_start;
    let [_, review, tools, _, unknown] =
        observe(start, Instant::now()).expect("complete Code Mode path");
    assert_eq!(
        observe(held_start, held_end),
        Some([
            Duration::ZERO,
            Duration::ZERO,
            held,
            Duration::ZERO,
            Duration::ZERO
        ])
    );
    assert!(tools >= held + Duration::from_millis(10));
    assert_eq!((review, unknown), (Duration::ZERO, Duration::ZERO));

    let request = reply.single_request();
    let output = if yield_first {
        let items = function_tool_output_items(&request, "call-wait");
        text_item(&items, /*index*/ 1).to_owned()
    } else {
        custom_tool_output_last_non_empty_text(&request, "call-1")
            .expect("the completed program should emit its results")
    };
    assert_eq!(
        serde_json::from_str::<Value>(&output)?,
        serde_json::json!([r#"{"key":"A"}"#, r#"{"key":"B"}"#, [false, [{"id":"🌿","active":true,"value":null}], 1_100_000], {"isError":true,"content":[{"type":"text","text":"value-D"}]}, [{}, [], "\n\\\""]])
    );
    Ok(())
}
