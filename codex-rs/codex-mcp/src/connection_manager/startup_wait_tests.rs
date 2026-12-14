//! Checks the exported binding startup wait tree at the production trace filter.
#![cfg(test)]

use super::*;
use opentelemetry::KeyValue;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::trace::SpanData;
use pretty_assertions::assert_eq;
use tracing_subscriber::prelude::*;

const SERVER_WAIT: &str = "mcp.binding.server_startup_wait";

fn trace_startup() -> (
    InMemorySpanExporter,
    SdkTracerProvider,
    tracing::subscriber::DefaultGuard,
) {
    let exported = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    let subscriber = tracing_subscriber::registry().with(
        tracing_opentelemetry::layer()
            .with_tracer(provider.tracer("mcp-startup-test"))
            .with_filter(tracing_subscriber::filter::filter_fn(|meta| {
                *meta.level() <= tracing::Level::INFO
                    && codex_otel::OtelProvider::trace_export_filter(meta)
            })),
    );
    (
        exported,
        provider,
        tracing::subscriber::set_default(subscriber),
    )
}

fn server_wait<'a>(
    spans: &'a [SpanData],
    name: &'static str,
    outcome: &'static str,
) -> &'a SpanData {
    let parent = spans
        .iter()
        .find(|span| span.name == "mcp.binding.startup_wait")
        .expect("aggregate wait");
    let name = KeyValue::new("mcp.server.name", name);
    let outcome = KeyValue::new("outcome", outcome);
    let span = spans
        .iter()
        .find(|span| {
            span.name == SERVER_WAIT
                && span.attributes.contains(&name)
                && span.attributes.contains(&outcome)
        })
        .expect("server wait with expected name and outcome");
    assert_eq!(span.parent_span_id, parent.span_context.span_id());
    assert_eq!(span.span_context.trace_id(), parent.span_context.trace_id());
    assert!(parent.start_time <= span.start_time && span.end_time <= parent.end_time);
    span
}

#[tokio::test(start_paused = true)]
async fn capture_binding_exports_concurrent_server_startup_waits() -> anyhow::Result<()> {
    let (exported, _provider, _subscriber) = trace_startup();
    let mut manager = McpConnectionSet::empty(/*prefix_mcp_tool_names*/ false);
    let fast_name = "fast-server";
    let slow_name = "team/slow.server:v1";
    let (fast, mut fast_started, release_fast) = create_gated_async_managed_client(
        create_test_managed_client(vec![create_test_tool(fast_name, "echo")]).await,
    );
    let (slow, mut slow_started, _hold_slow) =
        create_gated_async_managed_client(create_test_managed_client(vec![]).await);
    manager.insert_test_client(fast_name, fast);
    // Same-named registrations in different scopes each get their own wait span.
    manager.insert_test_client(slow_name, slow);
    let slow_key = McpServerKey::in_environment("private-environment", slow_name);
    let mut slow_view = manager
        .servers
        .remove(&McpServerKey::unscoped(slow_name))
        .unwrap();
    slow_view.metadata.server_key = slow_key.clone();
    manager.servers.insert(slow_key, slow_view);
    manager.insert_test_client(slow_name, create_ready_async_managed_client(vec![]).await);
    let home = tempdir()?;
    let manager = Arc::new(manager);
    let mut config = crate::mcp::tests::test_mcp_config(home.path().to_path_buf());
    let grace = Duration::from_millis(50);
    config.optional_mcp_startup_grace = grace;
    config.server_permissions.insert(
        McpServerKey::unscoped(fast_name),
        McpServerPermissions::Thread,
    );
    let required_plugins = HashSet::new();
    let mut capture = Box::pin(manager.capture_binding_with_metadata(
        Arc::new(config),
        /*plugins_available*/ false,
        /*required_servers*/ &[],
        &required_plugins,
    ));
    assert!(futures::poll!(&mut capture).is_pending());
    fast_started.try_recv()?;
    slow_started.try_recv()?;
    release_fast.send(()).expect("release fast startup");
    assert!(futures::poll!(&mut capture).is_pending());
    assert!(
        exported.get_finished_spans()?.iter().any(|span| {
            span.name == SERVER_WAIT && span.attributes.contains(&KeyValue::new("outcome", "ready"))
        }),
        "the fast wait must close while the slow wait is still pending"
    );
    // Keep the ordering deterministic, then let the actual timer expire so the
    // exported wall-clock timestamps also measure the grace.
    tokio::time::resume();
    let binding = capture.await;
    assert!(
        binding
            .prepare_call(&McpServerKey::unscoped(fast_name), "echo")
            .is_some()
    );

    let spans = exported.get_finished_spans()?;
    assert_eq!(
        spans.iter().filter(|span| span.name == SERVER_WAIT).count(),
        3
    );
    let fast = server_wait(&spans, fast_name, "ready");
    let slow = server_wait(&spans, slow_name, "timeout");
    let complete = server_wait(&spans, slow_name, "already_complete");
    assert_ne!(slow.span_context.span_id(), complete.span_context.span_id());
    let attributes = format!("{:?}", slow.attributes);
    assert!(!attributes.contains("private-environment"));
    assert!(slow.start_time <= fast.end_time && fast.end_time <= slow.end_time);
    // Allow for coarse wall-clock timestamps on some platforms.
    assert!(slow.end_time.duration_since(slow.start_time)? >= grace / 2);

    Ok(())
}

