//! Exercise metrics export, consent, and counter collection.

#![cfg(test)]

use super::*;
use crate::CatalogLookupPurpose;
use crate::CatalogLookupResult;
use crate::CatalogLookupSource;
use arc_swap::ArcSwapOption;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use opentelemetry_sdk::metrics::data::ScopeMetrics;
use opentelemetry_sdk::metrics::data::SumDataPoint;
use pretty_assertions::assert_eq;

#[cfg(target_os = "macos")]
#[tokio::test]
async fn managed_statsig_offers_tls_13_and_warns_once()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use codex_http_client::DestinationPolicy;
    use codex_http_client::HttpClientFactory;
    use codex_http_client::NetworkPolicyController;
    use codex_http_client::OutboundProxyPolicy;

    // A custom CA would select rustls independently of Statsig.
    if std::env::var_os("CODEX_STATSIG_TLS_TEST").is_none() {
        let thread = std::thread::current();
        let output = codex_utils_process::background_command(std::env::current_exe()?)
            .args(["--exact", thread.name().unwrap(), "--nocapture"])
            .env("CODEX_STATSIG_TLS_TEST", "1")
            .env("NO_PROXY", "127.0.0.1")
            .env_remove("CODEX_CA_CERTIFICATE")
            .env_remove("SSL_CERT_FILE")
            .env_remove("SSL_CERT_DIR")
            .env_remove(OTEL_EXPORTER_OTLP_COMPRESSION)
            .env_remove(OTEL_EXPORTER_OTLP_METRICS_COMPRESSION)
            .env_remove("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE")
            .env_remove("OTEL_METRIC_EXPORT_INTERVAL")
            .env_remove(OTEL_EXPORTER_OTLP_METRICS_TIMEOUT)
            .env_remove(opentelemetry_otlp::OTEL_EXPORTER_OTLP_TIMEOUT)
            .output()?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(output.status.success(), "{stderr}");
        assert_eq!(
            stderr.matches("codex.statsig.tls_error").count(),
            1,
            "{stderr}"
        );
        return Ok(());
    }

    let controller = NetworkPolicyController::default();
    let policy = controller.policy();
    let restricted = DestinationPolicy::Restricted {
        allowed_hosts: ["127.0.0.1".to_owned()].into(),
    };
    assert!(controller.publish(policy.revision(), restricted));
    let factory =
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault).with_network_policy(policy);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    // Debug builds disable Statsig. Keep its settings and substitute a loopback collector.
    let mut config = MetricsConfig::otlp("test", "test", "1", OtelExporter::Statsig)
        .with_http_client_factory(factory);
    config.exporter = MetricsExporter::Otlp(OtelExporter::OtlpHttp {
        endpoint: format!("https://{}/v1/metrics", listener.local_addr()?),
        protocol: OtelHttpProtocol::Json,
        headers: HashMap::new(),
        auth: None,
        tls: None,
    });
    let client = MetricsClient::new(config)?;
    // Only a TLS 1.3 offer gets far enough for the client to reject our untrusted certificate.
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()])?;
    let server = rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], cert.signing_key.into())?;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
    let flush = tokio::task::spawn_blocking(move || {
        let fail_export = || {
            client.counter("test.counter", /*inc*/ 1, &[]).unwrap();
            assert!(client.inner.meter_provider.force_flush().is_err());
        };
        // Startup metrics can be exported before the tracing subscriber is installed.
        fail_export();
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_max_level(tracing::Level::WARN)
            .init();
        fail_export();
        fail_export();
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        for _ in 0..3 {
            let (socket, _) = listener.accept().await?;
            let error = acceptor.accept(socket).await.unwrap_err();
            assert!(
                matches!(
                    error
                        .get_ref()
                        .and_then(|e| e.downcast_ref::<rustls::Error>()),
                    Some(rustls::Error::AlertReceived(_))
                ),
                "{error:?}"
            );
        }
        Ok::<_, std::io::Error>(())
    })
    .await??;
    flush.await?;
    Ok(())
}

