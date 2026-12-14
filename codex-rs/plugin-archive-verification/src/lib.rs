mod archive_signing_keys;
mod archive_verification;
mod cli_telemetry;
mod install_telemetry;

#[cfg(test)]
mod test_support;

pub use archive_signing_keys::SigningKeyCache;
pub use archive_verification::ArchiveVerificationFailure;
pub use archive_verification::BundleDownloadError;
pub use archive_verification::PluginArchiveVerification;
pub use archive_verification::PluginReleaseId;
pub use archive_verification::RemotePluginArchiveDownload;
pub use cli_telemetry::with_archive_verification_telemetry;
pub use install_telemetry::PluginInstallTelemetry;
