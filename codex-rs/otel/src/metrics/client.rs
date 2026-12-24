mod histograms;

use self::histograms::HistogramExporter;
use self::histograms::VersionedHistogram;
use super::ActiveMetrics;
use crate::config::OtelExporter;
use crate::config::OtelHttpProtocol;
use crate::config::StatsigMetricsSettings;
use crate::headers_helper::HeadersHelper;
use crate::metrics::MetricsError;
use crate::metrics::Result;
use crate::metrics::catalog_lookups::CatalogLookups;
use crate::metrics::config::MetricsConfig;
use crate::metrics::config::MetricsExporter;
use crate::metrics::names::TURN_CRITICAL_PATH_COMPONENT_METRIC;
use crate::metrics::names::TURN_CRITICAL_PATH_DURATION_METRIC;
use crate::metrics::timer::Timer;
use crate::metrics::validation::validate_metric_name;
use crate::metrics::validation::validate_tag_key;
use crate::metrics::validation::validate_tag_value;
use crate::metrics::validation::validate_tags;
use crate::network_policy::PolicyExporter;
use crate::otlp::HttpExporterTransport;
use crate::provider::AllExporters;
use crate::provider::ExporterScope;
use codex_utils_string::sanitize_metric_tag_value;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use opentelemetry::metrics::Gauge;
use opentelemetry::metrics::Meter;
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_otlp::Compression;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_COMPRESSION;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_HEADERS;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_METRICS_COMPRESSION;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_METRICS_HEADERS;
use opentelemetry_otlp::OTEL_EXPORTER_OTLP_METRICS_TIMEOUT;
use opentelemetry_otlp::Protocol;
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_otlp::WithHttpConfig;
use opentelemetry_otlp::WithTonicConfig;
use opentelemetry_otlp::tonic_types::metadata::MetadataMap;
use opentelemetry_otlp::tonic_types::transport::ClientTlsConfig;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::InstrumentKind;
use opentelemetry_sdk::metrics::ManualReader;
use opentelemetry_sdk::metrics::PeriodicReader;
use opentelemetry_sdk::metrics::Pipeline;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::metrics::Temporality;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::reader::MetricReader;
use opentelemetry_semantic_conventions as semconv;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Duration;
use tracing::debug;

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;

const ENV_ATTRIBUTE: &str = "env";
const METER_NAME: &str = "codex";
const MILLISECOND_DURATION_UNIT: &str = "ms";
const MILLISECOND_DURATION_DESCRIPTION: &str = "Duration in milliseconds.";
const MILLISECOND_DURATION_BOUNDARIES: &[f64] = &[
    0.0, 5.0, 10.0, 25.0, 50.0, 75.0, 100.0, 250.0, 500.0, 750.0, 1_000.0, 1_250.0, 1_500.0,
    1_750.0, 2_000.0, 2_250.0, 2_500.0, 3_000.0, 3_500.0, 4_000.0, 4_500.0, 5_000.0, 6_000.0,
    7_000.0, 7_500.0, 8_000.0, 9_000.0, 10_000.0, 12_000.0, 15_000.0, 20_000.0, 30_000.0, 60_000.0,
    120_000.0,
];
// Whole-turn profiles can accumulate minutes of inference, tool execution, or user wait.
static TURN_CRITICAL_PATH_DURATION_BOUNDARIES: LazyLock<Vec<f64>> = LazyLock::new(|| {
    let mut bounds = MILLISECOND_DURATION_BOUNDARIES.to_vec();
    bounds.extend([
        180_000.0,
        300_000.0,
        600_000.0,
        900_000.0,
        1_800_000.0,
        3_600_000.0,
        7_200_000.0,
    ]);
    bounds
});
const SECOND_DURATION_UNIT: &str = "s";
const SECOND_DURATION_BOUNDARIES: &[f64] = &[
    0.0, 0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0, 12.0,
    15.0, 20.0, 30.0, 60.0, 120.0,
];

