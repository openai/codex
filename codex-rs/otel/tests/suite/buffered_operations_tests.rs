//! Exercises global operation buffering across shutdown and rejected configuration changes.

use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use codex_otel::CatalogLookupPurpose;
use codex_otel::CatalogLookupResult;
use codex_otel::CatalogLookupSource;
use codex_otel::MetricsClient;
use codex_otel::MetricsConfig;
use codex_otel::OtelExporter;
use codex_otel::OtelHttpProtocol;
use codex_otel::OtelProvider;
use codex_otel::OtelSettings;
use codex_otel::install_global_metrics;
use codex_otel::record_global_operation;
use codex_otel::record_model_catalog_lookup;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::time::Duration;

fn install() -> MetricsClient {
    install_global_metrics(
        MetricsClient::new(
            MetricsConfig::in_memory("test", "test", "1", Default::default()).with_runtime_reader(),
        )
        .expect("build in-memory metrics"),
    )
}

fn observe() {
    record_global_operation(
        "test.operations",
        "test.duration",
        Duration::from_millis(/*millis*/ 7),
        &[],
    )
    .expect("record an operation");
}

fn totals(metrics: &MetricsClient) -> (u64, u64, f64) {
    let snapshot = metrics.snapshot().expect("collect runtime metrics");
    let mut totals = (0, 0, 0.0);
    for metric in snapshot
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
    {
        match metric.data() {
            AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                totals.0 += sum
                    .data_points()
                    .map(opentelemetry_sdk::metrics::data::SumDataPoint::value)
                    .sum::<u64>();
            }
            AggregatedMetrics::F64(MetricData::Histogram(histogram)) => {
                for point in histogram.data_points() {
                    totals.1 += point.count();
                    totals.2 += point.sum();
                }
            }
            _ => panic!("unexpected metric"),
        }
    }
    totals
}

#[test]
fn shutdown_buffers_until_replacement_and_preserves_newer_installations() {
    let first = install();
    first.shutdown().unwrap();
    observe();
    let second = install();
    assert_eq!(totals(&second), (1, 1, 7.0));

    let third = install();
    second.shutdown().unwrap();
    observe();
    assert_eq!(totals(&third), (1, 1, 7.0));
    third.shutdown().unwrap();
}

#[test]
fn rejected_opt_out_preserves_recording_and_accepted_opt_out_survives_shutdown() {
    let metrics = install();
    let mut settings = OtelSettings {
        headers_helper: None,
        http_client_factory: HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        environment: "test".to_string(),
        service_name: "test".to_string(),
        service_version: "1".to_string(),
        exporter: OtelExporter::None,
        trace_exporter: OtelExporter::OtlpHttp {
            auth: None,
            endpoint: "http://127.0.0.1:1/v1/traces".to_string(),
            headers: Default::default(),
            protocol: OtelHttpProtocol::Json,
            tls: None,
        },
        metrics_exporter: OtelExporter::None,
        runtime_metrics: false,
        resource_attributes: Default::default(),
        span_attributes: HashMap::from([(String::new(), "invalid".to_string())]),
        tracestate: BTreeMap::new(),
    };
    assert_eq!(
        OtelProvider::try_new_for_process(&settings)
            .err()
            .unwrap()
            .to_string(),
        "configured span attribute key must not be empty"
    );
    observe();
    assert_eq!(totals(&metrics), (1, 1, 7.0));

    settings.span_attributes.clear();
    settings
        .resource_attributes
        .insert(String::new(), "invalid".to_string());
    assert_eq!(
        OtelProvider::try_new(&settings).err().unwrap().to_string(),
        "configured resource attribute key must not be empty"
    );

    metrics.shutdown().unwrap();
    observe();
    assert!(OtelProvider::try_new_for_process(&settings).is_err());
    let replacement = install();
    assert_eq!(totals(&replacement), (1, 1, 7.0));
    replacement.shutdown().unwrap();

    settings.resource_attributes.clear();

    // A secondary signal provider can also start before the host: preserve its pending counts.
    observe();
    let _secondary = OtelProvider::try_new(&settings).unwrap();
    let host = install();
    assert_eq!(totals(&host), (1, 1, 7.0));
    host.shutdown().unwrap();
    observe();
    let _process = OtelProvider::try_new_for_process(&settings).unwrap();
    let host = install();
    assert_eq!(totals(&host), (0, 0, 0.0));
    host.shutdown().unwrap();

    for trace_exporter in [settings.trace_exporter.clone(), OtelExporter::None] {
        let original = MetricsClient::new(
            MetricsConfig::in_memory("test", "test", "1", Default::default()).with_runtime_reader(),
        )
        .unwrap();
        let metrics = install_global_metrics(original.clone());
        settings.trace_exporter = trace_exporter;
        let _provider = OtelProvider::try_new(&settings).unwrap();
        // Constructing an unrelated log/trace-only provider leaves the host exporter live.
        observe();
        record_model_catalog_lookup(
            CatalogLookupPurpose::Foreground,
            CatalogLookupResult::Hit,
            CatalogLookupSource::CoreMemory,
        );
        assert_eq!(totals(&metrics), (2, 1, 7.0));

        // Only the owner can accept a transition to disabled. New observations stop at this
        // boundary, even for handles cached before it and before asynchronous shutdown.
        let cached = codex_otel::global().unwrap();
        metrics.disable_global_recording();
        assert!(codex_otel::global().is_none());
        cached.counter("test.disabled", /*inc*/ 1, &[]).unwrap();
        record_model_catalog_lookup(
            CatalogLookupPurpose::Foreground,
            CatalogLookupResult::Hit,
            CatalogLookupSource::CoreMemory,
        );
        observe();
        assert_eq!(totals(&original), (0, 0, 0.0));
        let replacement = install();
        metrics.disable_global_recording();
        metrics.shutdown().unwrap();
        assert_eq!(totals(&replacement), (0, 0, 0.0));
        cached.counter("test.enabled", /*inc*/ 1, &[]).unwrap();
        record_model_catalog_lookup(
            CatalogLookupPurpose::Foreground,
            CatalogLookupResult::Hit,
            CatalogLookupSource::CoreMemory,
        );
        assert_eq!(totals(&replacement), (2, 0, 0.0));
        replacement.shutdown().unwrap();
    }
}
