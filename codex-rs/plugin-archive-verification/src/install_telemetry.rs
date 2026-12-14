//! Supplies archive-specific fields and attribution for remote plugin install analytics.

use crate::ArchiveVerificationFailure;
use crate::BundleDownloadError;
use crate::PluginArchiveVerification;
use crate::PluginReleaseId;
use serde::Serialize;

/// Fields flattened into an existing plugin install or install-failed event.
#[derive(Debug, Default, Serialize)]
pub struct PluginInstallTelemetry {
    #[serde(skip_serializing_if = "Option::is_none")]
    archive_verification: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugin_release_id: Option<PluginReleaseId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugin_scope: Option<&'static str>,
    // Only Plugin Service can explain a missing URL. The receiver already knows
    // transfer and verifier failures from the existing error_type.
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_reason: Option<BundleDownloadError>,
}

impl PluginInstallTelemetry {
    pub fn installed(verification: PluginArchiveVerification) -> Self {
        Self {
            archive_verification: Some(verification.as_str()),
            ..Self::default()
        }
    }

    pub fn remote_plugin_id<'a>(requested: &'a str, catalog: Option<&'a str>) -> &'a str {
        catalog.unwrap_or(requested)
    }

    pub fn with_plugin_scope(mut self, scope: Option<&'static str>) -> Self {
        self.plugin_scope = scope;
        self
    }

    pub fn missing_download_url(
        reason: Option<BundleDownloadError>,
        plugin_release_id: Option<PluginReleaseId>,
    ) -> Self {
        Self {
            failure_reason: reason,
            plugin_release_id,
            ..Self::default()
        }
    }

    pub fn archive_failed(
        failure: ArchiveVerificationFailure,
        plugin_release_id: Option<PluginReleaseId>,
    ) -> (&'static str, Option<String>, Self) {
        (
            "remote_bundle_archive_verification",
            Some(failure.as_str().to_owned()),
            Self {
                plugin_release_id,
                ..Self::default()
            },
        )
    }
}