#[derive(Debug, Eq, Hash, PartialEq)]
struct InstrumentKey {
    name: String,
    unit: Option<&'static str>,
    description: Option<String>,
}

#[derive(Clone, Debug)]
struct SharedManualReader {
    inner: Arc<ManualReader>,
}

impl SharedManualReader {
    fn new(inner: Arc<ManualReader>) -> Self {
        Self { inner }
    }
}

impl MetricReader for SharedManualReader {
    fn register_pipeline(&self, pipeline: Weak<Pipeline>) {
        self.inner.register_pipeline(pipeline);
    }

    fn collect(&self, rm: &mut ResourceMetrics) -> opentelemetry_sdk::error::OTelSdkResult {
        self.inner.collect(rm)
    }

    fn force_flush(&self) -> opentelemetry_sdk::error::OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> opentelemetry_sdk::error::OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn temporality(&self, kind: InstrumentKind) -> Temporality {
        self.inner.temporality(kind)
    }
}

#[derive(Debug)]
pub(super) struct MetricsClientInner {
    pub(super) catalog_lookups: Option<Arc<CatalogLookups>>,
    pub(super) network_policy: codex_http_client::NetworkPolicy,
    meter_provider: SdkMeterProvider,
    meter: Meter,
    v2_meter: Option<Meter>,
    counters: Mutex<HashMap<InstrumentKey, Counter<u64>>>,
    gauges: Mutex<HashMap<InstrumentKey, Gauge<i64>>>,
    histograms: Mutex<HashMap<String, VersionedHistogram>>,
    duration_histograms: Mutex<HashMap<InstrumentKey, VersionedHistogram>>,
    runtime_reader: Option<Arc<ManualReader>>,
    pub(super) statsig_settings: Option<StatsigMetricsSettings>,
    statsig_disabled_metrics: &'static [&'static str],
    default_tags: BTreeMap<String, String>,
}

impl MetricsClientInner {
    fn counter(
        &self,
        name: &str,
        description: Option<&str>,
        inc: i64,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        validate_metric_name(name)?;
        if inc < 0 {
            return Err(MetricsError::NegativeCounterIncrement {
                name: name.to_string(),
                inc,
            });
        }
        let attributes = self.attributes(tags)?;

        if self.statsig_disabled_metrics.contains(&name) {
            return Ok(());
        }

        let mut counters = self
            .counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = InstrumentKey {
            name: name.to_string(),
            unit: None,
            description: description.map(str::to_string),
        };
        let counter = counters.entry(key).or_insert_with(|| {
            let builder = self.meter.u64_counter(name.to_string());
            match description {
                Some(description) => builder.with_description(description.to_string()).build(),
                None => builder.build(),
            }
        });
        counter.add(inc as u64, &attributes);
        Ok(())
    }

    fn histogram(
        &self,
        name: &str,
        value: i64,
        boundaries: Option<&[f64]>,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        validate_metric_name(name)?;
        let attributes = self.attributes(tags)?;

        if self.statsig_disabled_metrics.contains(&name) {
            return Ok(());
        }

        let mut histograms = self
            .histograms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let histogram = histograms.entry(name.to_string()).or_insert_with(|| {
            let builder = self.meter.f64_histogram(name.to_string());
            let builder = match boundaries {
                Some(boundaries) => builder.with_boundaries(boundaries.to_vec()),
                None => builder,
            };
            VersionedHistogram::new(builder, self.v2_meter.as_ref())
        });
        histogram.record(value as f64, &attributes);
        Ok(())
    }

