//! Verifies that refreshes consume their own causes and preserve concurrent work.

use super::*;
use opentelemetry::trace::TracerProvider;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use opentelemetry_sdk::trace::SdkTracerProvider;
use pretty_assertions::assert_eq;
use tracing_subscriber::prelude::*;

#[test]
fn next_turn_reprojection_is_not_claimed_by_prewarm() {
    let refresh = McpRefresh::new();
    let thread_id = ThreadId::new();
    refresh.request_for_next_turn();
    refresh.request_for_next_turn();
    assert!(refresh.claim(thread_id).is_none());
    refresh.invalidate(McpRefreshReason::McpConfigReloaded);
    let mut prewarm = refresh.claim(thread_id).expect("unrelated refresh");
    prewarm.published = true;
    drop(prewarm);
    assert!(refresh.claim_for_turn_start());
    assert!(!refresh.claim_for_turn_start());
}

#[test]
fn refresh_keeps_concurrent_invalidations_and_restores_unpublished_causes() {
    let thread_id = ThreadId::new();
    let refresh = McpRefresh::new();
    refresh.invalidate(McpRefreshReason::McpConfigReloaded);
    let claimed = refresh.claim(thread_id).expect("pending");
    refresh.invalidate(McpRefreshReason::RuntimeAuthChanged);
    drop(claimed);

    let mut retry = refresh.claim(thread_id).expect("retry");
    assert_eq!(
        retry.reasons,
        BTreeSet::from([
            McpRefreshReason::RuntimeAuthChanged,
            McpRefreshReason::McpConfigReloaded,
            McpRefreshReason::PreviousRefreshUnpublished
        ])
    );
    refresh.invalidate(McpRefreshReason::RuntimeAuthChanged);
    retry.published = true;
    drop(retry);

    let mut next = refresh.claim(thread_id).expect("new invalidation");
    assert_eq!(
        next.reasons,
        BTreeSet::from([McpRefreshReason::RuntimeAuthChanged])
    );
    next.published = true;
    drop(next);
    assert!(refresh.claim(thread_id).is_none());
}

#[tokio::test]
async fn wait_overlaps_hold_on_same_gate() -> anyhow::Result<()> {
    let exported = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    let subscriber = tracing_subscriber::registry().with(
        tracing_opentelemetry::layer()
            .with_tracer(provider.tracer("mcp-refresh-test"))
            .with_filter(tracing_subscriber::filter::filter_fn(
                codex_otel::OtelProvider::trace_export_filter,
            )),
    );
    let _interest_cache_guard =
        tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _subscriber_guard = tracing::subscriber::set_default(subscriber);
    let refresh = McpRefresh::new();

    let owner = refresh.acquire("background").await?;
    let mut waiter = Box::pin(refresh.acquire("turn"));
    assert!(futures::poll!(waiter.as_mut()).is_pending());
    drop(owner);
    drop(waiter.await?);

    let spans = exported.get_finished_spans()?;
    let gate = opentelemetry::KeyValue::new("mcp.refresh.gate_id", refresh.gate_id.to_string());
    let span = |name: &str, operation: &'static str| {
        let op = opentelemetry::KeyValue::new("mcp.refresh.operation", operation);
        spans
            .iter()
            .find(|s| s.name == name && s.attributes.contains(&op) && s.attributes.contains(&gate))
            .expect("exported permit span")
    };
    let hold = span("mcp.runtime.refresh_hold", "background");
    let wait = span("mcp.runtime.refresh_wait", "turn");
    let next = span("mcp.runtime.refresh_hold", "turn");
    assert!(hold.start_time <= wait.start_time);
    assert!(wait.start_time <= hold.end_time);
    assert!(hold.end_time <= wait.end_time);
    assert!(wait.end_time <= next.start_time);
    Ok(())
}
