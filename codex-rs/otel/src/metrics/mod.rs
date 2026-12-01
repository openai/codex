pub(crate) mod buffered;
mod catalog_lookups;
mod client;
mod config;
mod error;
pub(crate) mod names;
mod process;
pub(crate) mod runtime_metrics;
pub(crate) mod tags;
pub(crate) mod timer;
pub(crate) mod validation;

use self::client::MetricsClientInner;
use crate::config::StatsigMetricsSettings;
pub use crate::metrics::buffered::record_global_duration;
pub use crate::metrics::buffered::record_global_operation;
pub use crate::metrics::catalog_lookups::CatalogLookupPurpose;
pub use crate::metrics::catalog_lookups::CatalogLookupResult;
pub use crate::metrics::catalog_lookups::CatalogLookupSource;
pub use crate::metrics::client::MetricsClient;
pub use crate::metrics::config::MetricsConfig;
pub use crate::metrics::config::MetricsExporter;
pub use crate::metrics::error::MetricsError;
pub use crate::metrics::error::Result;
pub use crate::metrics::process::record_process_start_once;
use arc_swap::ArcSwapOption;
pub use names::*;
use std::sync::Arc;
use std::sync::OnceLock;
pub use tags::ORIGINATOR_TAG;
pub use tags::SessionMetricTagValues;
pub use tags::bounded_originator_tag_value;

type ActiveMetrics = Arc<ArcSwapOption<MetricsClientInner>>;

static GLOBAL_METRICS: OnceLock<ActiveMetrics> = OnceLock::new();

pub(crate) fn install_global(mut metrics: MetricsClient) -> MetricsClient {
    let active = GLOBAL_METRICS.get_or_init(Default::default);
    metrics.active = Some(Arc::clone(active));
    buffered::GLOBAL.enable(&metrics);
    metrics
}

pub fn global() -> Option<MetricsClient> {
    let active = GLOBAL_METRICS.get()?;
    Some(MetricsClient {
        inner: active.load_full()?,
        active: Some(Arc::clone(active)),
    })
}

/// Count a completed catalog lookup on the current exporter without blocking a synchronous read.
pub fn record_model_catalog_lookup(
    purpose: CatalogLookupPurpose,
    outcome: CatalogLookupResult,
    source: CatalogLookupSource,
) {
    if let Some(active) = GLOBAL_METRICS.get() {
        record_catalog_lookup_on(active, purpose, outcome, source);
    }
}

fn record_catalog_lookup_on(
    active: &ActiveMetrics,
    purpose: CatalogLookupPurpose,
    outcome: CatalogLookupResult,
    source: CatalogLookupSource,
) {
    if let Some(inner) = active.load().as_ref()
        && let Some(lookups) = &inner.catalog_lookups
    {
        lookups.record(purpose, outcome, source);
    }
}

pub(crate) fn global_statsig_settings() -> Option<StatsigMetricsSettings> {
    let active = GLOBAL_METRICS.get()?.load();
    let inner = active.as_ref()?;
    if inner.network_policy.is_managed() {
        return None;
    }
    inner.statsig_settings.clone()
}