    fn gauge(
        &self,
        name: &str,
        description: Option<&str>,
        value: i64,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        validate_metric_name(name)?;
        let attributes = self.attributes(tags)?;

        if self.statsig_disabled_metrics.contains(&name) {
            return Ok(());
        }

        let mut gauges = self
            .gauges
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = InstrumentKey {
            name: name.to_string(),
            unit: None,
            description: description.map(str::to_string),
        };
        let gauge = gauges.entry(key).or_insert_with(|| {
            let builder = self.meter.i64_gauge(name.to_string());
            match description {
                Some(description) => builder.with_description(description.to_string()).build(),
                None => builder.build(),
            }
        });
        gauge.record(value, &attributes);
        Ok(())
    }

    fn register_observable_gauge(
        &self,
        name: &str,
        description: &str,
        observe: impl Fn() -> i64 + Send + Sync + 'static,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        validate_metric_name(name)?;
        let attributes = self.attributes(tags)?;

        if self.statsig_disabled_metrics.contains(&name) {
            return Ok(());
        }

        let _gauge = self
            .meter
            .i64_observable_gauge(name.to_string())
            .with_description(description.to_string())
            .with_callback(move |observer| observer.observe(observe(), &attributes))
            .build();
        Ok(())
    }

    fn duration_histogram(
        &self,
        name: &str,
        value: f64,
        unit: &'static str,
        description: &str,
        boundaries: &'static [f64],
        tags: &[(&str, &str)],
    ) -> Result<()> {
        validate_metric_name(name)?;
        let attributes = self.attributes(tags)?;

        if self.statsig_disabled_metrics.contains(&name) {
            return Ok(());
        }

        let mut histograms = self
            .duration_histograms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = InstrumentKey {
            name: name.to_string(),
            unit: Some(unit),
            description: Some(description.to_string()),
        };
        let histogram = histograms.entry(key).or_insert_with(|| {
            let builder = self
                .meter
                .f64_histogram(name.to_string())
                .with_unit(unit)
                .with_description(description.to_string())
                .with_boundaries(boundaries.to_vec());
            VersionedHistogram::new(builder, self.v2_meter.as_ref())
        });
        histogram.record(value, &attributes);
        Ok(())
    }

    fn attributes(&self, tags: &[(&str, &str)]) -> Result<Vec<KeyValue>> {
        if tags.is_empty() {
            return Ok(self
                .default_tags
                .iter()
                .map(|(key, value)| KeyValue::new(key.clone(), value.clone()))
                .collect());
        }

        let mut merged = self.default_tags.clone();
        for (key, value) in tags {
            validate_tag_key(key)?;
            validate_tag_value(value)?;
            merged.insert((*key).to_string(), (*value).to_string());
        }

        Ok(merged
            .into_iter()
            .map(|(key, value)| KeyValue::new(key, value))
            .collect())
    }

    fn shutdown(&self) -> Result<()> {
        debug!("flushing OTEL metrics");
        let flush = self.meter_provider.force_flush();
        // Always stop both readers, even when the original export failed.
        flush
            .and(self.meter_provider.shutdown())
            .map_err(|source| MetricsError::ProviderShutdown { source })
    }
}

/// OpenTelemetry metrics client used by Codex.
#[derive(Clone, Debug)]
pub struct MetricsClient {
    // Keep the original provider so its owner only shuts down its own exporter.
    pub(super) inner: Arc<MetricsClientInner>,
    // Installed clients share this slot, so existing clones follow account changes.
    pub(super) active: Option<ActiveMetrics>,
}

impl MetricsClient {
    /// Build a metrics client from configuration and validate defaults.
    pub fn new(config: MetricsConfig) -> Result<Self> {
        Self::new_with_exporters::<AllExporters>(config)
    }

