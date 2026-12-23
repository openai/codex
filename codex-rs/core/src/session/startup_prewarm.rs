//! Background model warmup shared by startup and idle-thread resume.
//! One scheduled task owns the prepared client session until the next regular
//! turn consumes it. The turn can skip a speculative request until the worker
//! commits to it. After that the turn awaits the same session and its continuation.
//! Shutdown and turn cancellation use the same handoff.
//! Scheduling captures the client session and its WebSocket generation. The
//! worker captures warmup settings when it constructs its turn.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;
use tracing::Span;
use tracing::info;
use tracing::info_span;
use tracing::instrument;
use tracing::warn;

use crate::client::ModelClientSession;
use crate::responses_metadata::CodexResponsesRequestKind;
use crate::session::INITIAL_SUBMIT_ID;
use crate::session::RequestEffortUsage;
use crate::session::session::Session;
use crate::session::turn::build_prompt;
use crate::state::SessionState;
use codex_features::Feature;
use codex_otel::STARTUP_PREWARM_AGE_AT_FIRST_TURN_METRIC;
use codex_otel::STARTUP_PREWARM_DURATION_METRIC;
use codex_otel::SessionTelemetry;
use codex_otel::SpanLink;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use futures::FutureExt;

#[derive(Debug)]
pub(crate) enum PrewarmInput {
    Base,
    History,
    Restoring(tokio::sync::oneshot::Receiver<crate::context_manager::ContextManager>),
}

impl PrewarmInput {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::History => "history",
            Self::Restoring(_) => "restored_history",
        }
    }

    async fn take_restored_history(
        &mut self,
    ) -> CodexResult<Option<crate::context_manager::ContextManager>> {
        let Self::Restoring(history) = self else {
            return Ok(None);
        };
        let snapshot = history.await.map_err(|_| {
            CodexErr::Fatal("thread initialization ended before history was restored".into())
        })?;
        *self = Self::Base;
        Ok(Some(snapshot))
    }
}

/// Whether the session was eligible to prepare while idle.
pub(crate) enum PrewarmEligibility {
    Eligible,
    Ineligible,
}

/// State observed when the regular turn claims the startup prewarm.
enum PrewarmState {
    BeforeWarmup,
    InFlight,
    Finished,
}

impl PrewarmState {
    fn as_str(&self) -> &'static str {
        match self {
            Self::BeforeWarmup => "before_warmup",
            Self::InFlight => "in_flight",
            Self::Finished => "finished",
        }
    }
}

#[derive(Default)]
pub(crate) struct WarmupClaim {
    // The first swap decides whether to send a speculative request. No data is
    // published by the flag. The notification wakes the sole capture waiter.
    claimed: AtomicBool,
    consumer: Notify,
}

pub(crate) struct SessionStartupPrewarmHandle {
    task: AbortOnDropHandle<CodexResult<ModelClientSession>>,
    warmup_claim: Arc<WarmupClaim>,
    started_at: Instant,
    timeout: Duration,
    producer_span_link: Option<SpanLink>,
}

pub(crate) enum SessionStartupPrewarmResolution {
    Cancelled,
    Ready(Box<ModelClientSession>),
    Unavailable {
        status: &'static str,
        prewarm_duration: Option<Duration>,
    },
}

impl SessionStartupPrewarmHandle {
    pub(crate) fn new(
        task: JoinHandle<CodexResult<ModelClientSession>>,
        warmup_claim: Arc<WarmupClaim>,
        started_at: Instant,
        timeout: Duration,
        producer_span_link: Option<SpanLink>,
    ) -> Self {
        Self {
            task: AbortOnDropHandle::new(task),
            warmup_claim,
            started_at,
            timeout,
            producer_span_link,
        }
    }

    pub(crate) async fn abort(self) {
        self.task.abort();
        let _ = self.task.await;
    }

