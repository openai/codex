use crate::error_subtype::http_status_sub_error_type;
use crate::manifest::PluginManifestFormat;
use crate::plugin_bundle_archive::PluginBundleUnpackError;
use crate::plugin_bundle_archive::unpack_plugin_bundle_tar_gz;
use crate::remote::REMOTE_GLOBAL_MARKETPLACE_NAME;
use crate::remote::REMOTE_WORKSPACE_MARKETPLACE_NAME;
use crate::remote::RemotePluginScope;
use crate::remote::RemotePluginServiceConfig;
use crate::remote::prepare_signing_key_request;
use crate::store::InstallManifest;
use crate::store::PluginInstallResult;
use crate::store::PluginStore;
use crate::store::PluginStoreEntryState;
use crate::store::PluginStoreError;
use crate::store::RemoteReplacement;
use crate::store::StagedBundle;
use crate::store::cleanup_backup;
use crate::store::error_context_sub_error_type;
use crate::store::migrate_staged_commands;
use crate::store::replace_remote_plugin_root;
use crate::store::validate_plugin_version_segment;
use crate::store::validated_install_manifest;
use codex_core_plugin_common::installed::MAX_REMOTE_PLUGIN_ID_BYTES;
use codex_core_plugin_common::plugin_id::PluginId;
use codex_core_plugin_common::plugin_id::PluginIdError;
use codex_http_client::HttpResponse;
use codex_http_client::RouteAwareRequestError;
use codex_login::CodexAuth;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_plugins::AGENT_PLUGIN_MANIFEST_RELATIVE_PATH;
use codex_utils_plugins::AgentPluginSchemaStatus;
use codex_utils_plugins::agent_plugin_schema_status;
use codex_utils_plugins::find_plugin_manifest_path;
use http::Method;
use http::StatusCode;
use serde_json::Value as JsonValue;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use url::Host;
use url::Url;

use codex_plugin_archive_verification::ArchiveVerificationFailure;
use codex_plugin_archive_verification::BundleDownloadError;
pub use codex_plugin_archive_verification::PluginArchiveVerification;
pub use codex_plugin_archive_verification::PluginInstallTelemetry;
use codex_plugin_archive_verification::PluginReleaseId;
use codex_plugin_archive_verification::RemotePluginArchiveDownload;
pub use codex_plugin_archive_verification::with_archive_verification_telemetry;

const REMOTE_PLUGIN_BUNDLE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);
const REMOTE_PLUGIN_BUNDLE_MAX_DOWNLOAD_BYTES: u64 = 100 * 1024 * 1024;
const REMOTE_PLUGIN_BUNDLE_ERROR_BODY_MAX_BYTES: u64 = 8 * 1024;
const REMOTE_PLUGIN_BUNDLE_MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
#[cfg(debug_assertions)]
const TEST_ALLOW_LOOPBACK_HTTP_REMOTE_PLUGIN_BUNDLES_ENV: &str =
    "CODEX_TEST_ALLOW_HTTP_REMOTE_PLUGIN_BUNDLE_DOWNLOADS";

#[derive(Clone)]
pub struct ValidatedRemotePluginBundle {
    plugin_id: PluginId,
    plugin_version: String,
    scope: RemotePluginScope,
    remote_plugin_id: String,
    app_manifest: Option<JsonValue>,
    bundle_download_url: String,
    archive_download: RemotePluginArchiveDownload,
}

impl ValidatedRemotePluginBundle {
    pub fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }

    pub fn plugin_version(&self) -> &str {
        &self.plugin_version
    }
}

