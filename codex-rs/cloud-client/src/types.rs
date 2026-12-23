//! Caller-facing native gRPC types. Diagnostics never include credentials or server payloads.

use bytes::Bytes;
use codex_http_client::CHATGPT_ACCOUNT_ID_HEADER;
use http::HeaderMap;
use http::HeaderValue;
use http::header::AUTHORIZATION;
use std::fmt;

/// Caller-owned ChatGPT bearer token and selected account, validated as HTTP headers.
#[derive(Clone, Debug)]
pub struct Credentials {
    pub(crate) headers: HeaderMap,
}

impl Credentials {
    pub fn new(bearer_token: &str, account_id: &str) -> Result<Self, Error> {
        if bearer_token.is_empty() || account_id.is_empty() {
            return Err(Error::InvalidCredentials);
        }
        let mut headers = HeaderMap::new();
        for (name, value) in [
            (AUTHORIZATION, format!("Bearer {bearer_token}")),
            (
                http::HeaderName::from_static(CHATGPT_ACCOUNT_ID_HEADER),
                account_id.to_owned(),
            ),
        ] {
            let mut value = HeaderValue::from_str(&value).map_err(|_| Error::InvalidCredentials)?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        Ok(Self { headers })
    }
}

/// Resume an existing thread; `wait` distinguishes admission from readiness.
#[derive(Clone, prost::Message)]
#[prost(skip_debug)]
pub struct ResumeRequest {
    #[prost(string, tag = "1")]
    pub thread_id: String,
    #[prost(bool, tag = "2")]
    pub wait: bool,
    #[prost(bool, tag = "3")]
    pub shared_access: bool,
}

/// An Attach event with selected typed transcript updates and otherwise opaque payloads.
/// The opaque variants carry the original native Notification or ServerRequest protobuf bytes.
pub enum Event {
    Notification(Bytes),
    Transcript(Box<crate::TranscriptEvent>),
    ServerRequest(Bytes),
}

impl fmt::Debug for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Notification(_) => "Notification([redacted])",
            Self::Transcript(_) => "Transcript([redacted])",
            Self::ServerRequest(_) => "ServerRequest([redacted])",
        })
    }
}

/// Native gRPC status, including binary error details. Payloads are redacted in diagnostics.
pub struct RpcStatus {
    pub code: i32,
    pub message: String,
    pub details: Bytes,
}

impl fmt::Debug for RpcStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcStatus")
            .field("code", &self.code)
            .finish_non_exhaustive()
    }
}

impl From<tonic::Status> for Error {
    fn from(status: tonic::Status) -> Self {
        Self::Rpc(RpcStatus {
            code: status.code() as i32,
            message: status.message().to_owned(),
            details: Bytes::copy_from_slice(status.details()),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid gRPC origin (HTTPS required except on unrestricted unmanaged loopback)")]
    InvalidEndpoint,
    #[error("invalid bearer token or account header")]
    InvalidCredentials,
    #[error("could not construct the HTTP client")]
    ClientBuild,
    #[error("gRPC request timed out; request outcome may be unknown")]
    Timeout,
    #[error("gRPC failed; request outcome may be unknown: {0:?}")]
    Rpc(RpcStatus),
    #[error("Cloud model catalog is unavailable")]
    ModelCatalogUnavailable,
    #[error("Cloud model catalog exceeds the response limit")]
    ModelCatalogTooLarge,
    #[error("Could not connect to the Cloud thread for voice")]
    RealtimeConnect,
    #[error("Cloud voice could not determine the server time")]
    RealtimeClockUnavailable,
    #[error("Cloud voice connection rejected: {0}")]
    RealtimeRejected(http::StatusCode),
    #[error("Cloud voice connection closed")]
    RealtimeDisconnected,
    #[error("Cloud environment catalog is unavailable")]
    EnvironmentCatalogUnavailable,
    #[error("Check that the Cloud computer is connected and you have access to this file.")]
    FilePreviewUnavailable,
    #[error("This Cloud file is too large to preview.")]
    FilePreviewTooLarge,
    #[error("invalid gRPC event envelope")]
    InvalidResponse,
    #[error("cloud response contains an unsupported {0}")]
    UnsupportedResponse(&'static str),
}