    #[instrument(name = "startup_prewarm.resolve", level = "info", skip_all)]
    async fn resolve(
        self,
        session_telemetry: &SessionTelemetry,
        cancellation_token: &CancellationToken,
    ) -> SessionStartupPrewarmResolution {
        let resolve_started_at = Instant::now();
        let Self {
            mut task,
            warmup_claim,
            started_at,
            timeout,
            producer_span_link,
        } = self;
        let state = if task.is_finished() {
            PrewarmState::Finished
        } else if warmup_claim.claimed.swap(true, Ordering::Relaxed) {
            PrewarmState::InFlight
        } else {
            warmup_claim.consumer.notify_one();
            PrewarmState::BeforeWarmup
        };
        let age_at_first_turn = started_at.elapsed();
        tracing::debug!(
            name: "codex.startup_prewarm.claimed",
            state = state.as_str(),
            "regular turn claimed the startup prewarm"
        );
        session_telemetry.counter(
            "codex.startup_prewarm.consume",
            /*inc*/ 1,
            &[("state", state.as_str())],
        );
        let remaining = timeout.saturating_sub(age_at_first_turn);
        if let Some(producer_span_link) = producer_span_link {
            producer_span_link.add_to(&Span::current());
        }

        let resolution = if matches!(state, PrewarmState::Finished) {
            Self::resolution_from_join_result(task.await, started_at)
        } else {
            match tokio::select! {
                _ = cancellation_token.cancelled() => None,
                result = tokio::time::timeout(remaining, &mut task) => Some(result),
            } {
                Some(Ok(result)) => Self::resolution_from_join_result(result, started_at),
                Some(Err(_elapsed)) => {
                    task.abort();
                    info!("startup websocket prewarm timed out before the first turn could use it");
                    SessionStartupPrewarmResolution::Unavailable {
                        status: "timed_out",
                        prewarm_duration: Some(started_at.elapsed()),
                    }
                }
                None => {
                    task.abort();
                    SessionStartupPrewarmResolution::Cancelled
                }
            }
        };
        let wait = resolve_started_at.elapsed();
        let (status, age_status, prewarm_duration) = match &resolution {
            SessionStartupPrewarmResolution::Cancelled => {
                ("cancelled", "cancelled", Some(started_at.elapsed()))
            }
            SessionStartupPrewarmResolution::Ready(_) => ("ready", "consumed", None),
            SessionStartupPrewarmResolution::Unavailable {
                status,
                prewarm_duration,
            } => (*status, *status, *prewarm_duration),
        };
        session_telemetry.record_startup_phase("startup_prewarm_resolve", wait, Some(status));
        session_telemetry.record_duration(
            "codex.startup_prewarm.wait_ms",
            wait,
            &[("state", state.as_str()), ("status", status)],
        );
        session_telemetry.record_duration(
            STARTUP_PREWARM_AGE_AT_FIRST_TURN_METRIC,
            age_at_first_turn,
            &[("status", age_status)],
        );
        if let Some(duration) = prewarm_duration {
            session_telemetry.record_duration(
                STARTUP_PREWARM_DURATION_METRIC,
                duration,
                &[("status", status)],
            );
        }
        resolution
    }

    fn resolution_from_join_result(
        result: std::result::Result<CodexResult<ModelClientSession>, tokio::task::JoinError>,
        started_at: Instant,
    ) -> SessionStartupPrewarmResolution {
        match result {
            // A separate /compact can invalidate startup before the first regular turn.
            // Discard its routing token here. An active turn keeps its token across retries.
            Ok(Ok(session)) if !session.is_websocket_generation_active() => {
                SessionStartupPrewarmResolution::Unavailable {
                    status: "stale",
                    prewarm_duration: None,
                }
            }
            Ok(Ok(prewarmed_session)) => {
                SessionStartupPrewarmResolution::Ready(Box::new(prewarmed_session))
            }
            Ok(Err(err)) => {
                warn!("startup websocket prewarm setup failed: {err:#}");
                SessionStartupPrewarmResolution::Unavailable {
                    status: "failed",
                    prewarm_duration: None,
                }
            }
            Err(err) => {
                warn!("startup websocket prewarm setup join failed: {err}");
                SessionStartupPrewarmResolution::Unavailable {
                    status: "join_failed",
                    prewarm_duration: Some(started_at.elapsed()),
                }
            }
        }
    }
}