impl std::fmt::Debug for ValidatedRemotePluginBundle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ValidatedRemotePluginBundle")
            .field("plugin_id", &self.plugin_id)
            .field("plugin_version", &self.plugin_version)
            .field("remote_plugin_id", &self.remote_plugin_id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RemotePluginBundleInstallError {
    #[error("backend did not return a release version for remote plugin `{remote_plugin_id}`")]
    MissingReleaseVersion { remote_plugin_id: String },

    #[error(
        "backend returned an invalid release version for remote plugin `{remote_plugin_id}`: {message}"
    )]
    InvalidReleaseVersion {
        remote_plugin_id: String,
        message: String,
    },

    #[error("backend did not return a download URL for remote plugin `{remote_plugin_id}`")]
    MissingBundleDownloadUrl {
        remote_plugin_id: String,
        reason: Option<BundleDownloadError>,
        plugin_release_id: Option<PluginReleaseId>,
    },

    #[error(
        "backend returned an invalid download URL for remote plugin `{remote_plugin_id}`: {source}"
    )]
    InvalidBundleDownloadUrl {
        remote_plugin_id: String,
        #[source]
        source: url::ParseError,
    },

    #[error(
        "backend returned an unsupported download URL scheme for remote plugin `{remote_plugin_id}`: {scheme}"
    )]
    UnsupportedBundleDownloadUrlScheme {
        remote_plugin_id: String,
        scheme: String,
    },

    #[error(
        "backend returned an invalid local plugin id for remote plugin `{remote_plugin_id}`: {source}"
    )]
    InvalidPluginId {
        remote_plugin_id: String,
        #[source]
        source: PluginIdError,
    },

    #[error("failed to send remote plugin bundle download request to {host}: {source}")]
    DownloadRequest {
        host: String,
        #[source]
        source: RouteAwareRequestError,
    },

    #[error("remote plugin bundle download from {host} failed with status {status}: {body}")]
    DownloadStatus {
        host: String,
        status: StatusCode,
        body: String,
    },

    #[error("failed to read remote plugin bundle download response from {host}: {source}")]
    DownloadBody {
        host: String,
        #[source]
        source: codex_http_client::HttpError,
    },

    #[error("remote plugin bundle download from {host} exceeded maximum size of {max_bytes} bytes")]
    DownloadTooLarge { host: String, max_bytes: u64 },

    #[error(
        "remote plugin bundle download from {host} resolved to unsupported URL scheme {scheme}"
    )]
    UnsupportedBundleDownloadFinalUrl { host: String, scheme: String },

    #[error(
        "plugin `{plugin_id}` version `{plugin_version}` failed archive verification: {source}"
    )]
    ArchiveVerification {
        plugin_id: String,
        plugin_version: String,
        plugin_release_id: Option<PluginReleaseId>,
        #[source]
        source: ArchiveVerificationFailure,
    },

    #[error(
        "remote plugin bundle extracted size would be {bytes} bytes, exceeding the maximum total size of {max_bytes} bytes"
    )]
    ExtractedBundleTooLarge { bytes: u64, max_bytes: u64 },

    #[error("{context}: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: io::Error,
    },

    #[error("{0}")]
    InvalidBundle(String),

    #[error("{0}")]
    Store(#[from] PluginStoreError),
}

impl RemotePluginBundleInstallError {
    fn io(context: &'static str, source: io::Error) -> Self {
        Self::Io { context, source }
    }

    /// Only failures before verification count as archive download failures.
    pub fn download_failure_reason(&self) -> Option<&'static str> {
        match self {
            Self::MissingBundleDownloadUrl { reason, .. } => {
                Some(reason.map_or("unknown", BundleDownloadError::as_str))
            }
            Self::InvalidBundleDownloadUrl { .. }
            | Self::UnsupportedBundleDownloadUrlScheme { .. }
            | Self::DownloadRequest { .. }
            | Self::DownloadStatus { .. }
            | Self::DownloadBody { .. }
            | Self::DownloadTooLarge { .. }
            | Self::UnsupportedBundleDownloadFinalUrl { .. } => Some("download_error"),
            Self::MissingReleaseVersion { .. }
            | Self::InvalidReleaseVersion { .. }
            | Self::InvalidPluginId { .. }
            | Self::ArchiveVerification { .. }
            | Self::ExtractedBundleTooLarge { .. }
            | Self::Io { .. }
            | Self::InvalidBundle(_)
            | Self::Store(_) => None,
        }
    }

    pub fn sub_error_type(&self) -> Option<String> {
        match self {
            Self::ArchiveVerification { source, .. } => Some(source.as_str().to_owned()),
            Self::Io { context, .. } => Some(error_context_sub_error_type(context)),
            Self::Store(err) => err.sub_error_type(),
            Self::DownloadStatus { status, .. } => {
                Some(http_status_sub_error_type(*status).to_string())
            }
            Self::MissingReleaseVersion { .. }
            | Self::InvalidReleaseVersion { .. }
            | Self::MissingBundleDownloadUrl { .. }
            | Self::InvalidBundleDownloadUrl { .. }
            | Self::UnsupportedBundleDownloadUrlScheme { .. }
            | Self::InvalidPluginId { .. }
            | Self::DownloadRequest { .. }
            | Self::DownloadBody { .. }
            | Self::DownloadTooLarge { .. }
            | Self::UnsupportedBundleDownloadFinalUrl { .. }
            | Self::ExtractedBundleTooLarge { .. }
            | Self::InvalidBundle(_) => None,
        }
    }
}