    pub(crate) fn new_with_exporters<E: ExporterScope>(config: MetricsConfig) -> Result<Self> {
        let MetricsConfig {
            headers_helper,
            http_client_factory,
            environment,
            service_name,
            service_version,
            exporter,
            export_interval,
            runtime_reader,
            statsig_settings,
            default_tags,
            resource_attributes: configured_resource_attributes,
        } = config;

        validate_tags(&default_tags)?;
        crate::validate_resource_attributes(&configured_resource_attributes).map_err(|err| {
            MetricsError::InvalidConfig {
                message: err.to_string(),
            }
        })?;

        let statsig_disabled_metrics = if statsig_settings.is_some() {
            super::config::STATSIG_DISABLED_METRICS
        } else {
            &[]
        };
        let mut resource_attributes = Vec::with_capacity(4);
        resource_attributes.push(KeyValue::new(
            semconv::attribute::SERVICE_VERSION,
            service_version,
        ));
        resource_attributes.push(KeyValue::new(ENV_ATTRIBUTE, environment));
        resource_attributes.extend(os_resource_attributes());
        if !matches!(
            exporter,
            MetricsExporter::Otlp(OtelExporter::Statsig | OtelExporter::None)
        ) {
            resource_attributes = crate::resource_attributes::merge_resource_attributes(
                resource_attributes,
                &configured_resource_attributes,
            );
        }

        let resource = Resource::builder()
            .with_service_name(service_name)
            .with_attributes(resource_attributes)
            .build();

        let runtime_reader = runtime_reader.then(|| {
            Arc::new(
                ManualReader::builder()
                    .with_temporality(Temporality::Delta)
                    .build(),
            )
        });

        let (meter_provider, v2_meter) = match exporter {
            MetricsExporter::InMemory(exporter) => (
                build_provider(resource, exporter, export_interval, runtime_reader.clone()),
                None,
            ),
            MetricsExporter::Otlp(exporter) => {
                let temporality = otlp_metrics_temporality(
                    &exporter,
                    std::env::var("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE")
                        .ok()
                        .as_deref(),
                );
                let transport = HttpExporterTransport::PreferBlocking;
                // macOS native TLS succeeds with TLS 1.2, so the rustls fallback never runs.
                #[cfg(target_os = "macos")]
                let transport = if statsig_settings.is_some()
                    && http_client_factory.network_policy().is_managed()
                {
                    HttpExporterTransport::MacosRustls
                } else {
                    transport
                };
                let exporter = build_otlp_metric_exporter::<E>(
                    exporter,
                    temporality,
                    &http_client_factory,
                    headers_helper,
                    /*compression*/ None,
                    transport,
                )?;
                let (exporter, v2_meter) =
                    HistogramExporter::with_v2_reader(exporter, resource.clone(), export_interval);
                (
                    build_provider(resource, exporter, export_interval, runtime_reader.clone()),
                    Some(v2_meter),
                )
            }
        };
        let meter = meter_provider.meter(METER_NAME);

        let catalog_lookups = (!statsig_disabled_metrics.contains(&super::catalog_lookups::METRIC))
            .then(|| CatalogLookups::register(&meter, &default_tags));

        Ok(Self {
            inner: Arc::new(MetricsClientInner {
                catalog_lookups,
                network_policy: http_client_factory.network_policy().clone(),
                meter_provider,
                meter,
                v2_meter,
                counters: Mutex::new(HashMap::new()),
                gauges: Mutex::new(HashMap::new()),
                histograms: Mutex::new(HashMap::new()),
                duration_histograms: Mutex::new(HashMap::new()),
                runtime_reader,
                statsig_settings,
                statsig_disabled_metrics,
                default_tags,
            }),
            active: None,
        })
    }

