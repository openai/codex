//! Owns score progress and classifier conversations for one policy and issuing model.
//! Concurrent classifications fork the latest compatible completed conversation.
//! Admission assigns order and reserves capacity atomically before async preparation.
//! Only newer completions replace history.
//! Permits bound preparation and sampling through full response completion.
//! Policy caches isolate history and generations while sharing admission and action progress.
//! Thread stop retires every retained policy backend.
//! A large fresh request can grow within a fixed allowance before the next soft reset.
//! Every request still passes hard admission before reuse.
//! Preparation exposes the complete input without starting model execution.
//! Each request owns its fork; failed or cancelled requests leave committed history intact.
//! Host-only instruction delivery metadata is committed with its completed input messages.
//! Expired classifications release their transport without committing partial history.
//! Execution preflight skips work superseded in both score and history before sampling starts.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::SystemTime;

use codex_context_fragments::RenderedFragment;
use codex_core::CodexThread;
use codex_core::config::Config;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionMetrics;
use codex_guardian_context::ContextProfile;
use codex_guardian_reviewer::ConversationState;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::CatalogModel;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::oneshot;
use tokio::sync::watch;

use super::authorization::ScoreAuthorization;
use super::request::PreparedRequest;
use super::sampler::ConversationSample;
use super::sampler::LunaSampler;
use super::sampler::LunaSamplerError;
use super::sampler::LunaSamplingRequest;
use super::sampler::RetainedHistory;
use super::sampler::SampledScore;
use super::score::GuardianV2ScoreProgress;
use super::score::PendingScore;
use super::transcript::CollectedTranscript;

const MAX_OUTSTANDING: usize = 16;

pub(super) struct ConversationBackend {
    revision: u64,
    model: Option<Arc<CatalogModel>>,
    pub(super) progress: Arc<GuardianV2ScoreProgress>,
    history: Arc<Mutex<Option<Arc<CompletedConversation>>>>,
    sampler: Arc<LunaSampler>,
    capacity: Arc<Mutex<Arc<Semaphore>>>,
    generation: Arc<()>,
    active: watch::Sender<bool>,
}

struct CompletedConversation {
    index: usize,
    key: ReuseKey,
    /// Reported usage of the first completed request anchors the growth allowance.
    fresh_tokens: Option<usize>,
    state: ConversationState<RetainedHistory>,
}

pub(super) struct Reservation {
    index: usize,
    history: Arc<Mutex<Option<Arc<CompletedConversation>>>>,
    sampler: Arc<LunaSampler>,
    _permit: OwnedSemaphorePermit,
    generation: Weak<()>,
    active: watch::Sender<bool>,
}

pub(super) struct ConversationRequest {
    pub(super) evidence: CollectedTranscript,
    pub(super) sampling: LunaSamplingRequest,
    pub(super) max_input_tokens: usize,
    pub(super) reset_token_limit: usize,
    pub(super) authorization: ScoreAuthorization,
    pub(super) thread: Arc<CodexThread>,
    pub(super) ready: oneshot::Sender<Result<SampledScore, LunaSamplerError>>,
    pub(super) metrics: Option<Arc<dyn ExtensionMetrics>>,
    pub(super) pending_score: PendingScore,
    pub(super) sampled_at: SystemTime,
}

/// Owns an admitted history fork and its permit until execution completes or it is dropped.
pub(super) struct PreparedConversation {
    reservation: Reservation,
    pub(super) request: PreparedRequest,
    sampling: LunaSamplingRequest,
    key: ReuseKey,
    fresh_tokens: Option<usize>,
    state: ConversationState<RetainedHistory>,
    thread: Arc<CodexThread>,
    ready: oneshot::Sender<Result<SampledScore, LunaSamplerError>>,
    metrics: Option<Arc<dyn ExtensionMetrics>>,
    pending_score: PendingScore,
    sampled_at: SystemTime,
}

#[derive(PartialEq)]
struct ReuseKey {
    authorization: ScoreAuthorization,
    // A catalog refresh can change which entries the cursor counts without changing the parent model.
    profile: ContextProfile,
    instructions: RenderedFragment,
    parent_compaction: Option<ResponseItem>,
}

impl ConversationBackend {
    pub(super) fn new(
        sampler: Arc<LunaSampler>,
        revision: u64,
        metrics: Option<Arc<dyn ExtensionMetrics>>,
    ) -> Self {
        Self {
            revision,
            model: None,
            progress: Arc::new(GuardianV2ScoreProgress::new(metrics, Arc::default())),
            history: Arc::default(),
            sampler,
            capacity: Arc::new(Mutex::new(Arc::new(Semaphore::new(MAX_OUTSTANDING)))),
            generation: Arc::new(()),
            active: watch::Sender::new(/*init*/ true),
        }
    }

    pub(super) fn install(thread: &ExtensionData, backend: Self) {
        Self::retire(thread);
        thread.insert(Mutex::new(Arc::new(backend)));
    }

    fn retire(thread: &ExtensionData) -> Option<watch::Sender<bool>> {
        let owner = thread.remove::<Mutex<Arc<Self>>>()?;
        let active = owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .clone();
        active.send_replace(/*value*/ false);
        Some(active)
    }

