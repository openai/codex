//! Retains bounded failure details and native causes while redacting credential JSON data errors.

use codex_keyring_store::CredentialStoreError;
use std::io::ErrorKind;

#[derive(thiserror::Error)]
struct CredentialStorageError {
    context: &'static str,
    stage: Option<&'static str>,
    reason: Option<&'static str>,
    #[source]
    source: anyhow::Error,
}

impl std::fmt::Display for CredentialStorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {:#}", self.context, self.source)
    }
}

impl std::fmt::Debug for CredentialStorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

// Only a credential we actually read and failed to decode can be replaced by explicit sign-in.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct InvalidCredentialJson(std::io::Error);

pub(super) fn is_invalid_json(error: &std::io::Error) -> bool {
    matches!(error.get_ref(), Some(source) if source.is::<InvalidCredentialJson>())
}

/// Only the bounded classification survives redaction. Keep the original
/// diagnostic and its source chain out of metric attributes.
pub(super) fn save_failure(
    error: &std::io::Error,
    stage: &'static str,
) -> (&'static str, Option<&'static str>) {
    if is_invalid_json(error) {
        return ("deserialize", Some("invalid_json"));
    }
    if let Some(source) = error.get_ref() {
        if let Some(storage) = source.downcast_ref::<CredentialStorageError>() {
            return (storage.stage.unwrap_or(stage), storage.reason);
        }
        if source.is::<serde_json::Error>() {
            return ("serialize", Some("json_error"));
        }
    }
    (stage, io_reason(error.kind()))
}

fn io_reason(kind: ErrorKind) -> Option<&'static str> {
    match kind {
        ErrorKind::Interrupted => Some("interrupted"),
        ErrorKind::StorageFull => Some("disk_full"),
        ErrorKind::QuotaExceeded => Some("quota_exceeded"),
        ErrorKind::ReadOnlyFilesystem => Some("read_only"),
        ErrorKind::AlreadyExists => Some("already_exists"),
        ErrorKind::NotFound => Some("not_found"),
        ErrorKind::IsADirectory => Some("is_directory"),
        ErrorKind::NotADirectory => Some("not_directory"),
        ErrorKind::InvalidData => Some("invalid_data"),
        _ => codex_otel::auth_storage::secure_error_kind(kind),
    }
}

pub(super) fn invalid_json(context: &'static str, error: serde_json::Error) -> std::io::Error {
    std::io::Error::other(InvalidCredentialJson(with_context(context, error)))
}

pub(super) fn with_context(
    context: &'static str,
    source: impl Into<anyhow::Error>,
) -> std::io::Error {
    let mut source = source.into();
    let (stage, mut reason) = match codex_secrets::local_failure(&source) {
        Some((stage, reason)) => (Some(stage), reason),
        None => (None, None),
    };
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(source.as_ref());
    while let Some(error) = cause {
        if let Some(keyring) = error.downcast_ref::<CredentialStoreError>() {
            reason = reason.or_else(|| keyring.failure_reason());
        }
        if let Some(error) = error.downcast_ref::<serde_json::Error>() {
            reason = Some("invalid_json");
            if error.is_data() {
                // Discard the entire chain: serde errors and their context may contain credentials.
                source = anyhow::anyhow!(
                    "invalid credential JSON ({:?} at line {} column {})",
                    error.classify(),
                    error.line(),
                    error.column(),
                );
                break;
            }
        }
        cause = if let Some(error) = error.downcast_ref::<std::io::Error>() {
            reason = reason.or_else(|| io_reason(error.kind()));
            // io::Error::source() skips its contained error.
            error.get_ref().map(|error| error as &dyn std::error::Error)
        } else {
            error.source()
        };
    }
    std::io::Error::other(CredentialStorageError {
        context,
        stage,
        reason,
        source,
    })
}
