#![cfg(test)]
//! Collect the full label set so identifying attributes fail the same assertions as wrong counts.

use super::*;
use codex_otel::MetricsConfig;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use opentelemetry_sdk::metrics::data::ScopeMetrics;
use pretty_assertions::assert_eq;

pub(crate) struct Collector {
    client: MetricsClient,
}

impl Collector {
    pub(crate) fn new() -> Self {
        let config = MetricsConfig::in_memory(
            "test",
            "codex-tui",
            "test",
            InMemoryMetricExporter::default(),
        )
        .with_runtime_reader();
        Self {
            client: MetricsClient::new(config).unwrap(),
        }
    }

    pub(crate) fn metrics(&self) -> StatuslineMetrics {
        StatuslineMetrics {
            collector: Some(self.client.clone()),
            analytics_enabled: true,
            ..Default::default()
        }
    }

    pub(crate) fn snapshot(&self) -> Vec<String> {
        let batch = self.client.snapshot().unwrap();
        let mut result = Vec::new();
        for metric in batch.scope_metrics().flat_map(ScopeMetrics::metrics) {
            let Some(name) = metric.name().strip_prefix("codex.statusline.") else {
                continue;
            };
            let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                panic!("expected a counter for {name}");
            };
            for point in sum.data_points() {
                let labels: String = point
                    .attributes()
                    .map(|a| format!(" {}={}", a.key, a.value))
                    .collect();
                result.push(format!("{name}{labels} {}", point.value()));
            }
        }
        result.sort_unstable();
        result
    }
}

#[test]
fn custom_resources_and_otlp_headers_suppress_builtin_reporting() {
    let otel = OtelConfig::default();
    let collector = Collector::new();
    for key in [
        None,
        Some("OTEL_RESOURCE_ATTRIBUTES"),
        Some("OTEL_EXPORTER_OTLP_METRICS_HEADERS"),
        Some("OTEL_EXPORTER_OTLP_HEADERS"),
    ] {
        let metrics = StatuslineMetrics::with_env(
            &otel,
            /*analytics_enabled*/ None,
            Some(collector.client.clone()),
            "codex-tui",
            |name| (key == Some(name)).then(|| "private=value".into()),
        );
        metrics.record("codex.statusline.picker_opened", &[]);
        let expected = if key.is_none() {
            vec!["picker_opened 1"]
        } else {
            vec![]
        };
        assert_eq!(collector.snapshot(), expected);
    }
}

#[test]
fn metrics_use_launch_settings_and_skip_custom_builtin_resources() {
    let collector = Collector::new();
    let mut otel = OtelConfig {
        environment: "custom".into(),
        ..Default::default()
    };
    let metrics = StatuslineMetrics::new(
        &otel,
        /*analytics_enabled*/ None,
        Some(collector.client.clone()),
        "codex-tui",
    );
    otel.environment = DEFAULT_OTEL_ENVIRONMENT.into();
    metrics.record("codex.statusline.picker_opened", &[]);
    assert!(collector.snapshot().is_empty());
    let restarted = StatuslineMetrics::with_env(
        &otel,
        /*analytics_enabled*/ None,
        Some(collector.client.clone()),
        "codex-tui",
        |_| None,
    );
    restarted.record("codex.statusline.picker_opened", &[]);
    assert_eq!(collector.snapshot(), ["picker_opened 1"]);
}