    pub(super) async fn stop(thread: &ExtensionData) {
        if let Some(active) = Self::retire(thread) {
            // Each classifier keeps a receiver through its final usage write.
            active.closed().await;
        }
    }

    pub(super) fn is_current_for_thread(&self, thread: &ExtensionData) -> bool {
        thread.get::<Mutex<Arc<Self>>>().is_some_and(|owner| {
            let current = owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::ptr::eq(self, current.as_ref())
        })
    }

    // The outer Arc identifies a selection. The catalog can reuse the inner ModelInfo
    // when A is selected again after B, but its old scores must stay retired.
    fn matches(&self, revision: u64, model: &Arc<CatalogModel>) -> bool {
        self.revision == revision
            && self
                .model
                .as_ref()
                .is_some_and(|selected| Arc::ptr_eq(selected, model))
            && self.is_active()
    }

    /// A review can only read a matching cache, never create or replace one.
    pub(super) fn for_review(
        input: &codex_extension_api::ApprovalDecisionInput<'_>,
    ) -> Option<Arc<Self>> {
        if !input.thread_store.is_current(&input.sampling_model) {
            return None;
        }
        let revision = input.turn_store.get::<Config>()?.guardian_policy_revision;
        let owner = input.thread_store.get::<Mutex<Arc<Self>>>()?;
        let latest = owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let backend = if revision < latest.revision {
            input.turn_store.get::<Self>()?
        } else {
            Arc::clone(&latest)
        };
        backend
            .matches(revision, &input.sampling_model)
            .then_some(backend)
    }

    pub(super) fn for_action(
        thread: &ExtensionData,
        turn: &ExtensionData,
        model: &Arc<CatalogModel>,
    ) -> Option<Arc<Self>> {
        let revision = turn.get::<Config>()?.guardian_policy_revision;
        let owner = thread.get::<Mutex<Arc<Self>>>()?;
        let mut latest = owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !latest.is_active() {
            return None;
        }
        // A yielded cell can start a tool after a newer selection has begun scoring.
        // It still shares action accounting, but cannot install the thread's cache.
        let selected = thread.is_current(model);
        let current = selected && revision >= latest.revision;
        if !current
            && let Some(retained) = turn.get::<Self>().filter(|b| b.matches(revision, model))
        {
            return Some(retained);
        }
        let backend = if latest.matches(revision, model) {
            Arc::clone(&latest)
        } else {
            let backend = Arc::new(latest.for_selection(revision, Some(Arc::clone(model))));
            if current {
                *latest = Arc::clone(&backend);
            }
            backend
        };
        // A delayed tool must preserve the selected model's cache on an older turn.
        // The first tool still attaches the shared action state for cleanup.
        if selected || turn.get::<Self>().is_none() {
            turn.insert_arc(Arc::clone(&backend));
        }
        Some(backend)
    }

    /// Starts fresh score and history state while preserving the thread's admission limit.
    pub(super) fn for_selection(&self, revision: u64, model: Option<Arc<CatalogModel>>) -> Self {
        Self {
            revision,
            model,
            progress: Arc::new(GuardianV2ScoreProgress::new(
                self.progress.metrics.clone(),
                Arc::clone(&self.progress.actions),
            )),
            history: Arc::default(),
            sampler: Arc::clone(&self.sampler),
            capacity: Arc::clone(&self.capacity),
            generation: Arc::new(()),
            active: self.active.clone(),
        }
    }

    pub(super) fn is_active(&self) -> bool {
        *self.active.borrow()
    }

    pub(super) fn reserve(
        &self,
        observe: impl FnOnce() -> usize,
    ) -> (usize, Result<Reservation, LunaSamplerError>) {
        // Keep observation order and admission atomic, including when only one slot remains.
        let capacity = self
            .capacity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let index = observe();
        let reservation = (|| {
            let permit = Arc::clone(&capacity)
                .try_acquire_owned()
                .map_err(|_| LunaSamplerError::QueueFull)?;
            Ok(Reservation {
                index,
                history: Arc::clone(&self.history),
                sampler: Arc::clone(&self.sampler),
                _permit: permit,
                generation: Arc::downgrade(&self.generation),
                active: self.active.clone(),
            })
        })();
        (index, reservation)
    }
}

impl Reservation {
    async fn validate_authorization(
        &self,
        authorization: &ScoreAuthorization,
        thread: &CodexThread,
        pending: &PendingScore,
    ) -> Result<(), LunaSamplerError> {
        let active = || *self.active.borrow() && self.generation.strong_count() > 0;
        if !active() {
            return Err(LunaSamplerError::Superseded);
        }
        let current = authorization.is_current(thread).await;
        if !active() || pending.is_expired() {
            return Err(LunaSamplerError::Superseded);
        }
        match current {
            Ok(true) => Ok(()),
            Ok(false) => Err(LunaSamplerError::Superseded),
            Err(_) => Err(LunaSamplerError::RootEvidenceUnavailable),
        }
    }

