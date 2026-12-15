use crate::harness::attributes_to_map;
use crate::harness::build_metrics_with_defaults;
use crate::harness::find_metric;
use crate::harness::histogram_data;
use crate::harness::histogram_point;
use crate::harness::latest_metrics;
use codex_otel::ADDITIONAL_CONTEXT_VALUE_BYTES_BUCKETS;
use codex_otel::ADDITIONAL_CONTEXT_VALUE_BYTES_METRIC;
use codex_otel::Result;
use codex_otel::THREAD_SKILLS_COUNT_METRIC_BUCKETS;
use codex_otel::THREAD_SKILLS_DESCRIPTION_TRUNCATED_CHARS_BUCKETS;
use codex_otel::THREAD_SKILLS_DESCRIPTION_TRUNCATED_CHARS_METRIC;
use codex_otel::THREAD_SKILLS_ENABLED_TOTAL_METRIC;
use codex_otel::THREAD_SKILLS_TRUNCATED_BUCKETS;
use codex_otel::THREAD_SKILLS_TRUNCATED_METRIC;
use codex_otel::THREAD_TOOLS_FRAGMENT_BYTES_METRIC;
use codex_otel::THREAD_TOOLS_METRIC_BUCKETS;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::Metric;
use opentelemetry_sdk::metrics::data::MetricData;
use opentelemetry_sdk::metrics::data::SumDataPoint;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;

fn counter_point(metric: &Metric) -> &SumDataPoint<u64> {
    let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
        panic!("expected counter for {}", metric.name());
    };
    let mut points = sum.data_points();
    let point = points.next().expect("counter point");
    assert!(
        points.next().is_none(),
        "multiple points for {}",
        metric.name()
    );
    point
}

#[test]
fn send_builds_payload_with_tags_and_histograms() -> Result<()> {
    let (metrics, exporter) =
        build_metrics_with_defaults(&[("service", "codex-cli"), ("env", "prod")])?;

    metrics.counter_with_description(
        "codex.turns",
        "Total number of Codex turns.",
        /*inc*/ 1,
        &[("model", "gpt-5.1"), ("env", "dev")],
    )?;
    metrics.histogram(
        "codex.tool_latency",
        /*value*/ 25,
        &[("tool", "shell")],
    )?;
    metrics.gauge_with_description(
        "codex.active",
        "Number of active Codex operations.",
        /*value*/ 2,
        &[("component", "test")],
    )?;
    metrics.shutdown()?;

    let resource_metrics = latest_metrics(&exporter);

    let counter = find_metric(&resource_metrics, "codex.turns").expect("counter metric missing");
    assert_eq!(counter.description(), "Total number of Codex turns.");
    let point = counter_point(counter);
    assert_eq!(point.value(), 1);
    let counter_attributes = attributes_to_map(point.attributes());
    let expected_counter_attributes = BTreeMap::from([
        ("service".to_string(), "codex-cli".to_string()),
        ("env".to_string(), "dev".to_string()),
        ("model".to_string(), "gpt-5.1".to_string()),
    ]);
    assert_eq!(counter_attributes, expected_counter_attributes);

    let histogram = histogram_point(&resource_metrics, "codex.tool_latency");
    assert!(histogram.bounds().next().is_some());
    assert_eq!(histogram.bucket_counts().sum::<u64>(), 1);
    assert_eq!((histogram.sum(), histogram.count()), (25.0, 1));
    let histogram_attrs = attributes_to_map(histogram.attributes());
    let expected_histogram_attributes = BTreeMap::from([
        ("service".to_string(), "codex-cli".to_string()),
        ("env".to_string(), "prod".to_string()),
        ("tool".to_string(), "shell".to_string()),
    ]);
    assert_eq!(histogram_attrs, expected_histogram_attributes);

    let gauge = find_metric(&resource_metrics, "codex.active").expect("gauge metric missing");
    assert_eq!(gauge.description(), "Number of active Codex operations.");
    let AggregatedMetrics::I64(MetricData::Gauge(data)) = gauge.data() else {
        panic!("expected gauge");
    };
    let gauge_point = data.data_points().next().expect("gauge point");
    assert_eq!(gauge_point.value(), 2);
    assert_eq!(
        attributes_to_map(gauge_point.attributes()),
        BTreeMap::from([
            ("component".to_string(), "test".to_string()),
            ("env".to_string(), "prod".to_string()),
            ("service".to_string(), "codex-cli".to_string()),
        ])
    );

    Ok(())
}

#[test]
fn histogram_uses_explicit_bucket_boundaries() -> Result<()> {
    let (metrics, exporter) = build_metrics_with_defaults(&[])?;

    metrics.histogram_with_boundaries(
        "codex.payload_bytes",
        /*value*/ 1024,
        &[256.0, 1024.0, 4096.0],
        &[],
    )?;
    metrics.shutdown()?;

    assert_eq!(
        histogram_data(&latest_metrics(&exporter), "codex.payload_bytes"),
        (vec![256.0, 1024.0, 4096.0], vec![0, 1, 0, 0], 1024.0, 1)
    );

    Ok(())
}

#[test]
fn additional_context_histogram_bounds_truncated_observations() -> Result<()> {
    let (metrics, exporter) = build_metrics_with_defaults(&[])?;
    let samples = [40_024, 40_027, 40_043];
    for value in samples {
        metrics.histogram_with_boundaries(
            ADDITIONAL_CONTEXT_VALUE_BYTES_METRIC,
            value,
            ADDITIONAL_CONTEXT_VALUE_BYTES_BUCKETS.as_slice(),
            &[("stage", "after"), ("truncated", "true")],
        )?;
    }
    metrics.shutdown()?;

    let (bounds, counts, sum, count) = histogram_data(
        &latest_metrics(&exporter),
        ADDITIONAL_CONTEXT_VALUE_BYTES_METRIC,
    );
    assert_eq!((sum, count), (120_094.0, 3));
    assert_eq!(counts.iter().sum::<u64>(), count);
    assert_eq!(counts.last(), Some(&0));
    for (upper_bound, bucket_count) in bounds.iter().zip(&counts) {
        assert!(
            *bucket_count == 0 || *upper_bound <= 40_960.0,
            "post-truncation observations landed in a bucket ending at {upper_bound} bytes"
        );
    }

    Ok(())
}