    fn active_inner(&self) -> Option<Arc<MetricsClientInner>> {
        match &self.active {
            Some(active) => active.load_full(),
            None => Some(Arc::clone(&self.inner)),
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active_inner().is_some()
    }

    fn record_if_active(
        &self,
        record: impl FnOnce(&MetricsClientInner) -> Result<()>,
    ) -> Result<()> {
        self.active_inner().map_or(Ok(()), |inner| record(&inner))
    }

    /// Send a single counter increment.
    pub fn counter(&self, name: &str, inc: i64, tags: &[(&str, &str)]) -> Result<()> {
        self.record_if_active(|inner| inner.counter(name, /*description*/ None, inc, tags))
    }

    /// Record a counter while applying analytics consent only to the built-in exporter.
    /// The consent check and recording use the same exporter even during provider replacement.
    pub fn counter_with_analytics_consent(
        &self,
        name: &str,
        inc: i64,
        tags: &[(&str, &str)],
        analytics_enabled: bool,
    ) -> Result<()> {
        let Some(inner) = self.active_inner() else {
            return Ok(());
        };
        if inner.statsig_settings.is_some() && !analytics_enabled {
            return Ok(());
        }
        inner.counter(name, /*description*/ None, inc, tags)
    }

    /// Send a single counter increment with an instrument description.
    pub fn counter_with_description(
        &self,
        name: &str,
        description: &str,
        inc: i64,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        self.record_if_active(|inner| inner.counter(name, Some(description), inc, tags))
    }

    /// Send a single histogram sample.
    pub fn histogram(&self, name: &str, value: i64, tags: &[(&str, &str)]) -> Result<()> {
        self.record_if_active(|inner| inner.histogram(name, value, /*boundaries*/ None, tags))
    }

    /// Send a single histogram sample using explicit bucket boundaries.
    pub fn histogram_with_boundaries(
        &self,
        name: &str,
        value: i64,
        boundaries: &[f64],
        tags: &[(&str, &str)],
    ) -> Result<()> {
        self.record_if_active(|inner| inner.histogram(name, value, Some(boundaries), tags))
    }

    /// Send a single gauge measurement.
    pub fn gauge(&self, name: &str, value: i64, tags: &[(&str, &str)]) -> Result<()> {
        self.record_if_active(|inner| inner.gauge(name, /*description*/ None, value, tags))
    }

    /// Send a single gauge measurement with an instrument description.
    pub fn gauge_with_description(
        &self,
        name: &str,
        description: &str,
        value: i64,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        self.record_if_active(|inner| inner.gauge(name, Some(description), value, tags))
    }

    /// Register a gauge callback that reports the current value on every collection.
    pub fn register_observable_gauge_with_description(
        &self,
        name: &str,
        description: &str,
        observe: impl Fn() -> i64 + Send + Sync + 'static,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        self.record_if_active(|inner| {
            inner.register_observable_gauge(name, description, observe, tags)
        })
    }

    /// Record a duration in milliseconds using a histogram.
    pub fn record_duration(
        &self,
        name: &str,
        duration: Duration,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        self.record_if_active(|inner| {
            inner.duration_histogram(
                name,
                duration.as_millis().min(i64::MAX as u128) as f64,
                MILLISECOND_DURATION_UNIT,
                MILLISECOND_DURATION_DESCRIPTION,
                match name {
                    TURN_CRITICAL_PATH_DURATION_METRIC | TURN_CRITICAL_PATH_COMPONENT_METRIC => {
                        &TURN_CRITICAL_PATH_DURATION_BOUNDARIES
                    }
                    _ => MILLISECOND_DURATION_BOUNDARIES,
                },
                tags,
            )
        })
    }

    /// Record a duration supplied as fractional milliseconds using a histogram.
    pub(crate) fn record_duration_ms_f64(
        &self,
        name: &str,
        duration_ms: f64,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        self.record_if_active(|inner| {
            inner.duration_histogram(
                name,
                duration_ms,
                MILLISECOND_DURATION_UNIT,
                MILLISECOND_DURATION_DESCRIPTION,
                MILLISECOND_DURATION_BOUNDARIES,
                tags,
            )
        })
    }

    /// Record a duration in seconds using a histogram with an instrument description.
    pub fn record_duration_seconds_with_description(
        &self,
        name: &str,
        description: &str,
        duration: Duration,
        tags: &[(&str, &str)],
    ) -> Result<()> {
        self.record_if_active(|inner| {
            inner.duration_histogram(
                name,
                duration.as_secs_f64(),
                SECOND_DURATION_UNIT,
                description,
                SECOND_DURATION_BOUNDARIES,
                tags,
            )
        })
    }

    pub fn start_timer(
        &self,
        name: &str,
        tags: &[(&str, &str)],
    ) -> std::result::Result<Timer, MetricsError> {
        Ok(Timer::new(name, tags, self))
    }

    /// Collect a runtime metrics snapshot without shutting down the provider.
    pub fn snapshot(&self) -> Result<ResourceMetrics> {
        let inner = self
            .active_inner()
            .ok_or(MetricsError::RuntimeSnapshotUnavailable)?;
        let Some(reader) = &inner.runtime_reader else {
            return Err(MetricsError::RuntimeSnapshotUnavailable);
        };
        let mut snapshot = ResourceMetrics::default();
        reader
            .collect(&mut snapshot)
            .map_err(|source| MetricsError::RuntimeSnapshotCollect { source })?;
        Ok(snapshot)
    }

    /// Stop recording into this installation immediately when its owner reloads with metrics disabled.
    /// A newer installation, including an externally managed host exporter, keeps recording.
    pub fn disable_global_recording(&self) {
        super::buffered::GLOBAL.disable(Some(self));
    }

    /// Flush metrics and stop the underlying OTEL meter provider.
    pub fn shutdown(&self) -> Result<()> {
        super::buffered::GLOBAL.suspend(self);
        self.inner.shutdown()
    }
}