pub fn validate_remote_plugin_bundle(
    remote_plugin_id: &str,
    remote_marketplace_name: &str,
    scope: RemotePluginScope,
    plugin_name: &str,
    release_version: Option<&str>,
    archive_download: &RemotePluginArchiveDownload,
    app_manifest: Option<JsonValue>,
) -> Result<ValidatedRemotePluginBundle, RemotePluginBundleInstallError> {
    if remote_plugin_id.trim().len() > MAX_REMOTE_PLUGIN_ID_BYTES {
        return Err(
            PluginStoreError::Invalid("remote plugin ID exceeds its byte limit".into()).into(),
        );
    }
    let plugin_id = PluginId::new(plugin_name.to_string(), remote_marketplace_name.to_string())
        .map_err(|source| RemotePluginBundleInstallError::InvalidPluginId {
            remote_plugin_id: remote_plugin_id.to_string(),
            source,
        })?;
    let plugin_version = release_version
        .map(str::trim)
        .filter(|version| !version.is_empty())
        .ok_or_else(|| RemotePluginBundleInstallError::MissingReleaseVersion {
            remote_plugin_id: remote_plugin_id.to_string(),
        })?
        .to_string();
    validate_plugin_version_segment(&plugin_version).map_err(|message| {
        RemotePluginBundleInstallError::InvalidReleaseVersion {
            remote_plugin_id: remote_plugin_id.to_string(),
            message,
        }
    })?;
    let bundle_download_url = archive_download
        .bundle_download_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(
            || RemotePluginBundleInstallError::MissingBundleDownloadUrl {
                remote_plugin_id: remote_plugin_id.to_string(),
                reason: archive_download.bundle_download_error,
                plugin_release_id: archive_download.release_id().cloned(),
            },
        )?
        .to_string();
    let parsed_bundle_url = Url::parse(&bundle_download_url).map_err(|source| {
        RemotePluginBundleInstallError::InvalidBundleDownloadUrl {
            remote_plugin_id: remote_plugin_id.to_string(),
            source,
        }
    })?;
    if !is_allowed_bundle_download_url(
        &parsed_bundle_url,
        allow_test_loopback_http_bundle_downloads(),
    ) {
        return Err(
            RemotePluginBundleInstallError::UnsupportedBundleDownloadUrlScheme {
                remote_plugin_id: remote_plugin_id.to_string(),
                scheme: parsed_bundle_url.scheme().to_string(),
            },
        );
    }

    Ok(ValidatedRemotePluginBundle {
        plugin_id,
        plugin_version,
        scope,
        remote_plugin_id: remote_plugin_id.to_string(),
        app_manifest,
        bundle_download_url,
        archive_download: archive_download.clone(),
    })
}

fn allow_test_loopback_http_bundle_downloads() -> bool {
    #[cfg(debug_assertions)]
    {
        if let Ok(value) = std::env::var(TEST_ALLOW_LOOPBACK_HTTP_REMOTE_PLUGIN_BUNDLES_ENV) {
            return value == "1";
        }
    }

    false
}

fn is_allowed_bundle_download_url(url: &Url, allow_loopback_http: bool) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => allow_loopback_http && is_loopback_url(url),
        _ => false,
    }
}

fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(addr)) => addr.is_loopback(),
        Some(Host::Ipv6(addr)) => addr.is_loopback(),
        Some(Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

pub async fn download_and_install_remote_plugin_bundle(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    writer: &crate::store::RemoteCacheWriter,
    bundle: ValidatedRemotePluginBundle,
) -> Result<(PluginInstallResult, PluginArchiveVerification), RemotePluginBundleInstallError> {
    let download = download_remote_plugin_bundle(config, auth, bundle).await?;
    writer
        .spawn_blocking(move |codex_home| download.install(codex_home))
        .await
        .map_err(|err| {
            RemotePluginBundleInstallError::InvalidBundle(format!(
                "failed to join remote plugin bundle install task: {err}"
            ))
        })?
}

pub async fn download_and_extract_remote_plugin_bundle_to_path(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    bundle: ValidatedRemotePluginBundle,
    destination: AbsolutePathBuf,
) -> Result<AbsolutePathBuf, RemotePluginBundleInstallError> {
    let download = download_remote_plugin_bundle(config, auth, bundle).await?;
    tokio::task::spawn_blocking(move || {
        extract_remote_plugin_bundle_to_path(download.bundle, download.bytes, destination)
    })
    .await
    .map_err(|err| {
        RemotePluginBundleInstallError::InvalidBundle(format!(
            "failed to join remote plugin bundle extraction task: {err}"
        ))
    })?
}

/// Keeps downloaded bytes bound to the metadata used to verify them.
pub struct DownloadedRemotePluginBundle {
    bundle: ValidatedRemotePluginBundle,
    bytes: Vec<u8>,
    verification: PluginArchiveVerification,
}

impl DownloadedRemotePluginBundle {
    pub(crate) fn stage(
        self,
        store: &PluginStore,
    ) -> Result<StagedBundle, RemotePluginBundleInstallError> {
        stage_remote_plugin_bundle(store, self.bundle, self.bytes)
    }

    pub fn install(
        self,
        codex_home: PathBuf,
    ) -> Result<(PluginInstallResult, PluginArchiveVerification), RemotePluginBundleInstallError>
    {
        let store = PluginStore::try_new(codex_home)?;
        let live = store.plugin_base_root(&self.bundle.plugin_id);
        let before = PluginStoreEntryState::read(live.as_path())?;
        let installed = install_remote_plugin_bundle(&store, self.bundle, self.bytes, &before)?;
        Ok((installed, self.verification))
    }
}

pub async fn download_remote_plugin_bundle(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    bundle: ValidatedRemotePluginBundle,
) -> Result<DownloadedRemotePluginBundle, RemotePluginBundleInstallError> {
    bundle
        .download(config, /*limit*/ None)
        .await
        .map_err(|failure| failure.1)?
        .verify(config, auth)
        .await
}

pub(crate) struct UnverifiedBundle {
    bundle: ValidatedRemotePluginBundle,
    bytes: Vec<u8>,
}

impl ValidatedRemotePluginBundle {
    pub(crate) async fn download(
        self,
        config: &RemotePluginServiceConfig,
        limit: Option<u64>,
    ) -> Result<UnverifiedBundle, Box<(Self, RemotePluginBundleInstallError)>> {
        match download_remote_plugin_bundle_with_limit(
            config,
            &self.bundle_download_url,
            limit
                .unwrap_or(REMOTE_PLUGIN_BUNDLE_MAX_DOWNLOAD_BYTES)
                .min(REMOTE_PLUGIN_BUNDLE_MAX_DOWNLOAD_BYTES),
        )
        .await
        {
            Ok(bytes) => Ok(UnverifiedBundle {
                bundle: self,
                bytes,
            }),
            Err(err) => Err(Box::new((self, err))),
        }
    }
}

impl UnverifiedBundle {
    pub(crate) async fn verify(
        self,
        config: &RemotePluginServiceConfig,
        auth: Option<&CodexAuth>,
    ) -> Result<DownloadedRemotePluginBundle, RemotePluginBundleInstallError> {
        let Self { bundle, bytes } = self;
        let (bytes, verification) = bundle
            .archive_download
            .verify(
                bytes,
                bundle.scope.telemetry_label(),
                &config.chatgpt_base_url,
                &config.signing_key_cache,
                |url| prepare_signing_key_request(config, url, auth),
            )
            .await
            .map_err(
                |source| RemotePluginBundleInstallError::ArchiveVerification {
                    plugin_id: bundle.plugin_id.as_key(),
                    plugin_version: bundle.plugin_version.clone(),
                    plugin_release_id: bundle.archive_download.release_id().cloned(),
                    source,
                },
            )?;
        Ok(DownloadedRemotePluginBundle {
            bundle,
            bytes,
            verification,
        })
    }
}

async fn download_remote_plugin_bundle_with_limit(
    config: &RemotePluginServiceConfig,
    bundle_download_url: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, RemotePluginBundleInstallError> {
    let response = config
        .http_request(Method::GET, bundle_download_url)
        .timeout(REMOTE_PLUGIN_BUNDLE_DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|source| RemotePluginBundleInstallError::DownloadRequest {
            host: Url::parse(bundle_download_url)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
                .unwrap_or_else(|| "unknown-host".to_string()),
            source: source.without_url(),
        })?;

    let final_url = response.url().clone();
    // Keep only the host in URL error fields.
    let host = final_url.host_str().unwrap_or("unknown-host").to_string();
    // The shared client has already followed redirects here. Reject an unsupported final scheme
    // before caching a backend-issued bundle.
    if !is_allowed_bundle_download_url(&final_url, allow_test_loopback_http_bundle_downloads()) {
        return Err(
            RemotePluginBundleInstallError::UnsupportedBundleDownloadFinalUrl {
                host,
                scheme: final_url.scheme().to_string(),
            },
        );
    }

    let status = response.status();
    if !status.is_success() {
        let mut response = response;
        let mut body = Vec::new();
        let mut body_truncated = false;
        let mut body_read_error = None;
        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(source) => {
                    body_read_error = Some(source.without_url());
                    break;
                }
            };
            let remaining = REMOTE_PLUGIN_BUNDLE_ERROR_BODY_MAX_BYTES as usize - body.len();
            if chunk.len() > remaining {
                body.extend_from_slice(&chunk[..remaining]);
                body_truncated = true;
                break;
            }
            body.extend_from_slice(&chunk);
        }

        let mut body = String::from_utf8_lossy(&body).into_owned();
        if body_truncated {
            body.push_str(&format!(
                "\n[response body truncated after {REMOTE_PLUGIN_BUNDLE_ERROR_BODY_MAX_BYTES} bytes]"
            ));
        }
        if let Some(source) = body_read_error {
            body.push_str(&format!("\n[failed to read response body: {source}]"));
        }
        return Err(RemotePluginBundleInstallError::DownloadStatus { host, status, body });
    }

    read_response_body_with_limit(response, &host, max_bytes).await
}