impl Session {
    pub(crate) async fn schedule_startup_prewarm(
        self: &Arc<Self>,
        input: PrewarmInput,
    ) -> PrewarmEligibility {
        let websocket_connect_timeout = self.provider().await.websocket_connect_timeout();
        let mut state = self.state.lock().await;
        // Publish the warmup before another turn can be admitted. No network work
        // or awaits occur while these guards are held.
        let Ok(active_turn) = self.active_turn.try_lock() else {
            return PrewarmEligibility::Ineligible;
        };
        if active_turn.is_some() || self.shutting_down.is_cancelled() {
            return PrewarmEligibility::Ineligible;
        }
        self.schedule_model_startup_prewarm(&mut state, input, websocket_connect_timeout);
        PrewarmEligibility::Eligible
    }

    fn schedule_model_startup_prewarm(
        self: &Arc<Self>,
        state: &mut SessionState,
        input: PrewarmInput,
        websocket_connect_timeout: Duration,
    ) {
        if let Some(prewarm) = state.startup_prewarm.as_mut() {
            let Some(completed) = (&mut prewarm.task).now_or_never() else {
                return;
            };
            // Return a completed warmup's client to the existing cache before
            // rechecking its socket: it may have closed since the last resume.
            drop(completed);
            state.startup_prewarm = None;
        }

        if self.features().enabled(Feature::CodeModePrewarm)
            && self.services.code_mode_service.is_available()
        {
            let session = Arc::clone(self);
            tokio::spawn(async move {
                if session.services.code_mode_service.session().await.is_err() {
                    warn!("code-mode host startup prewarm failed");
                }
            });
        }

        if !self.services.model_client.responses_websocket_enabled() {
            // Without websocket prewarm, resolve auth once so Agent Identity bootstrap can
            // register or engage this session's bearer fallback before the first user request.
            let model_client = self.services.model_client.clone();
            tokio::spawn(async move {
                if let Err(err) = model_client.prewarm_auth().await {
                    warn!("startup auth prewarm failed: {err:#}");
                }
            });
            return;
        }

        let session_telemetry = self.services.session_telemetry.clone();
        let started_at = Instant::now();
        let startup_prewarm_session = Arc::clone(self);
        let client_session = self.services.model_client.new_session();
        let input_label = input.as_str();
        let prewarm_span = info_span!(
            "startup_prewarm",
            otel.name = "startup_prewarm",
            thread.id = %self.thread_id(),
            prewarm.input = input_label,
        );
        // Capture before or_current() can substitute the startup request span.
        let producer_span_link = SpanLink::capture(&prewarm_span);
        let warmup_claim = Arc::new(WarmupClaim::default());
        let worker_claim = Arc::clone(&warmup_claim);
        let startup_prewarm = tokio::spawn(
            async move {
                let result = schedule_startup_prewarm_inner(
                    startup_prewarm_session,
                    client_session,
                    input,
                    &worker_claim,
                )
                .await;
                let status = if result.is_ok() { "ready" } else { "failed" };
                session_telemetry.record_startup_phase(
                    "startup_prewarm_total",
                    started_at.elapsed(),
                    Some(status),
                );
                session_telemetry.record_duration(
                    STARTUP_PREWARM_DURATION_METRIC,
                    started_at.elapsed(),
                    &[("status", status), ("input", input_label)],
                );
                result
            }
            .instrument(prewarm_span.or_current()),
        );
        state.set_session_startup_prewarm(SessionStartupPrewarmHandle::new(
            startup_prewarm,
            warmup_claim,
            started_at,
            websocket_connect_timeout,
            producer_span_link,
        ));
    }

    #[tracing::instrument(level = "trace", skip_all)]
    pub(crate) async fn consume_startup_prewarm_for_regular_turn(
        &self,
        cancellation_token: &CancellationToken,
    ) -> SessionStartupPrewarmResolution {
        let Some(startup_prewarm) = self.take_session_startup_prewarm().await else {
            return SessionStartupPrewarmResolution::Unavailable {
                status: "not_scheduled",
                prewarm_duration: None,
            };
        };
        startup_prewarm
            .resolve(&self.services.session_telemetry, cancellation_token)
            .await
    }
}