fn os_resource_attributes() -> Vec<KeyValue> {
    // Provider creation must not repeat OS discovery subprocesses.
    static OS_INFO: LazyLock<os_info::Info> = LazyLock::new(os_info::get);
    let os_info = &*OS_INFO;
    let os_type_raw = os_info.os_type().to_string();
    let os_type = sanitize_metric_tag_value(os_type_raw.as_str());
    let os_version_raw = os_info.version().to_string();
    let os_version = sanitize_metric_tag_value(os_version_raw.as_str());
    let mut attributes = Vec::new();
    if os_type != "unspecified" {
        attributes.push(KeyValue::new("os", os_type));
    }
    if os_version != "unspecified" {
        attributes.push(KeyValue::new("os_version", os_version));
    }
    attributes
}

fn build_provider<E>(
    resource: Resource,
    exporter: E,
    interval: Option<Duration>,
    runtime_reader: Option<Arc<ManualReader>>,
) -> SdkMeterProvider
where
    E: PushMetricExporter,
{
    let reader = periodic_reader(exporter, interval);
    let mut provider_builder = SdkMeterProvider::builder().with_resource(resource);
    if let Some(reader) = runtime_reader {
        provider_builder = provider_builder.with_reader(SharedManualReader::new(reader));
    }
    provider_builder.with_reader(reader).build()
}

fn periodic_reader<E: PushMetricExporter>(
    exporter: E,
    interval: Option<Duration>,
) -> PeriodicReader<E> {
    let mut builder = PeriodicReader::builder(exporter);
    if let Some(interval) = interval {
        builder = builder.with_interval(interval);
    }
    builder.build()
}

fn otlp_metrics_temporality(exporter: &OtelExporter, preference: Option<&str>) -> Temporality {
    // Select before resolving Statsig to OTLP so its built-in route stays Delta.
    match exporter {
        OtelExporter::None | OtelExporter::Statsig => Temporality::Delta,
        OtelExporter::OtlpGrpc { .. } | OtelExporter::OtlpHttp { .. } => match preference {
            Some(value) if value.eq_ignore_ascii_case("cumulative") => Temporality::Cumulative,
            Some(value) if value.eq_ignore_ascii_case("lowmemory") => Temporality::LowMemory,
            // Preserve Codex's existing default for unset, empty, or unknown values.
            _ => Temporality::Delta,
        },
    }
}