async fn read_response_body_with_limit(
    mut response: HttpResponse,
    host: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, RemotePluginBundleInstallError> {
    if let Some(content_length) = response.content_length() {
        enforce_download_size_limit(host, content_length, max_bytes)?;
    }

    let mut body = Vec::new();
    while let Some(chunk) =
        response
            .chunk()
            .await
            .map_err(|source| RemotePluginBundleInstallError::DownloadBody {
                host: host.to_string(),
                source: source.without_url(),
            })?
    {
        let next_len = body.len() as u64 + chunk.len() as u64;
        enforce_download_size_limit(host, next_len, max_bytes)?;
        body.extend_from_slice(&chunk);
    }

    Ok(body)
}

fn enforce_download_size_limit(
    host: &str,
    bytes: u64,
    max_bytes: u64,
) -> Result<(), RemotePluginBundleInstallError> {
    if bytes > max_bytes {
        return Err(RemotePluginBundleInstallError::DownloadTooLarge {
            host: host.to_string(),
            max_bytes,
        });
    }
    Ok(())
}

fn install_remote_plugin_bundle(
    store: &PluginStore,
    bundle: ValidatedRemotePluginBundle,
    bundle_bytes: Vec<u8>,
    before: &PluginStoreEntryState,
) -> Result<PluginInstallResult, RemotePluginBundleInstallError> {
    let staged = stage_remote_plugin_bundle(store, bundle, bundle_bytes)?;
    let live = store.plugin_base_root(&staged.id);
    match replace_remote_plugin_root(live.as_path(), Some(&staged), before)? {
        RemoteReplacement::Applied(Some(backup)) => cleanup_backup(backup),
        RemoteReplacement::Applied(None) | RemoteReplacement::SameReleaseInstalled => {}
    }
    Ok(PluginInstallResult {
        installed_path: store.plugin_root(&staged.id, &staged.version),
        plugin_id: staged.id,
        plugin_version: staged.version,
    })
}

fn stage_remote_plugin_bundle(
    store: &PluginStore,
    bundle: ValidatedRemotePluginBundle,
    bundle_bytes: Vec<u8>,
) -> Result<StagedBundle, RemotePluginBundleInstallError> {
    let live = store.plugin_base_root(&bundle.plugin_id);
    let directory = tempfile::Builder::new()
        .prefix(".plugin-install-")
        .tempdir_in(crate::store::staging_dir_for(live.as_path())?)
        .map_err(|e| RemotePluginBundleInstallError::io("failed to stage plugin entry", e))?;
    let entry = directory.path().join("entry");
    let version = entry.join(&bundle.plugin_version);
    extract_plugin_bundle_tar_gz(&bundle_bytes, &version)?;
    let root = find_extracted_plugin_root(&version)?;
    prepare_extracted_remote_plugin_root(&root, &bundle)?;
    let loaded = validated_install_manifest(&root, InstallManifest::OnDisk, &bundle.plugin_id)?;
    migrate_staged_commands(&root);
    let has_workspace_hooks = bundle.plugin_id.marketplace_name
        == REMOTE_WORKSPACE_MARKETPLACE_NAME
        && (loaded.manifest.paths.hooks.is_some()
            || (loaded.format == PluginManifestFormat::Legacy
                && root.join("hooks/hooks.json").is_file()));
    PluginStore::write_remote_plugin_install_metadata(&entry, &bundle.remote_plugin_id)?;

    let hook_root = has_workspace_hooks
        .then(|| AbsolutePathBuf::from_absolute_path_checked(root))
        .transpose()
        .map_err(|err| RemotePluginBundleInstallError::io("invalid staged hook root", err))?;
    Ok(StagedBundle {
        hook_root,
        directory,
        id: bundle.plugin_id,
        remote_id: bundle.remote_plugin_id,
        version: bundle.plugin_version,
    })
}

fn extract_remote_plugin_bundle_to_path(
    bundle: ValidatedRemotePluginBundle,
    bundle_bytes: Vec<u8>,
    destination: AbsolutePathBuf,
) -> Result<AbsolutePathBuf, RemotePluginBundleInstallError> {
    if destination.as_path().exists() {
        return Err(RemotePluginBundleInstallError::InvalidBundle(format!(
            "plugin checkout destination already exists: {}",
            destination.display()
        )));
    }

    let parent = destination.as_path().parent().ok_or_else(|| {
        RemotePluginBundleInstallError::InvalidBundle(format!(
            "plugin checkout destination has no parent: {}",
            destination.display()
        ))
    })?;
    fs::create_dir_all(parent).map_err(|source| {
        RemotePluginBundleInstallError::io("failed to create plugin checkout directory", source)
    })?;

    let extract_dir = tempfile::Builder::new()
        .prefix("remote-plugin-checkout-")
        .tempdir_in(parent)
        .map_err(|source| {
            RemotePluginBundleInstallError::io(
                "failed to create remote plugin bundle extraction directory",
                source,
            )
        })?;

    extract_plugin_bundle_tar_gz(&bundle_bytes, extract_dir.path())?;
    let plugin_root = find_extracted_plugin_root(extract_dir.path())?;
    let manifest = crate::manifest::load_plugin_manifest(&plugin_root).ok_or_else(|| {
        RemotePluginBundleInstallError::InvalidBundle(
            "remote plugin bundle did not contain a valid plugin.json".to_string(),
        )
    })?;
    if manifest.name != bundle.plugin_id.plugin_name {
        return Err(RemotePluginBundleInstallError::InvalidBundle(format!(
            "plugin.json name `{}` does not match remote plugin name `{}`",
            manifest.name, bundle.plugin_id.plugin_name
        )));
    }

    let staged_path = extract_dir.keep();
    fs::rename(&staged_path, destination.as_path()).map_err(|source| {
        RemotePluginBundleInstallError::io(
            "failed to activate checked out plugin directory",
            source,
        )
    })?;

    Ok(destination)
}

fn prepare_extracted_remote_plugin_root(
    plugin_root: &Path,
    bundle: &ValidatedRemotePluginBundle,
) -> Result<(), RemotePluginBundleInstallError> {
    if bundle.plugin_id.marketplace_name != REMOTE_GLOBAL_MARKETPLACE_NAME {
        return Ok(());
    }

    overwrite_plugin_manifest_version(plugin_root, &bundle.plugin_version)?;
    if let Some(app_manifest) = &bundle.app_manifest {
        overwrite_plugin_app_manifest(plugin_root, app_manifest)?;
    }
    Ok(())
}

fn overwrite_plugin_manifest_version(
    plugin_root: &Path,
    plugin_version: &str,
) -> Result<(), RemotePluginBundleInstallError> {
    let manifest_path = find_plugin_manifest_path(plugin_root).ok_or_else(|| {
        RemotePluginBundleInstallError::InvalidBundle(
            "remote plugin bundle did not contain a valid plugin.json".to_string(),
        )
    })?;
    let contents = fs::read_to_string(&manifest_path).map_err(|source| {
        RemotePluginBundleInstallError::io("failed to read remote plugin manifest", source)
    })?;
    if manifest_path == plugin_root.join(AGENT_PLUGIN_MANIFEST_RELATIVE_PATH)
        && agent_plugin_schema_status(&contents) == AgentPluginSchemaStatus::Supported
    {
        return Ok(());
    }
    let mut manifest: JsonValue = serde_json::from_str(&contents).map_err(|err| {
        RemotePluginBundleInstallError::InvalidBundle(format!(
            "failed to parse remote plugin manifest: {err}"
        ))
    })?;
    let Some(manifest_object) = manifest.as_object_mut() else {
        return Err(RemotePluginBundleInstallError::InvalidBundle(
            "remote plugin manifest must be a JSON object".to_string(),
        ));
    };
    manifest_object.insert(
        "version".to_string(),
        JsonValue::String(plugin_version.to_string()),
    );
    write_json_file(
        &manifest_path,
        &manifest,
        "failed to write remote plugin manifest",
    )
}

fn overwrite_plugin_app_manifest(
    plugin_root: &Path,
    app_manifest: &JsonValue,
) -> Result<(), RemotePluginBundleInstallError> {
    let app_manifest_path = crate::manifest::load_plugin_manifest(plugin_root)
        .and_then(|manifest| manifest.paths.apps.map(|path| path.to_path_buf()))
        .unwrap_or_else(|| plugin_root.join(".app.json"));
    write_json_file(
        &app_manifest_path,
        app_manifest,
        "failed to write remote plugin app manifest",
    )
}

fn write_json_file(
    path: &Path,
    value: &JsonValue,
    context: &'static str,
) -> Result<(), RemotePluginBundleInstallError> {
    let parent = path.parent().ok_or_else(|| {
        RemotePluginBundleInstallError::InvalidBundle(format!(
            "remote plugin output path has no parent: {}",
            path.display()
        ))
    })?;
    fs::create_dir_all(parent)
        .map_err(|source| RemotePluginBundleInstallError::io(context, source))?;
    let mut contents = serde_json::to_vec_pretty(value).map_err(|err| {
        RemotePluginBundleInstallError::InvalidBundle(format!(
            "failed to serialize remote plugin JSON override: {err}"
        ))
    })?;
    contents.push(b'\n');
    fs::write(path, contents).map_err(|source| RemotePluginBundleInstallError::io(context, source))
}

fn extract_plugin_bundle_tar_gz(
    bytes: &[u8],
    destination: &Path,
) -> Result<(), RemotePluginBundleInstallError> {
    extract_plugin_bundle_tar_gz_with_limits(
        bytes,
        destination,
        REMOTE_PLUGIN_BUNDLE_MAX_EXTRACTED_BYTES,
    )
}

fn extract_plugin_bundle_tar_gz_with_limits(
    bytes: &[u8],
    destination: &Path,
    max_total_bytes: u64,
) -> Result<(), RemotePluginBundleInstallError> {
    unpack_plugin_bundle_tar_gz(bytes, destination, max_total_bytes).map_err(|err| match err {
        PluginBundleUnpackError::ExtractedBundleTooLarge { bytes, max_bytes } => {
            RemotePluginBundleInstallError::ExtractedBundleTooLarge { bytes, max_bytes }
        }
        PluginBundleUnpackError::Io { context, source } => {
            RemotePluginBundleInstallError::io(context, source)
        }
        PluginBundleUnpackError::InvalidBundle(message) => {
            RemotePluginBundleInstallError::InvalidBundle(message)
        }
    })
}

fn find_extracted_plugin_root(
    extraction_root: &Path,
) -> Result<PathBuf, RemotePluginBundleInstallError> {
    if is_standard_plugin_root(extraction_root) {
        return Ok(extraction_root.to_path_buf());
    }

    Err(RemotePluginBundleInstallError::InvalidBundle(
        "remote plugin bundle did not contain a standard plugin root with plugin.json".to_string(),
    ))
}

fn is_standard_plugin_root(path: &Path) -> bool {
    find_plugin_manifest_path(path).is_some()
}

#[cfg(test)]
#[path = "remote_bundle_download_tests.rs"]
mod download_tests;

#[cfg(test)]
#[path = "remote_bundle_tests.rs"]
mod tests;