#[test]
fn context_histograms_preserve_zero_and_family_ranges() -> Result<()> {
    let (metrics, exporter) = build_metrics_with_defaults(&[])?;
    let cases = [
        (
            THREAD_TOOLS_FRAGMENT_BYTES_METRIC,
            THREAD_TOOLS_METRIC_BUCKETS.as_slice(),
            32_768_i64,
            512,
        ),
        (
            THREAD_SKILLS_ENABLED_TOTAL_METRIC,
            THREAD_SKILLS_COUNT_METRIC_BUCKETS.as_slice(),
            512,
            514,
        ),
        (
            THREAD_SKILLS_DESCRIPTION_TRUNCATED_CHARS_METRIC,
            THREAD_SKILLS_DESCRIPTION_TRUNCATED_CHARS_BUCKETS.as_slice(),
            131_072,
            512,
        ),
        (
            THREAD_SKILLS_TRUNCATED_METRIC,
            THREAD_SKILLS_TRUNCATED_BUCKETS,
            1,
            3,
        ),
    ];
    for (name, boundaries, maximum, _) in cases {
        for value in [0, 1, maximum, maximum + 1] {
            metrics.histogram_with_boundaries(name, value, boundaries, &[])?;
        }
    }
    metrics.shutdown()?;

    let resource_metrics = latest_metrics(&exporter);
    for (name, expected_bounds, maximum, bucket_count) in cases {
        let (bounds, counts, sum, count) = histogram_data(&resource_metrics, name);
        assert_eq!(bounds.as_slice(), expected_bounds);
        assert_eq!(bounds.len(), bucket_count - 1);
        assert_eq!(bounds[0], 0.0);
        assert_eq!(bounds[1], 1.0);
        assert_eq!(bounds[bucket_count - 2], maximum as f64);
        assert!(bounds.windows(/*size*/ 2).all(|pair| pair[0] < pair[1]));
        let mut expected_counts = vec![0; bucket_count];
        for index in [0, 1, bucket_count - 2, bucket_count - 1] {
            expected_counts[index] += 1;
        }
        assert_eq!(counts, expected_counts);
        assert_eq!((sum, count), ((2 * maximum + 2) as f64, 4));
    }

    Ok(())
}

// Ensures defaults merge per line and overrides take precedence.
#[test]
fn send_merges_default_tags_per_line() -> Result<()> {
    let (metrics, exporter) = build_metrics_with_defaults(&[
        ("service", "codex-cli"),
        ("env", "prod"),
        ("region", "us"),
    ])?;

    metrics.counter(
        "codex.alpha",
        /*inc*/ 1,
        &[("env", "dev"), ("component", "alpha")],
    )?;
    metrics.counter(
        "codex.beta",
        /*inc*/ 2,
        &[("service", "worker"), ("component", "beta")],
    )?;
    metrics.shutdown()?;

    let resource_metrics = latest_metrics(&exporter);
    let alpha_metric =
        find_metric(&resource_metrics, "codex.alpha").expect("codex.alpha metric missing");
    let alpha_point = counter_point(alpha_metric);
    assert_eq!(alpha_point.value(), 1);
    let alpha_attrs = attributes_to_map(alpha_point.attributes());
    let expected_alpha_attrs = BTreeMap::from([
        ("component".to_string(), "alpha".to_string()),
        ("env".to_string(), "dev".to_string()),
        ("region".to_string(), "us".to_string()),
        ("service".to_string(), "codex-cli".to_string()),
    ]);
    assert_eq!(alpha_attrs, expected_alpha_attrs);

    let beta_metric =
        find_metric(&resource_metrics, "codex.beta").expect("codex.beta metric missing");
    let beta_point = counter_point(beta_metric);
    assert_eq!(beta_point.value(), 2);
    let beta_attrs = attributes_to_map(beta_point.attributes());
    let expected_beta_attrs = BTreeMap::from([
        ("component".to_string(), "beta".to_string()),
        ("env".to_string(), "prod".to_string()),
        ("region".to_string(), "us".to_string()),
        ("service".to_string(), "worker".to_string()),
    ]);
    assert_eq!(beta_attrs, expected_beta_attrs);

    Ok(())
}

#[test]
fn shutdown_flushes_in_memory_exporter() -> Result<()> {
    let (metrics, exporter) = build_metrics_with_defaults(&[])?;
    metrics.counter("codex.turns", /*inc*/ 1, &[("model", "gpt-5.1")])?;
    metrics.shutdown()?;

    let snapshot = latest_metrics(&exporter);
    let point = counter_point(find_metric(&snapshot, "codex.turns").expect("turns counter"));
    assert_eq!(point.value(), 1);
    let attrs = attributes_to_map(point.attributes());
    assert_eq!(attrs.get("model").map(String::as_str), Some("gpt-5.1"));
    Ok(())
}

// Ensures shutting down without recording metrics does not export anything.
#[test]
fn shutdown_without_metrics_exports_nothing() -> Result<()> {
    let (metrics, exporter) = build_metrics_with_defaults(&[])?;

    metrics.shutdown()?;

    let finished = exporter.get_finished_metrics().unwrap();
    assert!(finished.is_empty(), "expected no metrics exported");
    Ok(())
}
