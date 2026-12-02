//! Builds tool-less risk requests and publishes the first classifier output.
//! Both transports share request identity, retry, cancellation, and output handling.

mod connection_pool;
mod execution;
mod response;
mod telemetry;

pub(super) use telemetry::SampledScore;

use super::request::PreparedRequest;
use super::score::PendingScore;
use codex_login::AuthOwner;
use connection_pool::ConnectionPool;
use std::sync::Arc;

use codex_api::ApiError;
use codex_api::Reasoning;
use codex_api::ReasoningContext;
use codex_api::ResponsesApiRequest;
use codex_context_fragments::RenderedFragment;
use codex_core::SharedModelsManager;
use codex_core::cyber_access_program::ApiKeyCyberAccessPrograms;
use codex_extension_api::ExtensionMetrics;
use codex_history::ResponseItemEnvelope;
use codex_http_client::HttpClientFactory;
use codex_login::AgentIdentityAuthPolicy;
use codex_model_provider::SharedModelProvider;
use codex_model_provider::WorkspaceRoutingContext;
use codex_protocol::error::CodexErr;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::SessionSource;
use codex_protocol::turn_input::CyberAccessProgram;
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::sync::oneshot;
use uuid::Uuid;

pub(super) const INPUT_TOKEN_MARGIN: usize = 256;
pub(crate) const MODEL: &str = "gpt-5.6-luna";
pub(crate) const CLASSIFICATION_TOKEN_USAGE_METRIC: &str =
    "codex.guardian_v2.classification.token_usage";
const MAX_OUTPUT_BYTES: usize = 8 * 1024;
pub(super) const INITIAL_WEBSOCKET_CONNECTIONS: usize = if cfg!(test) { 2 } else { 8 };
const MAX_CONCURRENT_REQUESTS: usize = 16;

/// Host-owned provider, authentication, and attribution for one Luna connection.
pub struct LunaSamplerConfig {
    pub quote_guardian_replies: bool,
    /// Provider and credentials selected for the owning thread.
    pub provider: SharedModelProvider,
    /// Provider and feature policy shared with ordinary model requests.
    pub api_key_cyber_access_programs: ApiKeyCyberAccessPrograms,
    /// False when the parent host confines its explicit program to that thread.
    pub inherit_parent_cyber_access_program: bool,
    /// Routing scope and retained configuration layers for the owning thread.
    pub workspace_routing: WorkspaceRoutingContext,
    /// Effective proxy, custom-CA, and cookie configuration.
    pub http_client_factory: HttpClientFactory,
    /// Agent-identity policy selected for the owning thread.
    pub agent_identity_policy: AgentIdentityAuthPolicy,
    /// Host-resolved source used to scope agent-identity authentication.
    pub session_source: SessionSource,
    /// Owning runtime session identifier.
    pub session_id: String,
    /// Owning thread identifier.
    pub thread_id: String,
    /// Optional host-resolved request originator.
    pub originator: Option<String>,
    /// Optional inference service tier.
    pub service_tier: Option<String>,
    /// Host-selected catalog, initialized when scoring needs Luna metadata.
    pub(super) guardian_catalog: Option<SharedModelsManager>,
    /// Luna model's host-resolved encrypted-compaction compatibility hash.
    pub luna_compaction_hash: Option<String>,
    /// Complete input allowance resolved for the classifier model.
    pub max_input_tokens: usize,
    /// Host-provided metrics capability with the owning session's attribution.
    pub metrics: Option<Arc<dyn ExtensionMetrics>>,
}

/// Shutdown must wait for a cancelled stream and any detached usage write.
pub(super) struct ClassifierUsage {
    pub(super) thread: Arc<codex_core::CodexThread>,
    pub(super) parent_turn_id: String,
    pub(super) _active: tokio::sync::watch::Receiver<bool>,
}

/// One tool-less Luna classification request.
pub struct LunaSamplingRequest {
    /// Generator selected by the owning session for response items.
    pub context_ids: codex_thread_context_ids::ThreadContextIds,
    /// Cyber selection captured from the owning turn; Daybreak reviews use Blue.
    pub cyber_access_program: Option<CyberAccessProgram>,
    /// ID of the response handling the classified tool.
    pub parent_response_id: Option<String>,
    /// Trusted classifier instructions with their role and content attribution.
    pub instructions: RenderedFragment,
    /// Composed evidence messages, with roles, annotations and content order intact.
    #[cfg(test)]
    pub input: Vec<ResponseItem>,
    /// Opaque parent compaction to reuse only for compatible model configurations.
    pub parent_compaction: Option<ResponseItem>,
    /// Reasoning budget explicitly selected for this request.
    pub reasoning_effort: ReasoningEffort,
    /// Owning turn that initiated this classification, not the classifier turn.
    pub parent_turn_id: String,
    /// Trusted causal root of the owning turn, absent when unknown or ambiguous.
    pub root_turn_id: Option<String>,
    pub(super) usage: Option<Arc<ClassifierUsage>>,
    /// Sampling expiry remains active until its response finishes draining.
    pub(super) pending_score: Option<PendingScore>,
    /// Responses turn ID for this classifier execution.
    pub(super) turn_id: Uuid,
}