    pub(super) async fn prepare(
        self,
        mut request: ConversationRequest,
    ) -> Option<PreparedConversation> {
        request.sampling.pending_score = Some(request.pending_score.clone());
        if let Err(error) = self
            .validate_authorization(
                &request.authorization,
                &request.thread,
                &request.pending_score,
            )
            .await
        {
            let _ = request.ready.send(Err(error));
            return None;
        }
        let key = ReuseKey {
            authorization: request.authorization,
            profile: request.evidence.profile.clone(),
            instructions: request.sampling.instructions.clone(),
            parent_compaction: request.sampling.parent_compaction.clone(),
        };
        let previous = self
            .history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let previous = previous
            // Delayed preparation must never import a later action's evidence.
            .filter(|previous| previous.index < self.index && previous.key == key);
        let fresh_tokens = previous.as_ref().and_then(|previous| previous.fresh_tokens);
        let mut state = previous
            .and_then(|previous| previous.state.snapshot().cloned())
            .map(ConversationState::from)
            .unwrap_or_default();
        let snapshot = state.snapshot();
        let had_history = snapshot.is_some();
        let reported_prefix = snapshot.and_then(|snapshot| snapshot.history().reported_tokens);
        let review_request = request
            .sampling
            .prepare_retained(&request.evidence, &mut state, request.max_input_tokens)
            .filter(|review_request| {
                review_request.fits_reset_limit(
                    request.reset_token_limit,
                    reported_prefix,
                    fresh_tokens,
                )
            })
            .or_else(|| {
                if !had_history {
                    return None;
                }
                state = ConversationState::default();
                request.sampling.prepare_retained(
                    &request.evidence,
                    &mut state,
                    request.max_input_tokens,
                )
            });
        let Some(review_request) = review_request else {
            let _ = request.ready.send(Err(LunaSamplerError::InputTooLarge));
            return None;
        };
        super::metrics::record_section_costs(
            request.metrics.as_deref(),
            review_request.section_costs.iter().copied(),
        );
        super::metrics::record_request_tokens(
            request.metrics.as_deref(),
            review_request.existing_context_tokens,
            review_request.input_tokens,
        );
        Some(PreparedConversation {
            reservation: self,
            request: review_request,
            sampling: request.sampling,
            key,
            fresh_tokens,
            state,
            thread: request.thread,
            ready: request.ready,
            metrics: request.metrics,
            pending_score: request.pending_score,
            sampled_at: request.sampled_at,
        })
    }
}

impl PreparedConversation {
    /// Publishes the first score, then drains and commits only valid completed history.
    pub(super) async fn run(mut self) {
        let mut active = self.reservation.active.subscribe();
        // A caller can retain prepared input while authorization or admission expires.
        let authorization = self
            .reservation
            .validate_authorization(&self.key.authorization, &self.thread, &self.pending_score)
            .await;
        let history_superseded = self
            .reservation
            .history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|history| history.index > self.reservation.index);
        // Keep requests that can still contribute either a score or retained history.
        if history_superseded
            && self
                .pending_score
                .progress
                .inspect(/*call_id*/ None)
                .sampled_at
                .is_some_and(|sampled_at| sampled_at > self.sampled_at)
        {
            let _ = self.ready.send(Err(LunaSamplerError::Superseded));
            return;
        }
        if let Err(error) = authorization {
            let _ = self.ready.send(Err(error));
            return;
        }
        let cursor = self.request.cursor;
        let pending_truncations = std::mem::take(&mut self.request.truncations);
        self.sampling.usage = Some(Arc::new(super::sampler::ClassifierUsage {
            thread: Arc::clone(&self.thread),
            parent_turn_id: self.sampling.parent_turn_id.clone(),
            _active: active.clone(),
        }));
        let sample = ConversationSample {
            input: self.request,
            sampling: self.sampling,
        };
        let history = tokio::select! {
            biased;
            _ = active.changed() => None,
            () = self.pending_score.expired() => None,
            history = self.reservation.sampler.sample_retained(sample, self.ready) => history,
        };
        drop(active);
        if let Some(history) = history
            && let Ok(true) = self.key.authorization.is_current(&self.thread).await
            && *self.reservation.active.borrow()
            && self.reservation.generation.strong_count() > 0
        {
            let mut truncations = super::truncation::ClassificationTruncations::default();
            truncations.extend(pending_truncations);
            truncations.emit(self.metrics.as_deref());
            let fresh_tokens = if self.state.completed_review_count() == 0 {
                history.reported_tokens
            } else {
                self.fresh_tokens
            };
            self.state.complete_review(cursor);
            self.state.commit_snapshot(history);
            let mut latest = self
                .reservation
                .history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if latest
                .as_ref()
                .is_none_or(|previous| previous.index < self.reservation.index)
            {
                *latest = Some(Arc::new(CompletedConversation {
                    index: self.reservation.index,
                    key: self.key,
                    fresh_tokens,
                    state: self.state,
                }));
            }
        }
        // The permit is released only after completion and commit, not after the early score.
        drop(self.reservation._permit);
    }
}

#[cfg(test)]
#[path = "conversation_admission_tests.rs"]
mod admission_tests;
