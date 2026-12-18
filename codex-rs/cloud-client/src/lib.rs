//! Native client for Codex Cloud threads, using shared transport policy for gRPC and voice signaling.
//!
//! Credentials and account selection belong to the caller. Only reads and initial Attach
//! setup may retry a malformed status. Resume and mutations may already have been admitted.
//! Dropping a live stream detaches without interrupting the thread or answering approvals.

mod activation;
mod activation_wire;
mod discovery;
mod environments;
mod fork;
mod history;
mod history_wire;
mod item_wire;
mod items;
mod prewarm;
mod realtime;
mod transcript;
mod transcript_wire;
mod transport;
mod turns;
mod turns_wire;
mod types;
mod wire;

pub use activation::ActivePermissionProfile;
pub use activation::ApprovalPolicy;
pub use activation::ApprovalsReviewer;
pub use activation::CollaborationMode;
pub use activation::CollaborationSettings;
pub use activation::GitInfo;
pub use activation::NetworkAccess;
pub use activation::SandboxPolicy;
pub use activation::SessionSource;
pub use activation::SubAgentSource;
pub use activation::ThreadActivation;
pub use activation::ThreadActiveFlag;
pub use activation::ThreadEnvironment;
pub use activation::ThreadHistoryMode;
pub use activation::ThreadSnapshot;
pub use activation::ThreadStatus;
pub use discovery::ThreadListQuery;
pub use discovery::ThreadPage;
pub use discovery::ThreadReadState;
pub use discovery::ThreadSortDirection;
pub use discovery::ThreadSortKey;
pub use discovery::ThreadUnreadPosition;
pub use environments::SavedEnvironment;
pub use history::HistoryAccess;
pub use history::HistoryItem;
pub use history::HistoryOrder;
pub use history::HistoryPage;
pub use history::HistoryQuery;
pub use history::HistoryTurn;
pub use history::ListItemsRequest;
pub use history::ListTurnsRequest;
pub use items::AgentMessagePhase;
pub use items::AgentQuestion;
pub use items::CommandAction;
pub use items::CommandExecutionSource;
pub use items::CommandSummary;
pub use items::ItemLifecycle;
pub use items::ItemStatus;
pub use items::ItemSummary;
pub use items::MessageFileEnvironment;
pub use prewarm::EnvironmentSelection;
pub use prewarm::ProjectEnvironment;
pub use realtime::RealtimeConnection;
pub use transcript::FileUpdate;
pub use transcript::InventoryChange;
pub use transcript::ItemDelta;
pub use transcript::PatchKind;
pub use transcript::PatchUpdate;
pub use transcript::TranscriptEvent;
pub use transcript::TranscriptUpdate;
pub use transcript::TurnFailure;
pub use transcript::TurnStatus;
pub use transcript::TurnSummary;
pub use transcript::VoiceEvent;
pub use turns::AddUserMessageRequest;
pub use turns::Admission;
pub use turns::AdmissionOutcome;
pub use turns::ImageDetail;
pub use turns::ImageReference;
pub use turns::InterruptTurnRequest;
pub use turns::MutationError;
pub use turns::SubmissionMode;
pub use turns::UserMessageInput;
pub use turns::UserMessageTextElement;
pub use types::Credentials;
pub use types::Error;
pub use types::Event;
pub use types::ResumeRequest;
pub use types::RpcStatus;

use bytes::Bytes;
use bytes::BytesMut;
use codex_http_client::HttpClientFactory;
use futures::FutureExt;
use futures::StreamExt;
use futures::stream::BoxStream;
use prost::Message;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tonic::client::Grpc;
use tonic_prost::ProstCodec;
use transport::HttpPool;
use transport::Transport;
use url::Url;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(150);
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
const MODEL_CATALOG_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_MODEL_CATALOG_BYTES: usize = 1024 * 1024;

/// One fixed origin and account. Construct a new client when credentials change.
/// Supply a trusted native gRPC origin, without a path (not the HTTP `/grpc` gateway).
#[derive(Clone)]
pub struct Client {
    grpc: Grpc<Transport>,
    http: Arc<HttpPool>,
    model_catalog_url: Url,
    factory: HttpClientFactory,
    credentials: Credentials,
}

