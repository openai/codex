//! Cross-trace admission links and phase boundaries through a real blocked tool.
//! Each case uses an isolated process so SQLite workers share its tracing collector.

use assert_matches::assert_matches;
use codex_core::RecoverTurnRequest;
use codex_core::StartIfIdleSubmission;
use codex_core::StartThreadOptions;
use codex_core::SteerSubmission;
use codex_core::TurnInputRequest;
use codex_core::TurnInputSubmission;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::user_input::UserInput;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::test_codex;
use core_test_support::tracing::run_in_trace_subprocess;
use core_test_support::wait_for_event;
use opentelemetry::KeyValue;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::trace::SpanData;
use pretty_assertions::assert_eq;
use std::time::Duration;
use test_case::test_case;
use tracing_subscriber::prelude::*;

fn attribute(attributes: &[KeyValue], key: &str) -> Option<String> {
    attributes
        .iter()
        .find(|attribute| attribute.key.as_str() == key)
        .map(|attribute| attribute.value.to_string())
}

async fn wait_for_span(
    exported: &InMemorySpanExporter,
    predicate: impl Fn(&SpanData) -> bool,
) -> anyhow::Result<SpanData> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(span) = exported.get_finished_spans()?.into_iter().find(&predicate) {
                break Ok(span);
            }
            tokio::task::yield_now().await;
        }
    })
    .await?
}

#[derive(Clone, Copy)]
enum Finish {
    Reply,
    Interrupt,
}