#[test]
fn counter_consent_uses_the_active_exporter() -> Result<()> {
    let mut config =
        MetricsConfig::otlp("test", "test", "1", OtelExporter::Statsig).with_runtime_reader();
    config.exporter = MetricsExporter::InMemory(Default::default());
    let builtin = MetricsClient::new(config)?;
    let custom = MetricsClient::new(
        MetricsConfig::in_memory("test", "test", "1", Default::default()).with_runtime_reader(),
    )?;
    let active = Arc::new(ArcSwapOption::from(Some(Arc::clone(&builtin.inner))));
    let metrics = MetricsClient {
        inner: Arc::clone(&builtin.inner),
        active: Some(Arc::clone(&active)),
    };

    // A config reload alone does not replace the installed built-in exporter.
    for analytics_enabled in [false, true] {
        metrics.counter_with_analytics_consent(
            "test.observations",
            /*inc*/ 1,
            &[],
            analytics_enabled,
        )?;
    }
    active.store(Some(Arc::clone(&custom.inner)));
    metrics.counter_with_analytics_consent(
        "test.observations",
        /*inc*/ 1,
        &[],
        /*analytics_enabled*/ false,
    )?;

    let mut counts = Vec::new();
    for destination in [&builtin, &custom] {
        let snapshot = destination.snapshot()?;
        for metric in snapshot.scope_metrics().flat_map(ScopeMetrics::metrics) {
            if let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() {
                counts.extend(sum.data_points().map(SumDataPoint::value));
            }
        }
    }
    assert_eq!(counts, vec![1, 1]);
    Ok(())
}

#[test]
fn catalog_lookups_proceed_while_another_recorder_holds_the_instrument_mutex() -> Result<()> {
    let exporter = opentelemetry_sdk::metrics::InMemoryMetricExporter::default();
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory("test", "test", "1", exporter.clone())
            .with_runtime_reader()
            .with_tag("host", "test-host")?,
    )?;
    let active = Arc::new(ArcSwapOption::from(Some(Arc::clone(&metrics.inner))));
    std::thread::scope(|scope| {
        let instruments = metrics.inner.counters.lock().unwrap();
        let (done, completed) = std::sync::mpsc::channel();
        for _ in 0..4 {
            let done = done.clone();
            let active = &active;
            scope.spawn(move || {
                for _ in 0..200 {
                    crate::metrics::record_catalog_lookup_on(
                        active,
                        CatalogLookupPurpose::Foreground,
                        CatalogLookupResult::Hit,
                        CatalogLookupSource::CoreMemory,
                    );
                    crate::metrics::record_catalog_lookup_on(
                        active,
                        CatalogLookupPurpose::Foreground,
                        CatalogLookupResult::Error,
                        CatalogLookupSource::None,
                    );
                }
                done.send(()).unwrap();
            });
        }
        for _ in 0..4 {
            completed
                .recv_timeout(Duration::from_secs(/*secs*/ 5))
                .expect("record while mutex is held");
        }
        drop(instruments);
    });
    let snapshot = metrics.snapshot()?;
    let metric = snapshot
        .scope_metrics()
        .flat_map(ScopeMetrics::metrics)
        .next()
        .unwrap();
    assert_eq!(metric.name(), crate::metrics::catalog_lookups::METRIC);
    let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
        panic!("expected an unsigned counter");
    };
    let mut rows = Vec::new();
    for point in sum.data_points() {
        let tags: BTreeMap<_, _> = point
            .attributes()
            .map(|tag| (tag.key.as_str(), tag.value.to_string()))
            .collect();
        rows.push((tags, point.value()));
    }
    rows.sort();
    let row = |outcome: &str, source: &str| {
        (
            BTreeMap::from([
                ("host", "test-host".to_string()),
                ("outcome", outcome.to_owned()),
                ("purpose", "foreground".to_string()),
                ("source", source.to_owned()),
            ]),
            800,
        )
    };
    assert_eq!(rows, vec![row("error", "none"), row("hit", "core_memory")]);
    // The manual delta reader above must leave all counts available to the periodic exporter.
    metrics.inner.meter_provider.force_flush().unwrap();
    let batches = exporter.get_finished_metrics().unwrap();
    let mut counts: Vec<_> = batches
        .iter()
        .flat_map(ResourceMetrics::scope_metrics)
        .flat_map(ScopeMetrics::metrics)
        .filter_map(|metric| match metric.data() {
            AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                Some(sum.data_points().map(SumDataPoint::value))
            }
            _ => None,
        })
        .flatten()
        .collect();
    counts.sort_unstable();
    assert_eq!(counts, vec![800, 800]);
    Ok(())
}

