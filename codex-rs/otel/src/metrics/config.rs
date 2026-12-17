use crate::config::OtelExporter;
use crate::config::StatsigMetricsSettings;
use crate::headers_helper::HeadersHelper;
use crate::metrics::Result;
use crate::metrics::names::API_CALL_COUNT_METRIC;
use crate::metrics::names::API_CALL_DURATION_METRIC;
use crate::metrics::names::EXEC_SERVER_CLIENT_REQUEST_COUNT_METRIC;
use crate::metrics::names::RESPONSES_API_ENGINE_IAPI_TTFT_DURATION_METRIC;
use crate::metrics::names::RESPONSES_API_ENGINE_SERVICE_TBT_DURATION_METRIC;
use crate::metrics::names::RESPONSES_API_ENGINE_SERVICE_TTFT_DURATION_METRIC;
use crate::metrics::names::TOOL_CALL_COUNT_METRIC;
use crate::metrics::names::TOOL_CALL_DURATION_METRIC;
use crate::metrics::names::TURN_COST_MICROUSD_METRIC;
use crate::metrics::names::TURN_TOKEN_USAGE_METRIC;
use crate::metrics::validation::validate_tag_key;
use crate::metrics::validation::validate_tag_value;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const CONVERSATION_TURN_COUNT_METRIC: &str = "codex.conversation.turn.count";

// Metrics intentionally not sent through Codex's built-in Statsig route.
// Keep this as an exact-name list so custom OTLP exporters still receive them.
pub(super) const STATSIG_DISABLED_METRICS: &[&str] = &[
    API_CALL_COUNT_METRIC,
    API_CALL_DURATION_METRIC,
    CONVERSATION_TURN_COUNT_METRIC,
    // Caller-side executor volume belongs in configured observability collectors.
    EXEC_SERVER_CLIENT_REQUEST_COUNT_METRIC,
    RESPONSES_API_ENGINE_IAPI_TTFT_DURATION_METRIC,
    RESPONSES_API_ENGINE_SERVICE_TBT_DURATION_METRIC,
    RESPONSES_API_ENGINE_SERVICE_TTFT_DURATION_METRIC,
    TOOL_CALL_COUNT_METRIC,
    TOOL_CALL_DURATION_METRIC,
    TURN_COST_MICROUSD_METRIC,
    TURN_TOKEN_USAGE_METRIC,
];

#[derive(Clone, Debug)]
pub enum MetricsExporter {
    Otlp(OtelExporter),
    InMemory(InMemoryMetricExporter),
}

#[derive(Clone, Debug)]
pub struct MetricsConfig {
    pub(crate) headers_helper: Option<Arc<HeadersHelper>>,
    pub(crate) http_client_factory: codex_http_client::HttpClientFactory,
    pub(crate) environment: String,
    pub(crate) service_name: String,
    pub(crate) service_version: String,
    pub(crate) exporter: MetricsExporter,
    pub(crate) export_interval: Option<Duration>,
    pub(crate) runtime_reader: bool,
    pub(super) statsig_settings: Option<StatsigMetricsSettings>,
    pub(crate) default_tags: BTreeMap<String, String>,
    pub(crate) resource_attributes: HashMap<String, String>,
}

impl MetricsConfig {
    pub fn with_http_client_factory(
        mut self,
        factory: codex_http_client::HttpClientFactory,
    ) -> Self {
        self.http_client_factory = factory;
        self
    }

    pub fn otlp(
        environment: impl Into<String>,
        service_name: impl Into<String>,
        service_version: impl Into<String>,
        exporter: OtelExporter,
    ) -> Self {
        let environment = environment.into();
        let statsig_settings =
            matches!(exporter, OtelExporter::Statsig).then(|| StatsigMetricsSettings {
                environment: environment.clone(),
            });
        Self {
            headers_helper: None,
            http_client_factory: codex_http_client::HttpClientFactory::new(
                codex_http_client::OutboundProxyPolicy::ReqwestDefault,
            ),
            environment,
            service_name: service_name.into(),
            service_version: service_version.into(),
            exporter: MetricsExporter::Otlp(exporter),
            export_interval: None,
            runtime_reader: false,
            statsig_settings,
            default_tags: BTreeMap::new(),
            resource_attributes: HashMap::new(),
        }
    }

    /// Create an in-memory config (used in tests).
    pub fn in_memory(
        environment: impl Into<String>,
        service_name: impl Into<String>,
        service_version: impl Into<String>,
        exporter: InMemoryMetricExporter,
    ) -> Self {
        Self {
            headers_helper: None,
            http_client_factory: codex_http_client::HttpClientFactory::new(
                codex_http_client::OutboundProxyPolicy::ReqwestDefault,
            ),
            environment: environment.into(),
            service_name: service_name.into(),
            service_version: service_version.into(),
            exporter: MetricsExporter::InMemory(exporter),
            export_interval: None,
            runtime_reader: false,
            statsig_settings: None,
            default_tags: BTreeMap::new(),
            resource_attributes: HashMap::new(),
        }
    }

    /// Add resource metadata for explicit OTLP destinations (or in-memory exports).
    /// The built-in analytics exporter ignores these attributes.
    pub fn with_resource_attributes(mut self, attributes: HashMap<String, String>) -> Self {
        if !matches!(
            self.exporter,
            MetricsExporter::Otlp(OtelExporter::Statsig | OtelExporter::None)
        ) {
            self.resource_attributes = attributes;
        }
        self
    }

    /// Override the interval between periodic metric exports.
    pub fn with_export_interval(mut self, interval: Duration) -> Self {
        self.export_interval = Some(interval);
        self
    }

    /// Enable a manual reader for on-demand runtime snapshots.
    pub fn with_runtime_reader(mut self) -> Self {
        self.runtime_reader = true;
        self
    }

    /// Add a default tag that will be sent with every metric.
    pub fn with_tag(mut self, key: impl Into<String>, value: impl Into<String>) -> Result<Self> {
        let key = key.into();
        let value = value.into();
        validate_tag_key(&key)?;
        validate_tag_value(&value)?;
        self.default_tags.insert(key, value);
        Ok(self)
    }
}