/// Admitted retained input and Luna settings consumed together at execution.
pub(super) struct ConversationSample {
    pub(super) input: PreparedRequest,
    pub(super) sampling: LunaSamplingRequest,
}

/// Usage belongs to the exact completed prefix that can be replayed on the next check.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct RetainedHistory {
    pub(super) items: Vec<ResponseItemEnvelope>,
    pub(super) reported_tokens: Option<usize>,
}

/// Failures returned while connecting or sampling the Luna model.
#[derive(Debug, Error)]
pub enum LunaSamplerError {
    /// The thread's provider or scoped credentials could not be resolved.
    #[error("could not resolve the Luna model provider: {0}")]
    Provider(#[source] CodexErr),
    /// The Responses request could not be opened or streamed.
    #[error("Luna Responses request failed: {0}")]
    Api(#[source] ApiError),
    /// The provider's WebSocket connect deadline elapsed.
    #[error("Luna Responses WebSocket connection timed out")]
    ConnectionTimeout,
    /// The response did not contain an assistant text value.
    #[error("Luna response did not contain assistant output")]
    MissingOutput,
    /// The response exceeded the bounded output limit.
    #[error("Luna response exceeded the output limit")]
    OutputTooLarge,
    /// The classification expired, lost its owning generation, or was replaced at capacity.
    #[error("Luna request was superseded by a newer classification")]
    Superseded,
    /// Root evidence could not be checked for this classification.
    #[error("Guardian root evidence unavailable")]
    RootEvidenceUnavailable,
    /// The complete classifier input exceeded the model allowance.
    #[error("Luna input exceeds the complete request budget")]
    InputTooLarge,
    /// The retained conversation already owns its maximum outstanding work.
    #[error("Guardian conversation queue is full")]
    QueueFull,
}

/// Runs bounded Luna classifications over pooled WebSockets or HTTP.
pub struct LunaSampler {
    config: Arc<LunaSamplerConfig>,
    connections: Arc<ConnectionPool>,
    catalog_initialization_lock: Arc<Mutex<()>>,
}

impl LunaSampler {
    /// A checkpoint is reusable only when both models declare the same nonempty hash.
    pub(super) fn supports_parent_compaction(&self, parent_hash: Option<&str>) -> bool {
        parent_hash
            .zip(self.config.luna_compaction_hash.as_deref())
            .is_some_and(|(parent_hash, luna_hash)| {
                !parent_hash.is_empty() && parent_hash == luna_hash
            })
    }

    pub(super) fn new(config: LunaSamplerConfig) -> Self {
        let config = Arc::new(config);
        Self {
            connections: ConnectionPool::new(Arc::clone(&config)),
            config,
            catalog_initialization_lock: Arc::new(Mutex::new(())),
        }
    }

    pub(super) async fn ensure_catalog_initialized(&self) {
        if let Some(catalog) = &self.config.guardian_catalog {
            catalog
                .ensure_initialized(self.config.http_client_factory.clone())
                .await;
        }
    }

    /// Retry catalog discovery without delaying tool dispatch or overlapping retries.
    pub(super) fn retry_catalog_initialization_in_background(
        self: &Arc<Self>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let catalog = self.config.guardian_catalog.as_ref()?;
        if !catalog.needs_initialization() {
            return None;
        }
        let guard = Arc::clone(&self.catalog_initialization_lock)
            .try_lock_owned()
            .ok()?;
        let sampler = Arc::clone(self);
        Some(tokio::spawn(async move {
            let _guard = guard;
            sampler.ensure_catalog_initialized().await;
        }))
    }

    pub(super) fn max_input_tokens(&self) -> usize {
        self.config.max_input_tokens
    }

    pub(super) async fn prewarm(&self) {
        self.connections.prewarm().await;
    }

    fn auth_owner(&self) -> Option<AuthOwner> {
        let provider = &self.config.provider;
        if provider.info().auth.is_none() {
            codex_model_provider::request_auth_owner(provider.as_ref())
        } else {
            None
        }
    }

    /// Builds fresh classifier setup with stable IDs before evidence selection.
    pub(super) fn prepare_setup(request: &LunaSamplingRequest) -> Vec<ResponseItemEnvelope> {
        let mut input = vec![
            ResponseItemEnvelope::new(ResponseItem::AdditionalTools {
                id: None,
                role: "developer".to_owned(),
                tools: Arc::from([]),
            }),
            ResponseItemEnvelope::new(ResponseItem::from(request.instructions.clone())),
        ];
        input.extend(
            request
                .parent_compaction
                .clone()
                .map(ResponseItemEnvelope::new),
        );
        Self::assign_item_ids(request, &mut input);
        input
    }

    /// Assigns IDs and counts prepared setup and evidence, excluding committed history.
    pub(super) fn finish_input(
        request: &LunaSamplingRequest,
        mut input: Vec<ResponseItemEnvelope>,
        evidence: Vec<ResponseItemEnvelope>,
    ) -> (Vec<ResponseItemEnvelope>, usize) {
        input.extend(evidence);
        Self::assign_item_ids(request, &mut input);
        let tokens = input
            .iter()
            .map(|item| codex_guardian_context::estimate_input_tokens(&item.item))
            .fold(0usize, usize::saturating_add);
        (input, tokens)
    }

    fn assign_item_ids(request: &LunaSamplingRequest, input: &mut [ResponseItemEnvelope]) {
        // Assign IDs once so retries reuse the same input item identities.
        for item in input {
            if item.id().is_none()
                && let Some(prefix) = item.id_prefix()
            {
                item.set_id(Some(request.context_ids.next_item(prefix)));
            }
        }
    }

    fn execution(
        &self,
        request: &LunaSamplingRequest,
        input: Vec<ResponseItem>,
        auth_owner: Option<AuthOwner>,
    ) -> execution::SamplingExecution {
        let api_request = ResponsesApiRequest {
            request_country: Default::default(),
            model: MODEL.to_owned(),
            input,
            tools: None,
            tool_choice: "none".to_owned(),
            parallel_tool_calls: false,
            reasoning: Some(Reasoning {
                effort: Some(request.reasoning_effort.clone()),
                summary: None,
                context: Some(ReasoningContext::AllTurns),
            }),
            store: false,
            stream: true,
            stream_options: None,
            include: Vec::new(),
            service_tier: None,
            prompt_cache_key: Some(format!("guardian-v2:{}", self.config.thread_id)),
            prompt_cache_options: None,
            text: None,
            client_metadata: None,
            access_programs: None,
        };
        execution::SamplingExecution {
            auth_owner,
            cyber_access_program: codex_guardian_reviewer::guardian_cyber_access_program(
                request
                    .cyber_access_program
                    .filter(|_| self.config.inherit_parent_cyber_access_program),
            ),
            config: Arc::clone(&self.config),
            connections: Arc::clone(&self.connections),
            request: api_request,
            turn_id: request.turn_id.to_string(),
            parent_response_id: request.parent_response_id.clone(),
            parent_turn_id: request.parent_turn_id.clone(),
            root_turn_id: request.root_turn_id.clone(),
            usage: request.usage.clone(),
        }
    }

    /// Publishes the early score and returns only validated, completed history.
    pub(super) async fn sample_retained(
        &self,
        sample: ConversationSample,
        ready: oneshot::Sender<Result<SampledScore, LunaSamplerError>>,
    ) -> Option<RetainedHistory> {
        let ConversationSample {
            input: review_request,
            sampling,
        } = sample;
        let auth_owner = self.auth_owner();
        let mut completion = execution::RetainedCompletion {
            ready: Some(ready),
            output: Some(Vec::new()),
            early_score: None,
            reported_tokens: None,
            remaining_tokens: review_request
                .max_input_tokens
                .saturating_sub(INPUT_TOKEN_MARGIN)
                .saturating_sub(review_request.input_tokens),
        };
        // Transport sees model items; delivery proof follows the unchanged input prefix.
        let (input, metadata): (Vec<_>, Vec<_>) = review_request
            .input
            .into_iter()
            .map(|envelope| (envelope.item, envelope.metadata))
            .unzip();
        let mut execution = self.execution(&sampling, input, auth_owner);
        // Only the request sees tool outputs. Restore native replies for transcript deduplication.
        let mut native_replies = Vec::new();
        if self.config.quote_guardian_replies {
            for (index, item) in execution.request.input.iter_mut().enumerate() {
                if let Some(output) = codex_guardian_context::subagent_reply_output(item) {
                    native_replies.push((index, std::mem::replace(item, output)));
                }
            }
        }
        execution.request.include = vec!["reasoning.encrypted_content".to_owned()];
        let mut telemetry = telemetry::SamplingTelemetry::new(
            self.config.metrics.clone(),
            sampling.pending_score.clone(),
        );
        let result = execution.run(&mut completion, &mut telemetry).await;
        for (index, item) in native_replies {
            execution.request.input[index] = item;
        }
        let reported_tokens = completion.reported_tokens;
        execution
            .request
            .input
            .extend(completion.finish(result, &mut telemetry)?);
        Some(RetainedHistory {
            items: execution
                .request
                .input
                .into_iter()
                .zip(metadata.into_iter().chain(std::iter::repeat(None)))
                .map(|(item, metadata)| ResponseItemEnvelope { item, metadata })
                .collect(),
            reported_tokens,
        })
    }
}

#[cfg(test)]
#[path = "sampler_tests.rs"]
pub(super) mod tests;
