//! Background model warmup shared by startup and idle-thread resume.
//! One scheduled task owns the prepared client session until the next regular
//! turn consumes it; shutdown and turn cancellation use the same handoff.
//! Warmup settings are captured when the worker constructs its turn.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use futures::FutureExt;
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
use codex_features::Feature;
use codex_otel::STARTUP_PREWARM_AGE_AT_FIRST_TURN_METRIC;
use codex_otel::STARTUP_PREWARM_DURATION_METRIC;
use codex_otel::SessionTelemetry;
use codex_otel::SpanLink;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;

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
}

pub(crate) struct SessionStartupPrewarmHandle {
    task: AbortOnDropHandle<CodexResult<ModelClientSession>>,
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
        started_at: Instant,
        timeout: Duration,
        producer_span_link: Option<SpanLink>,
    ) -> Self {
        Self {
            task: AbortOnDropHandle::new(task),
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
            started_at,
            timeout,
            producer_span_link,
        } = self;
        let age_at_first_turn = started_at.elapsed();
        let remaining = timeout.saturating_sub(age_at_first_turn);
        if let Some(producer_span_link) = producer_span_link {
            producer_span_link.add_to(&Span::current());
        }

        let resolution = if task.is_finished() {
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
                    session_telemetry.record_startup_phase(
                        "startup_prewarm_resolve",
                        resolve_started_at.elapsed(),
                        Some("cancelled"),
                    );
                    session_telemetry.record_duration(
                        STARTUP_PREWARM_AGE_AT_FIRST_TURN_METRIC,
                        age_at_first_turn,
                        &[("status", "cancelled")],
                    );
                    session_telemetry.record_duration(
                        STARTUP_PREWARM_DURATION_METRIC,
                        started_at.elapsed(),
                        &[("status", "cancelled")],
                    );
                    return SessionStartupPrewarmResolution::Cancelled;
                }
            }
        };
        let status = match &resolution {
            SessionStartupPrewarmResolution::Cancelled => "cancelled",
            SessionStartupPrewarmResolution::Ready(_) => "ready",
            SessionStartupPrewarmResolution::Unavailable { status, .. } => status,
        };
        session_telemetry.record_startup_phase(
            "startup_prewarm_resolve",
            resolve_started_at.elapsed(),
            Some(status),
        );

        match resolution {
            SessionStartupPrewarmResolution::Cancelled => {
                SessionStartupPrewarmResolution::Cancelled
            }
            SessionStartupPrewarmResolution::Ready(prewarmed_session) => {
                session_telemetry.record_duration(
                    STARTUP_PREWARM_AGE_AT_FIRST_TURN_METRIC,
                    age_at_first_turn,
                    &[("status", "consumed")],
                );
                SessionStartupPrewarmResolution::Ready(prewarmed_session)
            }
            SessionStartupPrewarmResolution::Unavailable {
                status,
                prewarm_duration,
            } => {
                session_telemetry.record_duration(
                    STARTUP_PREWARM_AGE_AT_FIRST_TURN_METRIC,
                    age_at_first_turn,
                    &[("status", status)],
                );
                if let Some(prewarm_duration) = prewarm_duration {
                    session_telemetry.record_duration(
                        STARTUP_PREWARM_DURATION_METRIC,
                        prewarm_duration,
                        &[("status", status)],
                    );
                }
                SessionStartupPrewarmResolution::Unavailable {
                    status,
                    prewarm_duration,
                }
            }
        }
    }

    fn resolution_from_join_result(
        result: std::result::Result<CodexResult<ModelClientSession>, tokio::task::JoinError>,
        started_at: Instant,
    ) -> SessionStartupPrewarmResolution {
        match result {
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
    pub(crate) async fn schedule_startup_prewarm(self: &Arc<Self>, input: PrewarmInput) {
        let websocket_connect_timeout = self.provider().await.websocket_connect_timeout();
        let mut state = self.state.lock().await;
        if state.shutting_down {
            return;
        }
        // Publish the warmup before another turn can be admitted. No network work
        // or awaits occur while these guards are held.
        let Ok(active_turn) = self.active_turn.try_lock() else {
            return;
        };
        if active_turn.is_some() {
            return;
        }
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
        let input_label = input.as_str();
        let prewarm_span = info_span!(
            "startup_prewarm",
            otel.name = "startup_prewarm",
            thread.id = %self.thread_id(),
            prewarm.input = input_label,
        );
        // Capture before or_current() can substitute the startup request span.
        let producer_span_link = SpanLink::capture(&prewarm_span);
        let startup_prewarm = tokio::spawn(
            async move {
                let result = schedule_startup_prewarm_inner(startup_prewarm_session, input).await;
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

fn has_file_image(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::Message { content, .. } => content.iter().any(|part| {
            matches!(
                part,
                ContentItem::InputImage {
                    image: ImageReference::File { .. },
                    ..
                }
            )
        }),
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => {
            output.content_items().is_some_and(|content| {
                content.iter().any(|part| {
                    matches!(
                        part,
                        FunctionCallOutputContentItem::InputImage {
                            image: ImageReference::File { .. },
                            ..
                        }
                    )
                })
            })
        }
        _ => false,
    }
}

async fn schedule_startup_prewarm_inner(
    session: Arc<Session>,
    input: PrewarmInput,
) -> CodexResult<ModelClientSession> {
    let prewarm_started_at = Instant::now();
    let mut client_session = session.services.model_client.new_session();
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
    // Existing warm-ups snapshot instructions before building the turn context.
    // Only a cold-restore preconnect must defer this read until history is ready.
    let instructions = session.get_prompt_base_instructions();
    let instructions = if matches!(input, PrewarmInput::Restoring(_)) {
        instructions.left_future()
    } else {
        futures::future::ready(instructions.await).right_future()
    };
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
    // Start the handshake with the expected route while capturing tools for generate=false.
    let restoring = matches!(input, PrewarmInput::Restoring(_));
    let loaded_history = matches!(input, PrewarmInput::History);
    let ((step_context, base_instructions, restored_history), ()) = tokio::try_join!(
        async {
            // Restoration can change settings and the context window. Only the handshake
            // may use their provisional values.
            let (prompt_context, restored_history) = if let PrewarmInput::Restoring(ready) = input {
                let snapshot = ready
                    .await
                    .map_err(|_| codex_protocol::error::CodexErr::TurnAborted)?;
                (
                    session
                        .new_startup_prewarm_turn_with_sub_id(INITIAL_SUBMIT_ID.to_owned())
                        .await,
                    Some(snapshot),
                )
            } else {
                (Arc::clone(&startup_turn_context), None)
            };
            let base_instructions = instructions.await.text;
            let built_tools_started_at = Instant::now();
            let step_context = session
                .capture_step_context(prompt_context, &startup_cancellation_token)
                .await?;
            startup_turn_context.session_telemetry.record_startup_phase(
                "startup_prewarm_build_tools",
                built_tools_started_at.elapsed(),
                /*status*/ None,
            );
            Ok((step_context, base_instructions, restored_history))
        },
        client_session.preconnect_websocket(
            &preconnect_model_info,
            preconnect_service_tier,
            &startup_turn_context.session_telemetry,
            &handshake_metadata,
        ),
    )?;
    // A 426 disables WebSockets for the session. Generation will prepare its own HTTP input.
    if restoring && !session.services.model_client.responses_websocket_enabled() {
        return Ok(client_session);
    }
    let build_prompt_started_at = Instant::now();
    let history = if loaded_history {
        Some(session.clone_history().await)
    } else {
        restored_history
    };
    let prompt_input = if let Some(snapshot) = history {
        // Use the same history projection and tool metadata as a sampling request.
        let durations = Arc::clone(&snapshot.file_audio_durations);
        let mut history = snapshot
            .for_prompt(
                &step_context.settings.model_info.input_modalities,
                session.services.image_store.as_ref(),
            )
            .await;
        if (!restoring || history.iter().any(has_file_image))
            && crate::compact_audio::applies(
                &step_context.turn,
                &step_context.settings.model_info.input_modalities,
            )
            && crate::compact_audio::request_exceeds_budget(&history, &durations)
        {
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
    // Only file images can benefit from the socket's normalized-image cache.
    let warm_restored_images = restoring && prompt_input.iter().any(has_file_image);
    let prompt_input = if restoring && !warm_restored_images {
        Vec::new()
    } else {
        prompt_input
    };
    let reuse_response = !warm_restored_images;
    let startup_prompt = build_prompt(
        prompt_input,
        step_context.as_ref(),
        BaseInstructions {
            text: base_instructions,
            provenance: None,
        },
        session
            .current_window_uses_incremental_tools(&step_context)
            .await,
    );
    startup_turn_context.session_telemetry.record_startup_phase(
        "startup_prewarm_build_prompt",
        build_prompt_started_at.elapsed(),
        /*status*/ None,
    );
    // Tool discovery may have updated Responses Lite metadata since the eager handshake.
    let responses_metadata = session
        .responses_metadata(step_context.as_ref(), CodexResponsesRequestKind::Prewarm)
        .await;
    let websocket_warmup_started_at = Instant::now();
    // Prewarm establishes the request baseline before the first turn can change effort.
    client_session
        .prewarm_websocket(
            &Arc::new(startup_prompt),
            &step_context.settings.model_info,
            &step_context.session_telemetry,
            session
                .reasoning_effort_for_request(&step_context.settings, RequestEffortUsage::Sampling)
                .await,
            step_context.settings.reasoning_summary,
            step_context.settings.service_tier.clone(),
            &responses_metadata,
            reuse_response,
        )
        .await?;
    startup_turn_context.session_telemetry.record_startup_phase(
        "startup_prewarm_websocket_warmup",
        websocket_warmup_started_at.elapsed(),
        /*status*/ None,
    );
    Ok(client_session)
}
