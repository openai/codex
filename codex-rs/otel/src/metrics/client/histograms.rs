//! Keep the original OTLP batch independent of collector support for exponential histograms.

use super::METER_NAME;
use super::periodic_reader;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Histogram;
use opentelemetry::metrics::HistogramBuilder;
use opentelemetry::metrics::Meter;
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::metrics::Aggregation;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::metrics::Stream;
use opentelemetry_sdk::metrics::Temporality;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use std::sync::Arc;
use std::time::Duration;

/// Insert the version before the measurement and preserve the namespace and unit suffix.
fn v2_histogram_name(name: &str) -> String {
    if let Some((prefix, measurement)) = name.rsplit_once('.') {
        format!("{prefix}.v2.{measurement}")
    } else if let Some(prefix) = name.strip_suffix("_duration_seconds") {
        format!("{prefix}_v2_duration_seconds")
    } else {
        format!("v2.{name}")
    }
}

#[derive(Clone, Debug)]
pub(super) struct VersionedHistogram {
    original: Histogram<f64>,
    v2: Option<Histogram<f64>>,
}

impl VersionedHistogram {
    pub(super) fn new(
        builder: HistogramBuilder<'_, Histogram<f64>>,
        v2_meter: Option<&Meter>,
    ) -> Self {
        let v2 = v2_meter.map(|meter| {
            let name = v2_histogram_name(&builder.name);
            let mut copy = meter.f64_histogram(name);
            copy.unit = builder.unit.clone();
            copy.description = builder.description.clone();
            copy.build()
        });
        Self {
            original: builder.build(),
            v2,
        }
    }

    pub(super) fn record(&self, value: f64, attributes: &[KeyValue]) {
        // Publish both versions so customer and Statsig dashboards can compare new
        // observations with historical data on the original series while v2 builds
        // its own history.
        self.original.record(value, attributes);
        if let Some(v2) = &self.v2 {
            v2.record(value, attributes);
        }
    }
}

/// Share the OTLP transport, but collect each batch on its own SDK reader.
/// The SDK skips export on empty intervals, so driving v2 from the original
/// export would stretch idle delta windows and could strand a final sample.
pub(super) enum HistogramExporter<E> {
    Original {
        exporter: Arc<E>,
        v2_provider: SdkMeterProvider,
    },
    V2(Arc<E>),
}

impl<E: PushMetricExporter> HistogramExporter<E> {
    pub(super) fn with_v2_reader(
        exporter: E,
        resource: Resource,
        interval: Option<Duration>,
    ) -> (Self, Meter) {
        let exporter = Arc::new(exporter);
        let reader = periodic_reader(Self::V2(Arc::clone(&exporter)), interval);
        let v2_provider = SdkMeterProvider::builder()
            .with_resource(resource)
            .with_reader(reader)
            .with_view(|_| {
                Stream::builder()
                    .with_aggregation(Aggregation::Base2ExponentialHistogram {
                        max_size: 160,
                        max_scale: 20,
                        record_min_max: true,
                    })
                    .build()
                    .ok()
            })
            .build();
        let meter = v2_provider.meter(METER_NAME);
        (
            Self::Original {
                exporter,
                v2_provider,
            },
            meter,
        )
    }

    fn exporter(&self) -> &E {
        match self {
            Self::Original { exporter, .. } | Self::V2(exporter) => exporter,
        }
    }
}

impl<E: PushMetricExporter> PushMetricExporter for HistogramExporter<E> {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        self.exporter().export(metrics).await
    }

    fn temporality(&self) -> Temporality {
        self.exporter().temporality()
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.exporter().force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        // Only the original reader owns the transport. Drain any remaining v2
        // data before closing it, even if the last original collection was empty.
        if let Self::Original {
            exporter,
            v2_provider,
        } = self
        {
            if v2_provider.shutdown_with_timeout(timeout).is_err() {
                tracing::debug!(target: "opentelemetry_sdk", "Could not flush v2 histograms");
            }
            return exporter.shutdown_with_timeout(timeout);
        }
        Ok(())
    }
}