fn build_otlp_metric_exporter<E: ExporterScope>(
    exporter: OtelExporter,
    temporality: Temporality,
    factory: &codex_http_client::HttpClientFactory,
    headers_helper: Option<Arc<HeadersHelper>>,
    compression: Option<Compression>,
    transport: HttpExporterTransport,
) -> Result<PolicyExporter<opentelemetry_otlp::MetricExporter>> {
    match exporter {
        OtelExporter::None => Err(MetricsError::ExporterDisabled),
        OtelExporter::Statsig => {
            // Leave explicit OTLP overrides to the SDK.
            let compression = [
                OTEL_EXPORTER_OTLP_METRICS_COMPRESSION,
                OTEL_EXPORTER_OTLP_COMPRESSION,
                OTEL_EXPORTER_OTLP_METRICS_HEADERS,
                OTEL_EXPORTER_OTLP_HEADERS,
            ]
            .into_iter()
            .all(|key| std::env::var_os(key).is_none())
            .then_some(Compression::Zstd);
            build_otlp_metric_exporter::<E>(
                crate::config::resolve_exporter(&OtelExporter::Statsig),
                temporality,
                factory,
                /*headers_helper*/ None,
                compression,
                transport,
            )
        }
        OtelExporter::OtlpGrpc { .. } if !E::ALL => Err(MetricsError::InvalidConfig {
            message: "this provider requires OTLP/HTTP for metrics".into(),
        }),
        OtelExporter::OtlpGrpc {
            endpoint,
            headers,
            tls,
        } => {
            debug!("Using OTLP Grpc exporter for metrics: {endpoint}");

            let header_map = crate::otlp::build_header_map(&headers);

            let base_tls_config = ClientTlsConfig::new()
                .with_enabled_roots()
                .assume_http2(true);

            let tls_config = match tls.as_ref() {
                Some(tls) => crate::otlp::build_grpc_tls_config(&endpoint, base_tls_config, tls)
                    .map_err(|err| MetricsError::InvalidConfig {
                        message: err.to_string(),
                    })?,
                None => base_tls_config,
            };

            opentelemetry_otlp::MetricExporter::builder()
                .with_tonic()
                .with_endpoint(endpoint)
                .with_temporality(temporality)
                .with_metadata(MetadataMap::from_headers(header_map))
                .with_tls_config(tls_config)
                .build()
                .map(|exporter| PolicyExporter {
                    exporter,
                    unsupported_sdk_policy: Some(factory.network_policy().clone()),
                })
                .map_err(|source| MetricsError::ExporterBuild { source })
        }
        OtelExporter::OtlpHttp {
            auth,
            endpoint,
            headers,
            protocol,
            tls,
        } => {
            debug!("Using OTLP Http exporter for metrics: {endpoint}");

            let protocol = match protocol {
                OtelHttpProtocol::Binary => Protocol::HttpBinary,
                OtelHttpProtocol::Json => Protocol::HttpJson,
            };

            let mut exporter_builder = opentelemetry_otlp::MetricExporter::builder()
                .with_http()
                .with_endpoint(endpoint)
                .with_temporality(temporality)
                .with_protocol(protocol)
                .with_headers(headers);

            if let Some(compression) = compression {
                exporter_builder = exporter_builder.with_compression(compression);
            }

            let (exporter_builder, unsupported_sdk_policy) = if E::CONFIGURE_HTTP_CLIENT {
                crate::otlp::configure_http_exporter(
                    exporter_builder,
                    factory,
                    tls.as_ref(),
                    OTEL_EXPORTER_OTLP_METRICS_TIMEOUT,
                    headers_helper,
                    auth,
                    transport,
                )
                .map_err(|err| MetricsError::InvalidConfig {
                    message: err.to_string(),
                })?
            } else {
                (exporter_builder, Some(factory.network_policy().clone()))
            };

            exporter_builder
                .build()
                .map(|exporter| PolicyExporter {
                    exporter,
                    unsupported_sdk_policy,
                })
                .map_err(|source| MetricsError::ExporterBuild { source })
        }
    }
}
