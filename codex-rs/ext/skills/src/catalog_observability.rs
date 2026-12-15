//! Measures published skill catalogs, excluding cached reads.

use crate::catalog::SkillCatalog;
use codex_extension_api::ExtensionMetrics;
use codex_extension_api::record_catalog_entries;

pub(crate) enum CatalogSource {
    Cloud,
    ExecutorV1,
    ExecutorV2,
    Direct,
}

pub(crate) fn record_catalog(
    metrics: Option<&dyn ExtensionMetrics>,
    source: CatalogSource,
    catalog: &SkillCatalog,
) {
    let (stage, discovery_version) = match source {
        CatalogSource::Cloud => ("cloud", None),
        CatalogSource::ExecutorV1 => ("executor", Some("v1")),
        CatalogSource::ExecutorV2 => ("executor", Some("v2")),
        CatalogSource::Direct => ("executor", Some("direct")),
    };
    record_catalog_entries(
        metrics,
        "codex.skills.catalog.entries",
        stage,
        discovery_version,
        catalog.entries.len(),
        catalog.is_partial,
        catalog.warnings.len(),
    );
}