impl Client {
    async fn read_unary<T: prost::Message + Clone + Send + 'static>(
        &self,
        value: T,
        path: &'static str,
    ) -> Result<bytes::Bytes, Error> {
        transport::read_with_retry(&self.credentials, value, |request| async move {
            self.grpc
                .clone()
                .unary(
                    request,
                    http::uri::PathAndQuery::from_static(path),
                    wire::RawResponseCodec::<T>(std::marker::PhantomData),
                )
                .await
        })
        .await
    }

    pub fn new(
        factory: &HttpClientFactory,
        endpoint: &str,
        credentials: Credentials,
    ) -> Result<Self, Error> {
        let endpoint = Url::parse(endpoint).map_err(|_| Error::InvalidEndpoint)?;
        let loopback = match endpoint.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            Some(url::Host::Domain(name)) => name == "localhost",
            None => false,
        };
        if (endpoint.scheme() != "https" && !(endpoint.scheme() == "http" && loopback))
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || endpoint.path() != "/"
        {
            return Err(Error::InvalidEndpoint);
        }
        let local_http = endpoint.scheme() == "http";
        if local_http
            && (factory.network_policy().is_managed()
                || factory
                    .network_policy()
                    .acquire_for_unsupported_sdk()
                    .is_err())
        {
            return Err(Error::InvalidEndpoint);
        }
        let http = HttpPool::new(factory, &endpoint)?;
        let origin = endpoint
            .as_str()
            .parse()
            .map_err(|_| Error::InvalidEndpoint)?;
        let mut model_catalog_url = endpoint;
        model_catalog_url.set_path("/v2/models");
        Ok(Self {
            grpc: Grpc::with_origin(http.transport(), origin)
                .max_decoding_message_size(MAX_MESSAGE_BYTES)
                .max_encoding_message_size(MAX_MESSAGE_BYTES),
            http,
            model_catalog_url,
            factory: factory.clone(),
            credentials,
        })
    }

    /// Recheck the bound account before delivering an already completed catalog read.
    pub fn model_catalog_is_current(&self) -> bool {
        self.factory
            .network_policy()
            .acquire(&self.model_catalog_url)
            .is_ok()
    }

    /// Whether the supplied account matches the credential pinned at connection time.
    pub fn matches_account(&self, account_id: &str) -> bool {
        self.credentials
            .headers
            .get(codex_http_client::CHATGPT_ACCOUNT_ID_HEADER)
            .is_some_and(|bound| bound == account_id)
    }

    /// Reads one account-scoped REST catalog page through the native client's transport.
    /// The app-server adapter decodes the response with its existing catalog schema.
    pub async fn list_models(
        &self,
        cursor: Option<&str>,
        limit: Option<u32>,
        include_hidden: Option<bool>,
    ) -> Result<Bytes, Error> {
        let mut url = self.model_catalog_url.clone();
        {
            let mut query = url.query_pairs_mut();
            if let Some(cursor) = cursor {
                query.append_pair("cursor", cursor);
            }
            if let Some(limit) = limit {
                query.append_pair("limit", &limit.to_string());
            }
            if let Some(include_hidden) = include_hidden {
                query.append_pair(
                    "includeHidden",
                    if include_hidden { "true" } else { "false" },
                );
            }
        }
        let mut response = self
            .http
            .current()
            .get(url)
            .headers(self.credentials.headers.clone())
            .timeout(MODEL_CATALOG_TIMEOUT)
            .send()
            .await
            .and_then(codex_http_client::HttpResponse::error_for_status)
            .map_err(|_| Error::ModelCatalogUnavailable)?;
        let mut body = BytesMut::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| Error::ModelCatalogUnavailable)?
        {
            if chunk.len() > MAX_MODEL_CATALOG_BYTES - body.len() {
                return Err(Error::ModelCatalogTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body.freeze())
    }

    /// With `wait: false`, success means admission only. Failures may leave work admitted.
    pub async fn resume(&self, request: &ResumeRequest) -> Result<(), Error> {
        let mut grpc = self.grpc.clone();
        let mut request = tonic::Request::new(request.clone());
        *request.metadata_mut() =
            tonic::metadata::MetadataMap::from_headers(self.credentials.headers.clone());
        // Bound the whole unary RPC, including its response body and trailers.
        tokio::time::timeout(
            REQUEST_TIMEOUT,
            grpc.unary(
                request,
                http::uri::PathAndQuery::from_static(
                    "/oaiproto.codex_app_server_backend.ThreadService/Resume",
                ),
                ProstCodec::<ResumeRequest, wire::EmptyResponse>::default(),
            ),
        )
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(Error::from)?;
        Ok(())
    }

    async fn read_thread_payload(&self, thread_id: &str) -> Result<Bytes, Error> {
        self.read_unary(
            wire::ThreadIdRequest {
                thread_id: thread_id.to_owned(),
            },
            "/oaiproto.codex_app_server_backend.ThreadService/ReadThread",
        )
        .await
    }

    /// Reads saved metadata, including for archived conversations, without attaching.
    pub async fn read_thread(&self, thread_id: &str) -> Result<ThreadSnapshot, Error> {
        let payload = self.read_thread_payload(thread_id).await?;
        Self::decode_thread_response(payload, thread_id)
    }

    /// Reads the saved name without opening or replacing an attachment.
    pub async fn read_thread_name(&self, thread_id: &str) -> Result<Option<String>, Error> {
        let payload = self.read_thread_payload(thread_id).await?;
        let thread = wire::ReadThreadResponse::decode(payload)
            .map_err(|_| Error::InvalidResponse)?
            .thread
            .filter(|thread| thread.id.as_deref() == Some(thread_id))
            .ok_or(Error::InvalidResponse)?;
        Ok(thread.name)
    }

    /// Saves a conversation name without opening an attachment.
    pub async fn set_thread_name(&self, thread_id: &str, name: &str) -> Result<(), MutationError> {
        if thread_id.trim().is_empty() || name.trim().is_empty() {
            return Err(MutationError::InvalidRequest);
        }
        let payload = self
            .mutate(
                wire::SetThreadNameRequest {
                    thread_id: thread_id.to_owned(),
                    name: name.to_owned(),
                },
                "/oaiproto.codex_app_server_backend.ThreadService/SetThreadName",
            )
            .await?;
        wire::EmptyResponse::decode(payload)
            .map_err(|_| MutationError::OutcomeUnknown(Error::InvalidResponse))?;
        Ok(())
    }

    /// Export saved Cloud history once. The caller must obtain explicit sharing consent.
    /// The returned Sentry event ID is distinct from the reported thread ID.
    pub async fn upload_feedback_with_history(
        &self,
        thread_id: &str,
        classification: &str,
        reason: Option<&str>,
    ) -> Result<String, MutationError> {
        if thread_id.trim().is_empty() {
            return Err(MutationError::InvalidRequest);
        }
        let payload = self
            .mutate(
                wire::UploadFeedbackRequest {
                    thread_id: thread_id.to_owned(),
                    classification: classification.to_owned(),
                    reason: reason.map(str::to_owned),
                    include_logs: true,
                    internal_safety_share_consent: "v1".to_owned(),
                },
                "/oaiproto.codex_app_server_backend.ThreadService/UploadFeedback",
            )
            .await?;
        let id = wire::UploadFeedbackResponse::decode(payload)
            .map_err(|_| MutationError::OutcomeUnknown(Error::InvalidResponse))?
            .sentry_event_id;
        if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(MutationError::OutcomeUnknown(Error::InvalidResponse));
        }
        Ok(id)
    }

    /// Archives a conversation using the current account, without opening an attachment.
    pub async fn archive_thread(&self, thread_id: &str) -> Result<(), MutationError> {
        if thread_id.trim().is_empty() {
            return Err(MutationError::InvalidRequest);
        }
        let payload = self
            .mutate(
                wire::ThreadIdRequest {
                    thread_id: thread_id.to_owned(),
                },
                "/oaiproto.codex_app_server_backend.ThreadService/ArchiveThread",
            )
            .await?;
        wire::EmptyResponse::decode(payload)
            .map_err(|_| MutationError::OutcomeUnknown(Error::InvalidResponse))?;
        Ok(())
    }

    /// Restores an archived conversation without resuming it.
    pub async fn unarchive_thread(&self, thread_id: &str) -> Result<ThreadSnapshot, MutationError> {
        if thread_id.trim().is_empty() {
            return Err(MutationError::InvalidRequest);
        }
        let payload = self
            .mutate(
                wire::ThreadIdRequest {
                    thread_id: thread_id.to_owned(),
                },
                "/oaiproto.codex_app_server_backend.ThreadService/UnarchiveThread",
            )
            .await?;
        Self::decode_thread_response(payload, thread_id).map_err(MutationError::OutcomeUnknown)
    }

    fn decode_thread_response(payload: Bytes, thread_id: &str) -> Result<ThreadSnapshot, Error> {
        let response =
            wire::ThreadSnapshotResponse::decode(payload).map_err(|_| Error::InvalidResponse)?;
        let thread = ThreadSnapshot::decode(response.thread.ok_or(Error::InvalidResponse)?)?;
        if thread.id != thread_id {
            return Err(Error::InvalidResponse);
        }
        Ok(thread)
    }

    /// Live events only, without history or automatic reconnect. The stream terminates
    /// on its first error. Setup is bounded; there is no idle or total stream deadline.
    pub async fn attach(
        &self,
        thread_id: &str,
    ) -> Result<BoxStream<'static, Result<Event, Error>>, Error> {
        let request = wire::ThreadIdRequest {
            thread_id: thread_id.to_owned(),
        };
        let mut stream =
            transport::read_with_retry(&self.credentials, request, |request| async move {
                let mut response = self
                    .grpc
                    .clone()
                    .server_streaming(
                        request,
                        http::uri::PathAndQuery::from_static(
                            "/oaiproto.codex_app_server_backend.ThreadService/Attach",
                        ),
                        ProstCodec::<wire::ThreadIdRequest, wire::AttachResponse>::default(),
                    )
                    .await?
                    .map(StreamExt::peekable);
                // Check for trailers already available at setup without waiting for
                // an idle thread or consuming its first event. Never retry after handoff.
                let _ = Pin::new(response.get_mut()).peek().now_or_never();
                Ok(response)
            })
            .await?;
        let thread_id = thread_id.to_owned();
        Ok(async_stream::try_stream! {
            while let Some(message) = stream.next().await {
                yield match message?.event.ok_or(Error::InvalidResponse)? {
                    wire::Payload::Notification(bytes) => {
                        match TranscriptEvent::decode(&thread_id, &bytes)? {
                            Some(event) => Event::Transcript(Box::new(event)),
                            None => Event::Notification(bytes),
                        }
                    },
                    wire::Payload::ServerRequest(bytes) => Event::ServerRequest(bytes),
                };
            }
        }
        .boxed())
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;
