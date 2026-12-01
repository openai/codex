//! Use a process-wide subscriber so another test cannot disable shared core callsites
//! while the startup task and regular turn are running.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use anyhow::Context as _;
use codex_api::WS_REQUEST_HEADER_TRACEPARENT_CLIENT_METADATA_KEY;
use codex_api::WS_REQUEST_HEADER_TRACESTATE_CLIENT_METADATA_KEY;
use codex_protocol::protocol::W3cTraceContext;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::start_websocket_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use opentelemetry_sdk::trace::SdkTracerProvider;
use pretty_assertions::assert_eq;
use tracing::Instrument;
use tracing_subscriber::filter::dynamic_filter_fn;
use tracing_subscriber::layer::SubscriberExt;

#[tokio::test(flavor = "current_thread")]
async fn websocket_startup_prewarm_propagates_trace() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let include_prewarm_span = Arc::new(AtomicBool::new(false));
    let filter_setting = Arc::clone(&include_prewarm_span);
    let exported = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry()
            .with(
                tracing_opentelemetry::layer().with_tracer(provider.tracer("startup-prewarm-test")),
            )
            .with(dynamic_filter_fn(move |meta, _| {
                *meta.level() <= tracing::Level::INFO
                    && (meta.name() != "startup_prewarm" || filter_setting.load(Ordering::Relaxed))
            })),
    )?;

    for enabled in [false, true] {
        exported.reset();
        include_prewarm_span.store(enabled, Ordering::Relaxed);
        assert_prewarm_and_turn_trace(&exported, enabled).await?;
    }
    Ok(())
}

async fn assert_prewarm_and_turn_trace(
    exported: &InMemorySpanExporter,
    include_prewarm_span: bool,
) -> anyhow::Result<()> {
    let request_span = |trace_id: &str, tracestate: &str| {
        let span = tracing::info_span!(parent: None, "request");
        assert!(codex_otel::set_parent_from_w3c_trace_context(
            &span,
            &W3cTraceContext {
                traceparent: Some(format!("00-{trace_id}-0000000000000001-01")),
                tracestate: Some(tracestate.to_string()),
            }
        ));
        span
    };
    let start_trace_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let turn_trace_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let later_turn_trace_id = "cccccccccccccccccccccccccccccccc";
    let server = start_websocket_server(vec![vec![
        vec![ev_response_created("warm-1"), ev_completed("warm-1")],
        vec![
            ev_response_created("resp-1"),
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-1"),
        ],
        vec![
            ev_response_created("resp-2"),
            ev_assistant_message("msg-2", "done again"),
            ev_completed("resp-2"),
        ],
    ]])
    .await;
    let test = test_codex()
        .build_with_websocket_server(&server)
        .instrument(request_span(start_trace_id, "vendor=start"))
        .await?;
    let warmup = server
        .wait_for_request(/*connection_index*/ 0, /*request_index*/ 0)
        .await
        .body_json();
    assert_eq!(warmup["type"], "response.create");
    assert_eq!(warmup["generate"], false);

    test.submit_text_turn("hello")
        .instrument(request_span(turn_trace_id, "vendor=turn"))
        .await?;
    let handshake = server.single_handshake();
    let connection = server.single_connection();
    assert_eq!(connection.len(), 2);
    let turn = connection[1].body_json();
    assert_eq!(turn["type"], "response.create");
    assert_eq!(turn.get("generate"), None);

    let assert_trace =
        |parent: Option<&str>, state: Option<&str>, expected_id: &str, expected_state: &str| {
            // Each carrier can have its own span ID within the originating trace.
            assert_eq!(
                parent.and_then(|value| value.split('-').nth(1)),
                Some(expected_id)
            );
            assert_eq!(state, Some(expected_state));
        };
    assert_trace(
        handshake.header("traceparent").as_deref(),
        handshake.header("tracestate").as_deref(),
        start_trace_id,
        "vendor=start",
    );
    for (frame, expected_id, expected_state) in [
        (&warmup, start_trace_id, "vendor=start"),
        (&turn, turn_trace_id, "vendor=turn"),
    ] {
        let metadata = &frame["client_metadata"];
        assert_trace(
            metadata[WS_REQUEST_HEADER_TRACEPARENT_CLIENT_METADATA_KEY].as_str(),
            metadata[WS_REQUEST_HEADER_TRACESTATE_CLIENT_METADATA_KEY].as_str(),
            expected_id,
            expected_state,
        );
    }
    test.submit_text_turn("hello again")
        .instrument(request_span(later_turn_trace_id, "vendor=later"))
        .await?;
    test.codex.shutdown_and_wait().await?;
    server.shutdown().await;

    let spans = exported.get_finished_spans()?;
    let resolve_spans: Vec<_> = spans
        .iter()
        .filter(|span| span.name == "startup_prewarm.resolve")
        .collect();
    let [resolve] = resolve_spans.as_slice() else {
        panic!("expected one prewarm resolution across both turns, got {resolve_spans:?}");
    };
    let first_turn = spans
        .iter()
        .find(|span| {
            span.name == "session_task.turn"
                && span.span_context.trace_id().to_string() == turn_trace_id
        })
        .context("first turn span")?;
    assert_eq!(
        resolve.span_context.trace_id(),
        first_turn.span_context.trace_id()
    );
    assert_eq!(resolve.parent_span_id, first_turn.span_context.span_id());
    let prewarm = spans.iter().find(|span| span.name == "startup_prewarm");
    let expected_links = if include_prewarm_span {
        let prewarm = prewarm.context("startup prewarm span")?;
        assert_eq!(prewarm.span_context.trace_id().to_string(), start_trace_id);
        vec![(
            prewarm.span_context.trace_id(),
            prewarm.span_context.span_id(),
        )]
    } else {
        assert!(prewarm.is_none());
        Vec::new()
    };
    let actual_links: Vec<_> = resolve
        .links
        .links
        .iter()
        .map(|link| (link.span_context.trace_id(), link.span_context.span_id()))
        .collect();
    assert_eq!(actual_links, expected_links);
    Ok(())
}