#[tokio::test]
async fn capture_binding_distinguishes_skipped_waits_and_startup_errors() -> anyhow::Result<()> {
    let (exported, _provider, _subscriber) = trace_startup();
    let mut manager = McpConnectionSet::empty(/*prefix_mcp_tool_names*/ false);
    let mut hidden = create_test_tool("complete", "app_only");
    hidden.tool.meta = Some(serde_json::from_value(serde_json::json!({
        "ui": {"visibility": ["app"]}
    }))?);
    manager.insert_test_client(
        "complete",
        create_ready_async_managed_client(vec![create_test_tool("complete", "echo"), hidden]).await,
    );

    let home = tempdir()?;
    let cache = create_codex_apps_tools_cache_context(
        home.path().to_path_buf(),
        /*account_id*/ None,
        /*chatgpt_user_id*/ None,
    );
    store_current_tools(
        &cache,
        vec![create_test_tool(CODEX_APPS_MCP_SERVER_NAME, "cached_tool")],
    );
    let (mut cached, _cached_started, _hold_cached) =
        create_gated_async_managed_client(create_test_managed_client(vec![]).await);
    cached.is_codex_apps_mcp_server = true;
    cached.codex_apps_tools_cache_context = Some(cache);
    manager.insert_test_client(CODEX_APPS_MCP_SERVER_NAME, cached);

    for (name, error) in [
        (
            "failed",
            StartupOutcomeError::Failed {
                error: "sensitive startup detail".to_string(),
                is_authentication_required: false,
                http_status: None,
                retryable_since: None,
                is_ema_authentication_required: false,
                shutdown: None,
            },
        ),
        ("cancelled", StartupOutcomeError::Cancelled),
    ] {
        let mut client = create_ready_async_managed_client(vec![]).await;
        client.startup_complete.store(false, Ordering::Release);
        client.client = futures::future::ready(Err(error)).boxed().shared();
        manager.insert_test_client(name, client);
    }

    let binding = capture_binding(&Arc::new(manager)).await;
    let spans = exported.get_finished_spans()?;
    server_wait(&spans, "complete", "already_complete");
    server_wait(&spans, CODEX_APPS_MCP_SERVER_NAME, "cached");
    server_wait(&spans, "cancelled", "cancelled");
    let failed = server_wait(&spans, "failed", "error");
    assert!(!format!("{:?}", failed.attributes).contains("sensitive startup detail"));

    // Catalog events count all definitions before filtering for model visibility.
    assert_eq!(binding.tools().len(), 2);
    let catalogs = spans
        .iter()
        .flat_map(|span| span.events.iter())
        .filter(|event| {
            event
                .attributes
                .contains(&KeyValue::new("event.name", "mcp.binding_catalog"))
        })
        .collect::<Vec<_>>();
    assert_eq!(catalogs.len(), 2);
    for (source, count) in [("live", "2"), ("cached", "1")] {
        assert!(catalogs.iter().any(|event| {
            event
                .attributes
                .contains(&KeyValue::new("catalog_source", source))
                && event
                    .attributes
                    .contains(&KeyValue::new("tool_count", count))
        }));
    }
    Ok(())
}

#[tokio::test]
async fn capture_binding_records_interrupted_required_wait() -> anyhow::Result<()> {
    let (exported, _provider, _subscriber) = trace_startup();
    let mut manager = McpConnectionSet::empty(/*prefix_mcp_tool_names*/ false);
    let (client, _started, _hold) =
        create_gated_async_managed_client(create_test_managed_client(vec![]).await);
    let key = McpServerKey::unscoped("required");
    manager.insert_test_client(key.name(), client);
    manager.required_servers.push(key);
    let manager = Arc::new(manager);
    let mut capture = Box::pin(capture_binding(&manager));
    assert!(futures::poll!(&mut capture).is_pending());
    drop(capture);
    server_wait(&exported.get_finished_spans()?, "required", "interrupted");
    Ok(())
}