#[test_case(Finish::Reply, false; "reply_disabled")]
#[test_case(Finish::Interrupt, true; "interrupt_enabled")]
#[tokio::test(flavor = "current_thread")]
async fn steer_joins_existing_turn_without_extending_sampling(
    finish: Finish,
    critical_path_timing: bool,
) -> anyhow::Result<()> {
    if run_in_trace_subprocess().await? {
        return Ok(());
    }

    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
    let exported = InMemorySpanExporter::default();
    let telemetry = SdkTracerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    tracing_subscriber::registry()
        .with(
            tracing_opentelemetry::layer()
                .with_tracer(telemetry.tracer("turn-phase-test"))
                .with_filter(tracing_subscriber::filter::filter_fn(
                    codex_otel::OtelProvider::trace_export_filter,
                )),
        )
        .try_init()?;
    let server = start_mock_server().await;
    let first = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("first"),
            ev_assistant_message("preamble", "I will check."),
            ev_function_call("gate", "gate", "{}"),
            ev_completed("first"),
        ]),
    )
    .await;
    let mut test = test_codex()
        .with_config(move |config| {
            config
                .features
                .enable(codex_features::Feature::RuntimeMetrics)
                .expect("runtime metrics feature can be configured");
            config
                .features
                .set_enabled(
                    codex_features::Feature::CriticalPathTiming,
                    critical_path_timing,
                )
                .expect("critical path capture can be configured independently");
        })
        .build_with_auto_env(&server)
        .await?;
    let thread = test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
                name: "gate".to_string(),
                description: "Wait for the host.".to_string(),
                input_schema: serde_json::json!({"type": "object", "properties": {}}),
                output_schema: None,
                defer_loading: false,
            })],
            ..StartThreadOptions::new(test.config.clone())
        })
        .await?;
    let thread_id = thread.thread_id.to_string();
    test.codex = thread.thread;
    let input = |text: &str| {
        TurnInputRequest::user_input(vec![UserInput::Text {
            text: text.to_string(),
            text_elements: Vec::new(),
        }])
    };
    let initial = tracing::info_span!(parent: None, "initial_request");
    test.codex
        .start_or_steer_turn(
            input("Start checking").with_trace(codex_otel::span_w3c_trace_context(&initial)),
        )
        .await?;
    let EventMsg::DynamicToolCallRequest(call) = wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::DynamicToolCallRequest(_))
    })
    .await
    else {
        unreachable!();
    };
    first.single_request();
    let timing_start = std::time::Instant::now();
    let observe_timing = codex_core::test_support::observe_turn_timing(&test.codex)
        .await
        .expect("active turn");
    // The tool is still blocked. Sampling must already be exportable, even though
    // the dispatch future and its trace remain alive until the host responds.
    let sampling = wait_for_span(&exported, |span| span.name == "codex.sampling").await?;
    let steer = tracing::info_span!(parent: None, "steer_request");
    let request = input("New question").with_trace(codex_otel::span_w3c_trace_context(&steer));
    match finish {
        Finish::Reply => assert_matches!(
            test.codex.start_or_steer_turn(request).await?,
            TurnInputSubmission::Steered { turn_id: actual, root_turn_id: root, user_item_uuid: Some(_) }
            if actual == call.turn_id && root == call.turn_id
        ),
        Finish::Interrupt => assert_matches!(
            test.codex.steer_turn(request, call.turn_id.clone()).await?,
            SteerSubmission::Steered { turn_id: actual, user_item_uuid: Some(_) } if actual == call.turn_id
        ),
    }
    let stale = tracing::info_span!(parent: None, "stale_request");
    assert!(matches!(
        test.codex
            .steer_turn(
                input("Stale steer").with_trace(codex_otel::span_w3c_trace_context(&stale)),
                "stale-turn".to_string(),
            )
            .await?,
        SteerSubmission::NotSubmitted { .. }
    ));
    match finish {
        Finish::Reply => {
            let reply = mount_sse_once(
                &server,
                sse(vec![
                    ev_response_created("second"),
                    ev_assistant_message("answer", "Here is the answer."),
                    ev_completed("second"),
                ]),
            )
            .await;
            test.codex
                .submit(Op::DynamicToolResponse {
                    id: call.call_id.clone(),
                    response: DynamicToolResponse {
                        content_items: Vec::new(),
                        success: true,
                    },
                })
                .await?;
            wait_for_event(&test.codex, |event| {
                matches!(event, EventMsg::TurnComplete(_))
            })
            .await;
            assert!(
                reply
                    .single_request()
                    .message_input_texts("user")
                    .contains(&"New question".to_string())
            );
        }
        Finish::Interrupt => {
            test.codex.submit(Op::Interrupt).await?;
            wait_for_event(&test.codex, |event| {
                matches!(event, EventMsg::TurnAborted(_))
            })
            .await;
            let closed_at = std::time::Instant::now();
            let captured = observe_timing(timing_start, closed_at);
            let reply = mount_sse_once(
                &server,
                sse(vec![
                    ev_response_created("recovered"),
                    ev_assistant_message("answer", "Recovered answer."),
                    ev_completed("recovered"),
                ]),
            )
            .await;
            let recovery = tracing::info_span!(parent: None, "recovery_request");
            assert_eq!(
                test.codex
                    .recover_turn_if_idle(RecoverTurnRequest {
                        turn_id: call.turn_id.clone(),
                        thread_settings: Default::default(),
                        trace: codex_otel::span_w3c_trace_context(&recovery),
                        prompt_cache_ttl: None,
                        cyber_access_program: None,
                    })
                    .await?,
                StartIfIdleSubmission::Started {
                    user_item_uuid: None,
                    root_turn_id: call.turn_id.clone(),
                    turn_id: call.turn_id.clone()
                }
            );
            wait_for_event(&test.codex, |event| {
                matches!(event, EventMsg::TurnComplete(_))
            })
            .await;
            reply.single_request();
            // Recovery reuses a turn ID, but must not mutate the closed capture.
            assert_eq!(observe_timing(timing_start, closed_at), captured);
            drop(recovery);
            let recovery = wait_for_span(&exported, |span| span.name == "recovery_request").await?;
            let admitted = wait_for_span(&exported, |span| {
                span.name == "codex.turn_input"
                    && span.span_context.trace_id() == recovery.span_context.trace_id()
            })
            .await?;
            assert_ne!(
                admitted.span_context.trace_id(),
                sampling.span_context.trace_id()
            );
            assert_eq!(
                (
                    attribute(&admitted.attributes, "conversation.id"),
                    attribute(&admitted.attributes, "turn.id"),
                ),
                (Some(thread_id.clone()), Some(call.turn_id.clone()))
            );
        }
    }
    let timing_end = std::time::Instant::now();
    let totals = observe_timing(timing_start, timing_end);
    if critical_path_timing {
        let [_, review, tools, _, unknown] = totals.expect("captured direct-tool path");
        assert!(tools > Duration::ZERO);
        assert_eq!((review, unknown), (Duration::ZERO, Duration::ZERO));
    } else {
        assert_eq!(totals, None);
    }
    // The task can close while the incoming requests and session are still open.
    let task = wait_for_span(&exported, |span| {
        span.name == "session_task.turn"
            && span.span_context.trace_id() == sampling.span_context.trace_id()
    })
    .await?;
    test.codex.submit(Op::Shutdown).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::ShutdownComplete)
    })
    .await;
    drop(initial);
    drop(steer);
    drop(stale);
    // ShutdownComplete can precede the final dispatch span's drop. Wait for
    // its exported ready event rather than racing the last task cleanup.
    let tool_span = wait_for_span(&exported, |span| {
        span.events.events.iter().any(|event| {
            event.name == "codex.tool_result_ready"
                && attribute(&event.attributes, "call_id").as_deref() == Some(call.call_id.as_str())
        })
    })
    .await?;
    let run_turn = wait_for_span(&exported, |span| span.name == "run_turn").await?;
    let spans = exported.get_finished_spans()?;
    let dispatch_for = |request: &str| {
        let parent = spans
            .iter()
            .find(|span| span.name == request)
            .unwrap_or_else(|| panic!("missing request span {request}"));
        spans
            .iter()
            .find(|span| {
                span.name == "op.dispatch.turn_input"
                    && span.span_context.trace_id() == parent.span_context.trace_id()
                    && span.parent_span_id == parent.span_context.span_id()
            })
            .unwrap_or_else(|| panic!("missing dispatch parented to {request}"))
    };
    assert!(dispatch_for("initial_request").links.is_empty());
    assert!(dispatch_for("stale_request").links.is_empty());
    let steer = dispatch_for("steer_request");
    assert_eq!(steer.links.len(), 1);
    assert_eq!(steer.links[0].span_context, task.span_context);
    assert!(steer.end_time <= task.end_time);
    let dispatch = spans
        .iter()
        .find(|span| {
            attribute(&span.attributes, "call_id").as_deref() == Some(call.call_id.as_str())
                && attribute(&span.attributes, "tool_source").as_deref() == Some("direct")
        })
        .expect("tool dispatch can be joined without following parent spans");
    assert_eq!(
        [&run_turn.attributes, &dispatch.attributes].map(|attributes| (
            attribute(attributes, "conversation.id"),
            attribute(attributes, "turn.id"),
        )),
        std::array::from_fn::<_, 2, _>(|_| (Some(thread_id.clone()), Some(call.turn_id.clone())))
    );
    let accepted = spans
        .iter()
        .find(|span| {
            span.name == "codex.turn_input"
                && span.span_context.trace_id() == steer.span_context.trace_id()
        })
        .expect("accepted input span exported in the steer trace");
    let blocking = spans
        .iter()
        .find(|span| {
            attribute(&span.attributes, "codex.turn.phase").as_deref() == Some("tool_blocking")
        })
        .expect("tool-blocking phase span exported");
    assert_ne!(
        accepted.span_context.trace_id(),
        sampling.span_context.trace_id()
    );
    assert_eq!(
        [
            &accepted.attributes,
            &sampling.attributes,
            &blocking.attributes
        ]
        .map(|attributes| (
            attribute(attributes, "conversation.id").expect("span has a conversation ID"),
            attribute(attributes, "turn.id").expect("span has a turn ID"),
        )),
        std::array::from_fn::<_, 3, _>(|_| (thread_id.clone(), call.turn_id.clone()))
    );
    assert!(sampling.end_time <= accepted.start_time);
    assert!(sampling.end_time <= blocking.start_time);
    assert!(accepted.end_time <= blocking.end_time);
    let ready = tool_span
        .events
        .events
        .iter()
        .find(|event| {
            event.name == "codex.tool_result_ready"
                && attribute(&event.attributes, "call_id").as_deref() == Some(call.call_id.as_str())
        })
        .expect("gated tool result-ready event exported");
    let dispatch_to_ready_ms = attribute(&ready.attributes, "dispatch_to_result_ready_ms")
        .expect("completion carries its own timing")
        .parse::<f64>()?;
    assert!(dispatch_to_ready_ms.is_finite() && dispatch_to_ready_ms >= 0.0);
    assert!(accepted.end_time <= ready.timestamp);
    assert!(ready.timestamp <= blocking.end_time);
    let expected_counts = match finish {
        Finish::Reply => vec!["2"],
        Finish::Interrupt => vec!["1", "1"],
    };
    // Profiles are recorded during task finalization, after run_turn ends, and
    // exported when their enclosing spans close. ShutdownComplete does not join
    // detached task cleanup, so wait for every completion before reading counts.
    let mut profiles = tokio::time::timeout(Duration::from_secs(/* secs */ 10), async {
        loop {
            let profiles: Vec<_> = exported
                .get_finished_spans()?
                .iter()
                .flat_map(|span| span.events.events.iter())
                .filter(|event| {
                    event.name == "codex.turn_profile"
                        && attribute(&event.attributes, "turn_id").as_deref()
                            == Some(call.turn_id.as_str())
                })
                .map(|event| {
                    (
                        attribute(&event.attributes, "conversation.id"),
                        attribute(&event.attributes, "sampling_request_count"),
                        attribute(&event.attributes, "sampling_retry_count"),
                    )
                })
                .collect();
            if profiles.len() >= expected_counts.len() {
                break anyhow::Ok(profiles);
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    profiles.sort();
    assert_eq!(
        profiles,
        expected_counts
            .into_iter()
            .map(|count| (
                Some(thread_id.clone()),
                Some(count.to_string()),
                Some("0".to_string())
            ))
            .collect::<Vec<_>>()
    );
    Ok(())
}