async fn schedule_startup_prewarm_inner(
    session: Arc<Session>,
    mut client_session: ModelClientSession,
    mut input: PrewarmInput,
    warmup_claim: &WarmupClaim,
) -> CodexResult<ModelClientSession> {
    let prewarm_started_at = Instant::now();
    let websocket_ready = client_session.is_websocket_prewarmed().await;
    // Count the decision before preparation can fail; fresh clients also need prewarm.
    session.services.session_telemetry.counter(
        "codex.startup_prewarm.websocket_check",
        /*inc*/ 1,
        &[
            (
                "outcome",
                if websocket_ready {
                    "ready"
                } else {
                    "needs_prewarm"
                },
            ),
            ("input", input.as_str()),
        ],
    );
    if websocket_ready {
        return Ok(client_session);
    }
    let startup_turn_context = session
        .new_startup_prewarm_turn_with_sub_id(INITIAL_SUBMIT_ID.to_owned())
        .await;
    startup_turn_context.session_telemetry.record_startup_phase(
        "startup_prewarm_create_turn_context",
        prewarm_started_at.elapsed(),
        /*status*/ None,
    );
    let startup_cancellation_token = CancellationToken::new();
    let preconnect_model_info = Arc::clone(startup_turn_context.model_info());
    // Spawned subagents inherit the root's selection, with the same feature and model filtering
    // that capture applies to the actual request.
    let inherits_root_service_tier = session.inherits_root_service_tier(&startup_turn_context);
    let preconnect_service_tier = if inherits_root_service_tier {
        crate::session::get_service_tier(
            crate::agent::host::service_tier(
                &session,
                startup_turn_context.initial_settings.service_tier.clone(),
            )
            .await,
            &session.features(),
            &preconnect_model_info,
        )
    } else {
        startup_turn_context.initial_settings.service_tier.clone()
    };
    // The handshake precedes tool capture; attach the finalized step metadata to the warmup.
    let (window_id, window_number, context_window_id) = session.current_window().await;
    let mut handshake_metadata = startup_turn_context
        .turn_metadata_state
        .to_responses_metadata(
            session.installation_id.clone(),
            window_id,
            CodexResponsesRequestKind::Prewarm,
        );
    crate::turn_metadata::ExecutionMetadata::from_settings(&startup_turn_context.initial_settings)
        .apply_to(&mut handshake_metadata);
    let handshake_metadata = session.with_window_and_fork_metadata(
        &startup_turn_context,
        handshake_metadata,
        window_number,
        context_window_id,
    );
    // A base warmup has no history or image hints to send. When a turn claims
    // the socket, drop only its speculative capture and finish the handshake.
    let base_only = matches!(input, PrewarmInput::Base);
    let prepare = async {
        tokio::try_join!(
            async {
                let started = Instant::now();
                let step = tokio::select! {
                    biased;
                    () = warmup_claim.consumer.notified(), if base_only => return Ok(None),
                    step = session.capture_step_context(
                        Arc::clone(&startup_turn_context),
                        &startup_cancellation_token,
                    ) => step?,
                };
                startup_turn_context.session_telemetry.record_startup_phase(
                    "startup_prewarm_build_tools",
                    started.elapsed(),
                    /*status*/ None,
                );
                CodexResult::Ok(Some(step))
            },
            async {
                let connected = client_session
                    .preconnect_websocket(
                        &preconnect_model_info,
                        preconnect_service_tier,
                        &startup_turn_context.session_telemetry,
                        &handshake_metadata,
                    )
                    .await?;
                let preconnected_at = connected.then(Instant::now);
                if let Some(preconnected_at) = preconnected_at {
                    startup_turn_context.session_telemetry.record_startup_phase(
                        "startup_prewarm_preconnect",
                        preconnected_at.duration_since(prewarm_started_at),
                        /*status*/ None,
                    );
                }
                Ok(preconnected_at)
            }
        )
    };
    let (step_context, preconnected_at) = prepare.await?;
    input.take_restored_history().await?;
    let record_after_preconnect = |finished_at: Instant, status| {
        if let Some(preconnected_at) = preconnected_at {
            startup_turn_context.session_telemetry.record_startup_phase(
                "startup_prewarm_after_preconnect",
                finished_at.duration_since(preconnected_at),
                Some(status),
            );
        }
    };
    let record_consumer_skip = || {
        record_after_preconnect(Instant::now(), "skipped");
        startup_turn_context.session_telemetry.counter(
            "codex.startup_prewarm.skipped",
            /*inc*/ 1,
            &[("reason", "consumer")],
        );
    };
    // The turn may also have claimed the socket after capture, during the handshake.
    let skip_prompt = base_only && warmup_claim.claimed.load(Ordering::Relaxed);
    let Some(step_context) = step_context.filter(|_| !skip_prompt) else {
        record_consumer_skip();
        return Ok(client_session);
    };
    let build_prompt_started_at = Instant::now();
    let prompt_input = if matches!(input, PrewarmInput::History) {
        let snapshot = session.clone_history().await;
        let durations = Arc::clone(&snapshot.file_audio_durations);
        let mut history = snapshot
            .for_prompt(
                &step_context.settings.model_info.input_modalities,
                session.services.image_store.as_ref(),
            )
            .await;
        if crate::compact_audio::proactive_trimming_enabled(&step_context.turn)
            && crate::compact_audio::applies(
                &step_context.turn,
                &step_context.settings.model_info.input_modalities,
            )
            && crate::compact_audio::request_exceeds_budget(&history, &durations)
        {
            record_after_preconnect(Instant::now(), "skipped");
            return Ok(client_session);
        }
        session
            .services
            .executed_tool_calls
            .attach_to_prompt(&mut history, &mut HashMap::new());
        history
    } else {
        Vec::new()
    };
    let mut startup_prompt = build_prompt(
        prompt_input,
        &step_context,
        session.top_level_instructions(&step_context).await,
    );
    startup_prompt.base_instructions.provenance = None;
    startup_turn_context.session_telemetry.record_startup_phase(
        "startup_prewarm_build_prompt",
        build_prompt_started_at.elapsed(),
        /*status*/ None,
    );
    // Tool discovery may have updated Responses Lite metadata since the eager handshake.
    let responses_metadata = session
        .responses_metadata(step_context.as_ref(), CodexResponsesRequestKind::Prewarm)
        .await;
    if !client_session.is_websocket_generation_active() {
        record_after_preconnect(Instant::now(), "skipped");
        return Ok(client_session);
    }
    // A consumer arriving after this point waits for completion on the same socket.
    // History uploads and image hints still need their warmup even if a turn is waiting.
    let speculative = startup_prompt.input.is_empty();
    if warmup_claim.claimed.swap(true, Ordering::Relaxed) && speculative {
        record_consumer_skip();
        return Ok(client_session);
    }
    // A skipped warmup must leave the first real request free to set the effort baseline.
    let effort = session
        .reasoning_effort_for_request(&step_context.settings, RequestEffortUsage::Sampling)
        .await;
    let websocket_warmup_started_at = Instant::now();
    client_session
        .prewarm_websocket(
            &Arc::new(startup_prompt),
            &step_context.settings.model_info,
            &step_context.session_telemetry,
            effort,
            step_context.settings.reasoning_summary,
            step_context.settings.service_tier.clone(),
            &responses_metadata,
        )
        .await?;
    let finished_at = Instant::now();
    record_after_preconnect(finished_at, "completed");
    startup_turn_context.session_telemetry.record_startup_phase(
        "startup_prewarm_websocket_warmup",
        finished_at.duration_since(websocket_warmup_started_at),
        /*status*/ None,
    );
    Ok(client_session)
}

#[cfg(test)]
#[path = "startup_prewarm_tests.rs"]
mod tests;