#[test]
fn delta_readers_skip_idle_catalog_lookups_and_resume_with_only_new_counts() -> Result<()> {
    let exporter = opentelemetry_sdk::metrics::InMemoryMetricExporterBuilder::new()
        .with_temporality(Temporality::Delta)
        .build();
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory("test", "test", "1", exporter.clone()).with_runtime_reader(),
    )?;
    let lookups = metrics.inner.catalog_lookups.as_ref().unwrap();
    let values = |snapshot: &ResourceMetrics| {
        snapshot
            .scope_metrics()
            .flat_map(ScopeMetrics::metrics)
            .flat_map(|metric| {
                assert_eq!(metric.name(), crate::metrics::catalog_lookups::METRIC);
                let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                    panic!("expected an unsigned counter");
                };
                sum.data_points().map(SumDataPoint::value)
            })
            .collect::<Vec<_>>()
    };

    for count in [2, 0, 1] {
        for _ in 0..count {
            lookups.record(
                CatalogLookupPurpose::Foreground,
                CatalogLookupResult::Hit,
                CatalogLookupSource::CoreMemory,
            );
        }
        let expected = if count == 0 { vec![] } else { vec![count] };
        metrics.inner.meter_provider.force_flush().unwrap();
        assert_eq!(values(&metrics.snapshot()?), expected);
        let batches = exporter.get_finished_metrics().unwrap();
        if count == 0 {
            assert!(batches.is_empty(), "idle processes should not export");
        } else {
            assert_eq!(batches.len(), 1);
            assert_eq!(values(&batches[0]), expected);
        }
        exporter.reset();
    }
    Ok(())
}

#[test]
fn idle_delta_interval_advances_v2_and_shutdown_drains_a_late_sample() {
    let sink = opentelemetry_sdk::metrics::InMemoryMetricExporterBuilder::new()
        .with_temporality(Temporality::Delta)
        .build();
    let resource = Resource::builder_empty().build();
    let interval = Some(Duration::from_secs(60));
    let (exporter, meter) =
        HistogramExporter::with_v2_reader(sink.clone(), resource.clone(), interval);
    let HistogramExporter::Original { v2_provider, .. } = &exporter else {
        panic!("expected the original reader to own the v2 provider");
    };
    let histogram = meter.f64_histogram("test.v2.duration_ms").build();
    let idle = std::time::SystemTime::now();
    v2_provider.force_flush().unwrap();
    assert!(sink.get_finished_metrics().unwrap().is_empty());

    // Simulate collection between the two record calls. Only v2 has data left.
    let original = build_provider(resource, exporter, interval, /*runtime_reader*/ None);
    histogram.record(42.0, &[]);
    original.shutdown().unwrap();

    let batches = sink.get_finished_metrics().unwrap();
    assert_eq!(batches.len(), 1);
    let metric = batches[0]
        .scope_metrics()
        .flat_map(ScopeMetrics::metrics)
        .next()
        .unwrap();
    let AggregatedMetrics::F64(MetricData::ExponentialHistogram(data)) = metric.data() else {
        panic!("expected a v2 histogram");
    };
    assert!(data.start_time() >= idle);
    let points: Vec<_> = data
        .data_points()
        .map(|point| (point.count(), point.sum()))
        .collect();
    assert_eq!(points, vec![(1, 42.0)]);
}
