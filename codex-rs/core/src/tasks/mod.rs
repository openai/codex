mod admission;
mod compact;
mod lifecycle;
mod regular;
mod review;
mod user_shell;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use codex_diagnostics::Gauge;
use codex_extension_api::ThreadIdleCause;
use futures::future::BoxFuture;
use tokio::sync::Mutex;
use tokio::sync::MutexGuard;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;
use tracing::Span;
use tracing::field;
use tracing::info;
use tracing::info_span;
use tracing::trace;
use tracing::trace_span;
use tracing::warn;

use crate::agent::helper_daybreak::turn::DaybreakTurnAdmission;
use crate::codex_thread::BackgroundTerminalInfo;
use crate::config::Config;
use crate::context::ContextualUserFragment;
use crate::hook_runtime::run_turn_interrupt_hooks;
use crate::session::InputQueueEntry;
use crate::session::SamplingInterrupt;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn::McpStartupRequirements;
use crate::session::turn::record_delivered_additional_context;
use crate::session::turn::run_hooks_and_record_input_entries;
use crate::session::turn_context::NewTurnContextOptions;
use crate::session::turn_context::TurnContext;
use crate::state::ActiveTurn;
use crate::state::RunningTask;
use crate::state::TaskKind;
use crate::state::TurnState;
use crate::turn_diff_tracker::TurnDiffTracker;
use crate::turn_milestones::TurnMilestoneWatches;
use codex_analytics::IncompleteReason;
use codex_analytics::TurnProfileFact;
use codex_analytics::TurnTokenUsageFact;
use codex_context_fragments::RenderedFragment;
use codex_otel::SessionTelemetry;
use codex_otel::TURN_E2E_DURATION_METRIC;
use codex_otel::TURN_MEMORY_METRIC;
use codex_otel::TURN_NETWORK_PROXY_METRIC;
use codex_otel::TURN_TOOL_CALL_METRIC;
use codex_otel::TURN_UNIFIED_EXEC_RUNNING_PROCESSES_METRIC;
use codex_otel::auth_storage::AuthStorageOriginator;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnDiffEvent;
use codex_protocol::protocol::WarningEvent;
use codex_protocol::turn_input::NotSubmittedReason;
use codex_protocol::turn_input::TurnInputSubmission;
use codex_thread_store::PersistContext;

pub(crate) use admission::HostTurnStarted;
use codex_features::Feature;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
pub(crate) use compact::CompactTask;
pub(crate) use regular::RegularTask;
pub(crate) use review::ReviewTask;
pub(crate) use user_shell::UserShellCommandMode;
pub(crate) use user_shell::UserShellCommandTask;
pub(crate) use user_shell::execute_user_shell_command;

pub(crate) const GRACEFULL_INTERRUPTION_TIMEOUT_MS: u64 = 100;
const TASK_COMPACT_METRIC: &str = "codex.task.compact";
static ACTIVE_TURNS: Gauge = Gauge::new("core.turns.active");

pub(crate) type SessionTaskResult = CodexResult<Option<regular::RegularTaskOutput>>;

/// Whether task completion should publish an interrupted turn.
pub(crate) fn ends_turn_as_interrupted(error: &CodexErr) -> bool {
    matches!(error.details(), CodexErrorDetails::TurnAborted)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InterruptedTurnHistoryMarker {
    Disabled,
    ContextualUser,
    Developer,
}

impl InterruptedTurnHistoryMarker {
    pub(crate) fn from_config_and_version(
        config: &Config,
        multi_agent_version: MultiAgentVersion,
    ) -> Self {
        if !config.agent_interrupt_message_enabled {
            return Self::Disabled;
        }
        if multi_agent_version.uses_v2_runtime() {
            Self::Developer
        } else {
            Self::ContextualUser
        }
    }
}

/// Shared model-visible marker used by both the real interrupt path and
/// interrupted fork snapshots.
pub(crate) fn interrupted_turn_history_marker(
    marker: InterruptedTurnHistoryMarker,
    cause: Option<&CodexErrorInfo>,
) -> Option<ResponseItem> {
    match (marker, cause.is_some_and(is_automatic_rollout_stop)) {
        (InterruptedTurnHistoryMarker::Disabled, _) => None,
        (InterruptedTurnHistoryMarker::ContextualUser, false) => {
            Some(ContextualUserFragment::into(
                crate::context::TurnAborted::new(crate::context::TurnAborted::INTERRUPTED_GUIDANCE),
            ))
        }
        (InterruptedTurnHistoryMarker::ContextualUser, true)
        | (InterruptedTurnHistoryMarker::Developer, _) => {
            let marker = crate::context::TurnAborted::new(
                crate::context::TurnAborted::INTERRUPTED_NEUTRAL_GUIDANCE,
            );
            let (_, content) = marker.render_fragment().into_parts();
            Some(RenderedFragment::new("developer", content).into())
        }
    }
}

fn is_automatic_rollout_stop(cause: &CodexErrorInfo) -> bool {
    matches!(cause, CodexErrorInfo::SessionBudgetExceeded)
}

fn emit_turn_network_proxy_metric(
    session_telemetry: &SessionTelemetry,
    network_proxy_active: bool,
    tmp_mem: (&str, &str),
) {
    let active = if network_proxy_active {
        "true"
    } else {
        "false"
    };
    session_telemetry.counter(
        TURN_NETWORK_PROXY_METRIC,
        /*inc*/ 1,
        &[("active", active), tmp_mem],
    );
}

fn emit_turn_memory_metric(
    session_telemetry: &SessionTelemetry,
    feature_enabled: bool,
    config_enabled: bool,
    has_citations: bool,
) {
    let read_allowed = feature_enabled && config_enabled;
    session_telemetry.counter(
        TURN_MEMORY_METRIC,
        /*inc*/ 1,
        &[
            ("read_allowed", bool_tag(read_allowed)),
            ("feature_enabled", bool_tag(feature_enabled)),
            ("config_use_memories", bool_tag(config_enabled)),
            ("has_citations", bool_tag(has_citations)),
        ],
    );
}

pub(crate) fn emit_compact_metric(
    session_telemetry: &SessionTelemetry,
    compact_type: &'static str,
    manual: bool,
) {
    session_telemetry.counter(
        TASK_COMPACT_METRIC,
        /*inc*/ 1,
        &[("type", compact_type), ("manual", bool_tag(manual))],
    );
}

fn bool_tag(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

/// Async task that drives a [`Session`] turn.
///
/// Implementations encapsulate a specific Codex workflow (regular chat,
/// reviews, ghost snapshots, etc.). Each task instance is owned by a
/// [`Session`] and executed on a background Tokio task. The trait is
/// intentionally small: implementers identify themselves via
/// [`SessionTask::kind`], perform their work in [`SessionTask::run`], and may
/// release resources in [`SessionTask::abort`].
pub(crate) trait SessionTask: Send + Sync + 'static {
    /// Describes the type of work the task performs so the session can
    /// surface it in telemetry and UI.
    fn kind(&self) -> TaskKind;

    /// Returns the tracing name for a spawned task span.
    fn span_name(&self) -> &'static str;

    /// Executes the task until completion or cancellation.
    ///
    /// Implementations typically stream protocol events using `session` and
    /// `ctx`, returning the sampling state for a regular turn when finished. The
    /// provided `cancellation_token` is cancelled when the session requests an
    /// abort; implementers should watch for it and terminate quickly once it
    /// fires. Returning [`Some`] lets finalization continue sampling
    /// if this regular turn accepted more input. Returning
    /// [`CodexErr::TurnAborted`] completes the task through the aborted-turn
    /// lifecycle instead.
    fn run(
        self: Arc<Self>,
        session: Arc<Session>,
        ctx: Arc<TurnContext>,
        input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> impl std::future::Future<Output = SessionTaskResult> + Send;

    /// Gives the task a chance to perform cleanup after an abort.
    ///
    /// The default implementation is a no-op; override this if additional
    /// teardown or notifications are required once
    /// [`Session::abort_all_tasks`] cancels the task.
    fn abort(
        &self,
        session: Arc<Session>,
        ctx: Arc<TurnContext>,
    ) -> impl std::future::Future<Output = ()> + Send {
        async move {
            let _ = (session, ctx);
        }
    }
}

pub(crate) trait AnySessionTask: Send + Sync + 'static {
    fn kind(&self) -> TaskKind;

    fn span_name(&self) -> &'static str;

    fn run(
        self: Arc<Self>,
        session: Arc<Session>,
        ctx: Arc<TurnContext>,
        input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'static, SessionTaskResult>;

    fn abort<'a>(&'a self, session: Arc<Session>, ctx: Arc<TurnContext>) -> BoxFuture<'a, ()>;
}

impl<T> AnySessionTask for T
where
    T: SessionTask,
{
    fn kind(&self) -> TaskKind {
        SessionTask::kind(self)
    }

    fn span_name(&self) -> &'static str {
        SessionTask::span_name(self)
    }

    fn run(
        self: Arc<Self>,
        session: Arc<Session>,
        ctx: Arc<TurnContext>,
        input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'static, SessionTaskResult> {
        Box::pin(SessionTask::run(
            self,
            session,
            ctx,
            input,
            cancellation_token,
        ))
    }

    fn abort<'a>(&'a self, session: Arc<Session>, ctx: Arc<TurnContext>) -> BoxFuture<'a, ()> {
        Box::pin(SessionTask::abort(self, session, ctx))
    }
}

impl Session {
    pub async fn spawn_task<T: SessionTask>(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        input: Vec<TurnInput>,
        task: T,
    ) -> TurnInputSubmission {
        self.abort_all_tasks(TurnAbortReason::Replaced).await;
        self.clear_connector_selection().await;
        self.start_task(turn_context, input, task).await
    }

    pub(crate) async fn start_task<T: SessionTask>(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        input: Vec<TurnInput>,
        task: T,
    ) -> TurnInputSubmission {
        self.register_task(turn_context, input, task, /*reservation*/ None)
            .await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "register the turn and its pending input atomically with the suspension fence"
    )]
    pub(crate) async fn register_task<T: SessionTask>(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        input: Vec<TurnInput>,
        task: T,
        reservation: Option<&Arc<Mutex<TurnState>>>,
    ) -> TurnInputSubmission {
        let superseded = |active: Option<&ActiveTurn>| {
            reservation.is_some_and(|state| {
                active.is_none_or(|turn| !Arc::ptr_eq(&turn.turn_state, state))
            })
        };
        // Context construction can outlive the wake. Don't apply its plugin selection
        // to a replacement turn. Setup can also yield, so check again at registration.
        if reservation.is_some() && superseded(self.active_turn.lock().await.as_ref()) {
            return TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::Superseded,
            };
        }
        self.end_cloud_plugin_prewarm_idle();
        self.activate_plugin_selection(&turn_context).await;
        // Inherited or recovered roots are applied before task start. Otherwise this
        // task owns its turn, including background work. Later mail cannot change it.
        turn_context
            .turn_metadata_state
            .set_root_turn_id(turn_context.sub_id.clone());
        let task: Arc<dyn AnySessionTask> = Arc::new(task);
        let task_kind = task.kind();
        let span_name = task.span_name();
        crate::turn_timing::review_execution::observe_pending_review_execution(
            self,
            &turn_context.turn_timing_state,
        )
        .await;
        let started_at = Instant::now();
        let turn_started_at_unix_ms = turn_context
            .turn_timing_state
            .mark_turn_started(started_at)
            .await;
        self.capture_persistent_clock_start(&turn_context);
        turn_context
            .turn_metadata_state
            .set_turn_started_at_unix_ms(turn_started_at_unix_ms);
        let token_usage_at_turn_start = self.total_token_usage().await.unwrap_or_default();

        let cancellation_token = CancellationToken::new();
        let done = Arc::new(Notify::new());

        let turn_state = {
            let mut active = self.active_turn.lock().await;
            if self.turn_starts_closed() {
                return TurnInputSubmission::NotSubmitted {
                    reason: NotSubmittedReason::ServerDraining,
                };
            }
            if superseded(active.as_ref()) {
                return TurnInputSubmission::NotSubmitted {
                    reason: NotSubmittedReason::Superseded,
                };
            }
            let turn = active.get_or_insert_with(ActiveTurn::default);
            if turn.turn_id.is_some() || turn.task.is_some() || turn.finishing.is_some() {
                return TurnInputSubmission::NotSubmitted {
                    reason: NotSubmittedReason::Superseded,
                };
            }
            turn.turn_id = Some(turn_context.sub_id.clone());
            turn.admitted = false;
            turn.finishing = None;
            Arc::clone(&turn.turn_state)
        };
        turn_state.lock().await.token_usage_at_turn_start = token_usage_at_turn_start.clone();
        self.emit_turn_start_lifecycle(
            turn_context.as_ref(),
            Some(&token_usage_at_turn_start),
            codex_extension_api::TurnStartPhase::BeforeTaskRegistration,
        )
        .await;

        let mut active = self.active_turn.lock().await;
        // Shutdown closes registration before taking this same lock to abort active work.
        if self.turn_starts_closed() {
            return TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::ServerDraining,
            };
        }
        let outcome_handoff = self
            .outcome_reporting
            .as_ref()
            .filter(|reporting| {
                reporting.reporter.is_some()
                    || turn_context.multi_agent_version.uses_v2_runtime()
                        && (!turn_context.session_source.is_non_root_agent()
                            || turn_context.session_source.get_agent_path().is_some())
            })
            .map(|reporting| reporting.handoffs.token());
        let Some(turn) = active
            .as_mut()
            .filter(|turn| Arc::ptr_eq(&turn.turn_state, &turn_state))
        else {
            return TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::Superseded,
            };
        };
        debug_assert!(turn.task.is_none());
        // Keep mail in its queue until a task owns it. Suspension can save it if it wins this lock.
        let (pending_items, _) = self.input_queue.drain_mailbox_input_items().await;
        // A follow-up can carry injections from a previous turn. Claim their IDs before admission.
        for input in &pending_items {
            if let TurnInput::ResponseItem(item) = input
                && let Some(id) = item.item.id()
            {
                turn.injected_mail_ids.insert(id.clone());
            }
        }
        self.input_queue
            .extend_pending_input_for_turn_state(&turn_state, pending_items)
            .await;
        // Record lineage only when the task starts: settings changes can invalidate a reservation.
        crate::cyber_access_program::record_prediction_source(self, &turn_context);
        self.record_started_turn(
            &turn_context.sub_id,
            (task_kind == TaskKind::Regular).then(|| turn_context.attribution()),
        )
        .await;
        self.bind_realtime_handoffs_to_turn(&input, &turn_context.sub_id)
            .await;
        if task_kind == TaskKind::Regular
            && let Some(watches) = turn_context.extension_data.get::<TurnMilestoneWatches>()
        {
            turn_context
                .turn_timing_state
                .bind_milestone_watches(&watches);
        }
        let host_admission = self.host_turn_admission();
        let (agent_execution_guard, task_input) = match &host_admission {
            Some(_) => {
                turn_context.park_initial_input(input);
                (None, Vec::new())
            }
            None => (
                self.services.agent_control.admit_turn(
                    turn_context.multi_agent_version,
                    &turn_context.session_source,
                ),
                input,
            ),
        };
        // Native admission is synchronous, including unrestricted turns that have no guard.
        turn.admitted = host_admission.is_none();
        self.publish_root_turn_cost(&turn_context);
        let done_clone = Arc::clone(&done);
        let session = Arc::clone(self);
        let ctx = Arc::clone(&turn_context);
        let task_for_run = Arc::clone(&task);
        let task_cancellation_token = cancellation_token.child_token();
        self.bind_input_transcription(&turn_context, &task_cancellation_token);
        // Task-owned turn spans keep a core-owned span open for the
        // full task lifecycle after the submission dispatch span ends.
        let reasoning_effort = turn_context.effective_reasoning_effort_for_tracing();
        let task_span = info_span!(
            "turn",
            otel.name = span_name,
            thread.id = %self.thread_id,
            turn.id = %turn_context.sub_id,
            model = %turn_context.model_info().slug,
            codex.turn.reasoning_effort = %reasoning_effort,
            codex.turn.token_usage.input_tokens = field::Empty,
            codex.turn.token_usage.cached_input_tokens = field::Empty,
            codex.turn.token_usage.cache_write_input_tokens = field::Empty,
            codex.turn.token_usage.non_cached_input_tokens = field::Empty,
            codex.turn.token_usage.output_tokens = field::Empty,
            codex.turn.token_usage.reasoning_output_tokens = field::Empty,
            codex.turn.token_usage.total_tokens = field::Empty,
            codex.turn.guardian_completion = field::Empty,
        );
        let storage_originator = AuthStorageOriginator::from_client_name(&turn_context.originator);
        let span_link = codex_otel::SpanLink::capture(&task_span);
        let task_future = async move {
            let ctx_for_finish = Arc::clone(&ctx);
            let mut _tool_result_capture = None;
            let mut task_result = async {
                let input = match host_admission {
                    Some(provider) => admission::admit(
                        &session,
                        &ctx,
                        task_kind,
                        provider.as_ref(),
                        &task_cancellation_token,
                    ).await?,
                    None => task_input,
                };
                if task_kind == TaskKind::Regular
                    && session.services.executed_tool_calls.captures_result_bodies()
                    && session.services.analytics_events_client.is_enabled()
                {
                    _tool_result_capture = session.services.executed_tool_calls.begin_turn(&ctx);
                }
                ctx.turn_metadata_state.admit_git_enrichment();
                task_for_run
                    .run(
                        Arc::clone(&session),
                        ctx,
                        input,
                        task_cancellation_token.child_token(),
                    )
                    .instrument(trace_span!("session_task.run"))
                    .await
            }.await;
            loop {
                // Private reviewers save their transcript together with the terminal event.
                // Errors and cancellation retain their existing save path.
                if (!session.is_private_guardian_reviewer().await
                    || task_cancellation_token.is_cancelled()
                    || task_result.is_err())
                    && let Err(err) = session.flush_rollout().await
                {
                    warn!("failed to flush rollout before completing turn: {err}");
                    session.send_event(
                        ctx_for_finish.as_ref(),
                        EventMsg::Warning(WarningEvent {
                            message: format!(
                                "Failed to save the conversation transcript; Codex will continue retrying. Error: {err}"
                            ),
                        }),
                    )
                    .await;
                }
                if task_cancellation_token.is_cancelled() {
                    break;
                }
                let Some(requirements) = session
                    .on_task_finished(Arc::clone(&ctx_for_finish), task_result)
                    .await
                else {
                    break;
                };
                task_result = RegularTask::run_turns(
                    Arc::clone(&session),
                    Arc::clone(&ctx_for_finish),
                    Vec::new(),
                    requirements,
                    /*prewarmed_client_session*/ None,
                    task_cancellation_token.child_token(),
                )
                .await;
            }
            done_clone.notify_waiters();
        }
        .instrument(task_span);
        if task_kind == TaskKind::Regular {
            crate::agent::turn_metrics::record_start(
                &self.services.thread_extension_data,
                &turn_context,
            );
        }
        // Publish selection identity under the same active-turn lock as live changes.
        self.services
            .thread_extension_data
            .insert_arc(turn_context.capture_current_model_info());
        let handle = tokio::spawn(storage_originator.scope(task_future));
        let timer = turn_context
            .session_telemetry
            .start_timer(TURN_E2E_DURATION_METRIC, &[])
            .ok();
        let running_task = RunningTask {
            span_link,
            done,
            handle: AbortOnDropHandle::new(handle),
            kind: task_kind,
            task,
            mcp_elicitation_cancellation: if SamplingInterrupt::enabled(&turn_context) {
                cancellation_token.child_token()
            } else {
                cancellation_token.clone()
            },
            cancellation_token,
            turn_context: Arc::clone(&turn_context),
            _agent_execution_guard: agent_execution_guard,
            slot_released: self.track_worker_slot(),
            outcome_handoff,
            _diagnostics_guard: ACTIVE_TURNS.track(),
            _timer: timer,
        };
        turn.task = Some(running_task);
        TurnInputSubmission::Started {
            turn_id: turn_context.sub_id.clone(),
            root_turn_id: turn_context.root_turn_id(),
        }
    }

    /// Returns whether an extension has marked this thread as durably asleep.
    pub(crate) fn has_outstanding_durable_sleep(&self) -> bool {
        self.services
            .thread_extension_data
            .get::<codex_extension_items::sleep::SleepItem>()
            .is_some()
    }

    /// Starts a regular turn when the session is idle and pending work is waiting.
    ///
    /// Mail can request a new task with `trigger_turn`, wake durable sleep, or wake a root with
    /// `wake_on_agent_messages` enabled.
    ///
    /// This helper generates a fresh sub-id for the synthetic turn before delegating to the
    /// explicit-sub-id variant.
    pub(crate) fn maybe_start_turn_for_pending_work(self: &Arc<Self>) -> BoxFuture<'static, ()> {
        let session = Arc::clone(self);
        Box::pin(async move {
            session
                .maybe_start_turn_for_pending_work_with_sub_id(uuid::Uuid::new_v4().to_string())
                .await;
        })
    }

    /// Starts a regular turn with the provided sub-id when pending work should wake an idle
    /// session.
    ///
    /// Starts an idle turn for explicit follow-ups, durable sleep, or enabled message wakes.
    pub(crate) async fn maybe_start_turn_for_pending_work_with_sub_id(
        self: &Arc<Self>,
        sub_id: String,
    ) {
        let Some(reservation) = self.reserve_pending_work_turn().await else {
            return;
        };
        let _admission = reservation.admission;
        let turn_state = reservation.turn_state;
        let previous_options = reservation.previous_options;

        let daybreak_admission = DaybreakTurnAdmission::for_helper(self);
        self.services
            .models_manager
            .refresh_after_auth_change(self.get_config().await.http_client_factory())
            .await;
        let Some(configuration) = self.pending_work_turn_configuration(&turn_state).await else {
            return;
        };
        // Read the routing options now and leave the mail queued until task registration.
        let wake_options = self.input_queue.pending_wake_options().await;
        let triggered = wake_options.is_some();
        let start_options = wake_options.unwrap_or(previous_options);
        let options = NewTurnContextOptions {
            client_turn_id: None,
            direct_only_tool_namespaces: start_options.direct_only_tool_namespaces,
            final_output_json_schema: start_options.final_output_json_schema,
            prompt_cache_ttl: start_options.prompt_cache_ttl,
            cyber_access_program: start_options.cyber_access_program,
            daybreak_admission: triggered.then_some(daybreak_admission).flatten(),
        };
        let turn_context = self
            .new_turn_with_configuration(sub_id, configuration, options)
            .await;
        if let Some(trigger) = start_options.turn_trigger {
            turn_context.turn_metadata_state.set_turn_trigger(trigger);
        }
        if let Some(id) = start_options.parent_turn_id {
            if let Some(initiating_agent_path) = start_options.initiating_agent_path {
                turn_context
                    .turn_metadata_state
                    .set_initiating_agent_path(initiating_agent_path);
            }
            turn_context.turn_metadata_state.set_parent_turn_id(id);
        }
        if let Some(id) = start_options.root_turn_id {
            turn_context.turn_metadata_state.set_root_turn_id(id);
        }
        turn_context
            .turn_metadata_state
            .update_responsesapi_client_metadata(
                codex_protocol::turn_input::ResponsesApiClientMetadataUpdate {
                    replacement: Some(start_options.inherited_client_metadata),
                    ..Default::default()
                },
            );
        self.maybe_emit_model_warnings_for_turn(turn_context.as_ref())
            .await;
        self.register_task(
            turn_context,
            Vec::new(),
            RegularTask::new(),
            Some(&turn_state),
        )
        .await;
    }

    pub(crate) fn interrupt_task(
        self: &Arc<Self>,
        active: MutexGuard<'_, Option<ActiveTurn>>,
    ) -> impl Future<Output = ()> + Send + use<> {
        info!("interrupt received: abort current task, if any");
        // Release the admission lock before creating the asynchronous cleanup.
        let turn = self.take_active_turn(active, &TurnAbortReason::Interrupted);
        let session = Arc::clone(self);
        async move {
            let had_active_turn = turn.is_some();
            session
                .abort_taken_tasks(turn, TurnAbortReason::Interrupted)
                .await;
            if !had_active_turn {
                session.cancel_mcp_startup();
            }
        }
    }

    pub async fn abort_all_tasks(self: &Arc<Self>, reason: TurnAbortReason) {
        let active = self.take_active_turn(self.active_turn.lock().await, &reason);
        self.abort_taken_tasks(active, reason).await;
    }

    async fn abort_taken_tasks(
        self: &Arc<Self>,
        active: Option<ActiveTurn>,
        reason: TurnAbortReason,
    ) {
        let mut aborted_turn = false;
        let mut active_turn_to_clear = None;
        if let Some(mut active_turn) = active {
            let task = active_turn.task.take();
            aborted_turn = task.is_some();
            if let Some(task) = task {
                self.handle_task_abort(
                    task,
                    reason.clone(),
                    &active_turn,
                    /*error*/ None,
                    /*record_interrupted_turn_marker*/ true,
                    std::future::ready(()),
                )
                .await;
            }
            if aborted_turn {
                active_turn_to_clear = Some(active_turn);
            }
        }

        if let Some(active_turn) = active_turn_to_clear {
            // Let interrupted tasks observe cancellation before dropping pending approvals, or an
            // in-flight approval wait can surface as a model-visible rejection before TurnAborted.
            self.input_queue.clear_pending(&active_turn).await;
        }
        if reason == TurnAbortReason::Interrupted && aborted_turn {
            self.maybe_start_turn_for_pending_work().await;
        }
    }

    pub(crate) async fn abort_turn_if_active(
        self: &Arc<Self>,
        turn_id: &str,
        reason: TurnAbortReason,
        error: Option<ErrorEvent>,
    ) -> bool {
        self.abort_turn_if_active_with_publication(turn_id, reason, error, std::future::ready(()))
            .await
    }

    /// Signal the matching task before waiting for an item that must precede TurnAborted.
    /// Publish the item even if its turn has already finished.
    pub(crate) async fn abort_turn_if_active_with_publication(
        self: &Arc<Self>,
        turn_id: &str,
        reason: TurnAbortReason,
        error: Option<ErrorEvent>,
        publication: impl Future<Output = ()>,
    ) -> bool {
        let active_turn = self.take_named_active_turn(turn_id, &reason).await;
        let Some(active_turn) = active_turn else {
            publication.await;
            return false;
        };

        self.finish_turn_abort(
            active_turn,
            reason,
            error,
            /*record_interrupted_turn_marker*/ true,
            publication,
        )
        .await;
        true
    }

    async fn take_named_active_turn(
        &self,
        turn_id: &str,
        reason: &TurnAbortReason,
    ) -> Option<ActiveTurn> {
        let mut active = self.active_turn.lock().await;
        let turn = &active.as_ref()?.task.as_ref()?.turn_context;
        if turn.sub_id != turn_id {
            return None;
        }
        if matches!(
            reason,
            TurnAbortReason::Interrupted | TurnAbortReason::BudgetLimited
        ) {
            self.mark_interrupted();
        }
        active.take()
    }

    pub(crate) async fn finish_turn_abort(
        self: &Arc<Self>,
        mut active_turn: ActiveTurn,
        reason: TurnAbortReason,
        error: Option<ErrorEvent>,
        record_interrupted_turn_marker: bool,
        publication: impl Future<Output = ()>,
    ) {
        let task = active_turn.task.take();
        if let Some(task) = task {
            self.handle_task_abort(
                task,
                reason.clone(),
                &active_turn,
                error,
                record_interrupted_turn_marker,
                publication,
            )
            .await;
        } else {
            publication.await;
        }
        // Let interrupted tasks observe cancellation before dropping pending approvals, or an
        // in-flight approval wait can surface as a model-visible rejection before TurnAborted.
        self.input_queue.clear_pending(&active_turn).await;

        if active_turn.finishing.is_some() {
            self.clear_taskless_turn(&active_turn.turn_state).await;
        }
        if reason == TurnAbortReason::Interrupted {
            self.maybe_start_turn_for_pending_work().await;
        }
    }

    /// Closes admission, or returns the regular turn's sampling state if a steer won the race.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "the final input check and task removal must be atomic with steer admission"
    )]
    pub(crate) async fn on_task_finished(
        self: &Arc<Self>,
        turn_context: Arc<TurnContext>,
        task_result: SessionTaskResult,
    ) -> Option<McpStartupRequirements> {
        let (regular_output, abort, task_error) = match task_result {
            Ok(output) => (output, None, None),
            Err(err) if ends_turn_as_interrupted(&err) => {
                let error: Option<ErrorEvent> = None;
                (None, Some((TurnAbortReason::Interrupted, error)), None)
            }
            Err(err) => {
                warn!(%err, "session task returned an unexpected error");
                (None, None, Some(err))
            }
        };
        // A late steer cannot reopen the stopped rollout after the turn loop has finished.
        let can_continue = regular_output.is_some()
            && turn_context.terminal_error.lock().await.is_none()
            && !self.work_budget().is_exhausted();
        let finishing = CancellationToken::new();
        let finish_recording = finishing.clone().drop_guard();
        let (
            turn_state,
            unadmitted_task,
            initial_input,
            outcome_handoff,
            slot_released,
            sampling_interrupted,
        ) = {
            let mut active = self.active_turn.lock().await;
            let active_turn = active.as_mut()?;
            if !Arc::ptr_eq(&active_turn.task.as_ref()?.turn_context, &turn_context) {
                return None;
            }
            let sampling_interrupted = active_turn
                .sampling_interrupt
                .as_ref()
                .is_some_and(SamplingInterrupt::is_requested);
            if can_continue && !sampling_interrupted {
                let state = active_turn.turn_state.lock().await;
                if state.accepts_mailbox_delivery_for_current_turn()
                    && !state.pending_input.is_empty()
                {
                    return regular_output.map(|output| output.mcp_startup_requirements);
                }
            }
            let task = active_turn.task.take()?;
            task.handle.detach();
            active_turn.finishing = Some(finishing);
            let initial_input = turn_context.take_initial_input();
            (
                Arc::clone(&active_turn.turn_state),
                (task._agent_execution_guard.is_none() && initial_input.is_some())
                    .then_some(task.task),
                initial_input,
                task.outcome_handoff,
                task.slot_released,
                sampling_interrupted,
            )
        };
        turn_context
            .turn_metadata_state
            .cancel_git_enrichment_task();
        let last_agent_message = regular_output.and_then(|output| output.last_agent_message);
        let pending_input = self
            .input_queue
            .take_pending_input_for_turn_state(turn_state.as_ref())
            .await;
        let (
            turn_had_memory_citation,
            turn_tool_calls,
            token_usage_at_turn_start,
            token_usage_by_model,
        ) = {
            let mut ts = turn_state.lock().await;
            (
                ts.has_memory_citation,
                ts.tool_calls,
                ts.token_usage_at_turn_start.clone(),
                std::mem::take(&mut ts.token_usage_by_model),
            )
        };
        let record_result = run_hooks_and_record_input_entries(
            self,
            &turn_context,
            &turn_context.capture_current_model_info(),
            initial_input.as_deref(),
            &pending_input,
            PersistContext::Standard,
        )
        .await;
        let recheck_deferred_mail = if !pending_input.is_empty()
            && can_continue
            && !sampling_interrupted
            && let Ok(recorded) = &record_result
            && let Some(sequence) = recorded.deferred_mail_sequence
        {
            self.mark_deferred_mail_for_wake(&turn_context, sequence)
                .await
        } else {
            false
        };
        self.reject_realtime_handoffs_for_turn(&turn_context.sub_id)
            .await;
        if let Some(task) = unadmitted_task {
            // The task never ran. Unwind setup such as entering review mode.
            task.abort(Arc::clone(self), Arc::clone(&turn_context))
                .await;
        }
        let stop_cause = {
            let terminal_error = turn_context.terminal_error.lock().await;
            abort
                .as_ref()
                .and_then(|(_, error)| error.as_ref())
                .and_then(|error| error.codex_error_info.clone())
                .or_else(|| task_error.as_ref().map(CodexErr::to_codex_protocol_error))
                .or_else(|| {
                    terminal_error
                        .as_ref()
                        .and_then(|error| error.codex_error_info.clone())
                })
                .filter(is_automatic_rollout_stop)
        };
        if sampling_interrupted
            && turn_context
                .config
                .features
                .enabled(Feature::CodeModeInterrupt)
        {
            // A cell can finish registering while its dispatch is being cancelled.
            self.services
                .code_mode_service
                .interrupt_active_cells()
                .await;
        }
        if sampling_interrupted || stop_cause.is_some() {
            self.record_interrupted_turn_history(&turn_context, stop_cause.as_ref())
                .await;
            self.flush_rollout_before_terminal_event().await;
        }
        drop(finish_recording);
        // A retry on the first error must start a new turn with the denied turn's input in history.
        for err in task_error.into_iter().chain(record_result.err()) {
            self.emit_turn_error_lifecycle(
                turn_context.as_ref(),
                err.to_codex_protocol_error(),
                err.details(),
            )
            .await;
            self.track_turn_codex_error(turn_context.as_ref(), &err);
            self.send_event(
                turn_context.as_ref(),
                EventMsg::Error(err.to_error_event(/*message_prefix*/ None)),
            )
            .await;
        }
        let turn_telemetry = &turn_context.session_telemetry;
        // Emit token usage metrics.
        {
            // TODO(jif): drop this
            let tmp_mem = (
                "tmp_mem_enabled",
                if self.enabled(Feature::MemoryTool) {
                    "true"
                } else {
                    "false"
                },
            );
            let network_proxy = self.services.network_proxy.load_full();
            let network_proxy_active = match network_proxy.as_ref() {
                Some(started_network_proxy) => {
                    match started_network_proxy.proxy().current_cfg().await {
                        Ok(config) => config.enabled,
                        Err(err) => {
                            warn!(
                                "failed to read managed network proxy state for turn metrics: {err:#}"
                            );
                            false
                        }
                    }
                }
                None => false,
            };
            emit_turn_network_proxy_metric(turn_telemetry, network_proxy_active, tmp_mem);
            turn_telemetry.histogram(
                TURN_TOOL_CALL_METRIC,
                i64::try_from(turn_tool_calls).unwrap_or(i64::MAX),
                &[tmp_mem],
            );
            let total_token_usage = self.total_token_usage().await.unwrap_or_default();
            let turn_token_usage = TokenUsage {
                input_tokens: (total_token_usage.input_tokens
                    - token_usage_at_turn_start.input_tokens)
                    .max(0),
                cached_input_tokens: (total_token_usage.cached_input_tokens
                    - token_usage_at_turn_start.cached_input_tokens)
                    .max(0),
                cache_write_input_tokens: (total_token_usage.cache_write_input_tokens
                    - token_usage_at_turn_start.cache_write_input_tokens)
                    .max(0),
                output_tokens: (total_token_usage.output_tokens
                    - token_usage_at_turn_start.output_tokens)
                    .max(0),
                reasoning_output_tokens: (total_token_usage.reasoning_output_tokens
                    - token_usage_at_turn_start.reasoning_output_tokens)
                    .max(0),
                total_tokens: (total_token_usage.total_tokens
                    - token_usage_at_turn_start.total_tokens)
                    .max(0),
                codex_rollout_budget_units: None,
            };
            let current_span = Span::current();
            current_span.record(
                "codex.turn.token_usage.input_tokens",
                turn_token_usage.input_tokens,
            );
            current_span.record(
                "codex.turn.token_usage.cached_input_tokens",
                turn_token_usage.cached_input(),
            );
            current_span.record(
                "codex.turn.token_usage.cache_write_input_tokens",
                turn_token_usage.cache_write_input_tokens,
            );
            current_span.record(
                "codex.turn.token_usage.non_cached_input_tokens",
                turn_token_usage.non_cached_input(),
            );
            current_span.record(
                "codex.turn.token_usage.output_tokens",
                turn_token_usage.output_tokens,
            );
            current_span.record(
                "codex.turn.token_usage.reasoning_output_tokens",
                turn_token_usage.reasoning_output_tokens,
            );
            current_span.record(
                "codex.turn.token_usage.total_tokens",
                turn_token_usage.total_tokens,
            );
            self.services
                .analytics_events_client
                .track_turn_token_usage(TurnTokenUsageFact {
                    turn_id: turn_context.sub_id.clone(),
                    thread_id: self.thread_id.to_string(),
                    token_usage: turn_token_usage,
                });
            token_usage_by_model.emit(turn_telemetry, tmp_mem);
        }
        emit_turn_memory_metric(
            turn_telemetry,
            turn_context.config.features.enabled(Feature::MemoryTool),
            turn_context.config.memories.use_memories,
            turn_had_memory_citation,
        );
        turn_telemetry.counter(
            TURN_UNIFIED_EXEC_RUNNING_PROCESSES_METRIC,
            i64::try_from(self.list_background_terminals().await.len()).unwrap_or(i64::MAX),
            &[],
        );
        let started_at = turn_context.turn_timing_state.started_at_unix_secs().await;
        let (completed_at, duration_ms, profile) = turn_context
            .turn_timing_state
            .complete_profile_and_duration_ms()
            .await;
        crate::turn_timing::record_terminal_turn_profile(self.thread_id, &turn_context, &profile);
        self.services
            .analytics_events_client
            .track_turn_profile(TurnProfileFact {
                turn_id: turn_context.sub_id.clone(),
                profile,
            });
        let idle_cause = if matches!(
            abort.as_ref().map(|(reason, _)| reason),
            Some(TurnAbortReason::Interrupted | TurnAbortReason::BudgetLimited)
        ) {
            ThreadIdleCause::Interrupted
        } else if abort.is_none() && turn_context.terminal_error.lock().await.is_some() {
            ThreadIdleCause::Failed
        } else {
            ThreadIdleCause::Completed
        };
        let event = if let Some((reason, error)) = abort {
            if reason == TurnAbortReason::Interrupted {
                run_turn_interrupt_hooks(self, &turn_context, &turn_state).await;
            }
            self.emit_turn_abort_lifecycle(reason.clone(), turn_context.extension_data.as_ref())
                .await;
            EventMsg::TurnAborted(TurnAbortedEvent {
                root_turn_id: Some(turn_context.root_turn_id()),
                turn_id: Some(turn_context.sub_id.clone()),
                client_turn_id: turn_context.client_turn_id.clone(),
                reason,
                error,
                started_at,
                completed_at,
                duration_ms,
            })
        } else {
            let time_to_first_token_ms = turn_context
                .turn_timing_state
                .time_to_first_token_ms()
                .await;
            let error = turn_context.terminal_error.lock().await.clone();
            self.emit_turn_stop_lifecycle(turn_context.extension_data.as_ref())
                .await;
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: Some(turn_context.root_turn_id()),
                turn_id: turn_context.sub_id.clone(),
                client_turn_id: turn_context.client_turn_id.clone(),
                last_agent_message,
                error,
                started_at,
                completed_at,
                duration_ms,
                time_to_first_token_ms,
            })
        };
        let private_guardian_completion =
            matches!(event, EventMsg::TurnComplete(_)) && self.is_private_guardian_reviewer().await;
        self.finish_turn_diff(&turn_context, &event).await;
        if !private_guardian_completion {
            self.send_event(turn_context.as_ref(), event.clone()).await;
        }

        let cleared_active_turn = self.clear_taskless_turn(&turn_state).await;
        drop(slot_released);
        if private_guardian_completion {
            // The parent can request another review as soon as it receives this event.
            self.send_event(turn_context.as_ref(), event).await;
        }
        drop(outcome_handoff);
        // A parent interrupt must not let an idle contributor restart the child.
        if cleared_active_turn && !sampling_interrupted {
            self.emit_thread_idle_lifecycle_if_idle(idle_cause).await;
        }
        // Private reviewers already queued or flushed the save before delivering the terminal event.
        // Other buffering writers still need a barrier for the terminal event.
        if !private_guardian_completion && let Err(err) = self.flush_rollout().await {
            warn!("failed to flush rollout after emitting terminal turn event: {err}");
        }
        if cleared_active_turn || recheck_deferred_mail {
            self.maybe_start_turn_for_pending_work().await;
        }
        None
    }

    async fn finish_turn_diff(&self, turn: &TurnContext, terminal_event: &EventMsg) {
        let tracker = turn.extension_data.remove::<Mutex<TurnDiffTracker>>();
        let (EventMsg::TurnComplete(_), Some(tracker)) = (terminal_event, tracker) else {
            return;
        };
        let (edits, unified_diff) = {
            let tracker = tracker.lock().await;
            (tracker.file_edits(), tracker.get_unified_diff())
        };
        if let Some(edits) = edits
            && let Some(thread) = &self.services.live_thread
            && let Some(send) = thread.file_edit_subscriber()
        {
            send(&turn.sub_id, edits);
        }
        if let Some(unified_diff) = unified_diff {
            self.send_event(turn, EventMsg::TurnDiff(TurnDiffEvent { unified_diff }))
                .await;
        }
    }

    fn take_active_turn(
        &self,
        mut active: MutexGuard<'_, Option<ActiveTurn>>,
        reason: &TurnAbortReason,
    ) -> Option<ActiveTurn> {
        if matches!(
            reason,
            TurnAbortReason::Interrupted | TurnAbortReason::BudgetLimited
        ) && active.as_ref().is_some_and(|turn| {
            turn.task.is_some()
                || (self.enabled(Feature::WakeOnAgentMessages) && turn.finishing.is_none())
        }) {
            // A message wake can reserve work before registering a task. Mark
            // it interrupted too, but leave a finishing turn's status intact
            // until its terminal event is persisted.
            self.mark_interrupted();
        }
        active.take()
    }

    pub(crate) async fn close_unified_exec_processes(&self) {
        self.services
            .unified_exec_manager
            .terminate_all_processes(/*graceful*/ true)
            .await;
    }

    pub(crate) async fn list_background_terminals(&self) -> Vec<BackgroundTerminalInfo> {
        self.services.unified_exec_manager.list_processes().await
    }

    pub(crate) async fn terminate_background_terminal(&self, process_id: i32) -> bool {
        self.services
            .unified_exec_manager
            .terminate_process(process_id)
            .await
    }

    async fn record_interrupted_turn_history(
        &self,
        turn_context: &TurnContext,
        cause: Option<&CodexErrorInfo>,
    ) {
        if let Some(marker) = interrupted_turn_history_marker(
            InterruptedTurnHistoryMarker::from_config_and_version(
                turn_context.config.as_ref(),
                turn_context.multi_agent_version,
            ),
            cause,
        ) {
            self.record_conversation_items(
                turn_context,
                turn_context.model_info(),
                std::slice::from_ref(&marker),
            )
            .await;
        }
    }

    async fn flush_rollout_before_terminal_event(&self) {
        // Clients may re-read the rollout as soon as they receive the terminal event.
        if let Err(err) = self.flush_rollout().await {
            warn!("failed to flush rollout before terminal event: {err}");
        }
    }

    /// Injection acknowledges queueing. After the task stops, save its mail
    /// before interruption or suspension discards the remaining input.
    pub(crate) async fn record_pending_agent_mail(&self, context: &TurnContext, turn: &ActiveTurn) {
        let model_info = context.capture_current_model_info();
        let mut remaining_input = Vec::new();
        for entry in self
            .input_queue
            .take_pending_input_for_turn_state(&turn.turn_state)
            .await
        {
            match entry {
                InputQueueEntry {
                    input: TurnInput::ResponseItem(item),
                    additional_context,
                } if matches!(item.item, ResponseItem::AgentMessage { .. }) => {
                    if let Some(additional_context) = additional_context {
                        record_delivered_additional_context(
                            self,
                            context,
                            &model_info,
                            &additional_context,
                        )
                        .await;
                    }
                    self.record_annotated_conversation_items(context, &model_info, vec![item])
                        .await;
                }
                entry => remaining_input.push(entry),
            }
        }
        // Existing cleanup requeues native terminal results from this input.
        self.input_queue
            .extend_pending_input_for_turn_state(&turn.turn_state, remaining_input)
            .await;
    }

    async fn handle_task_abort(
        self: &Arc<Self>,
        task: RunningTask,
        reason: TurnAbortReason,
        active_turn: &ActiveTurn,
        error: Option<ErrorEvent>,
        record_interrupted_turn_marker: bool,
        publication: impl Future<Output = ()>,
    ) {
        let turn_state = active_turn.turn_state.as_ref();
        let finish_recording = active_turn
            .finishing
            .clone()
            .map(CancellationToken::drop_guard);
        let sub_id = task.turn_context.sub_id.clone();
        if task.cancellation_token.is_cancelled() {
            drop(finish_recording);
            publication.await;
            self.emit_turn_abort_lifecycle(reason, task.turn_context.extension_data.as_ref())
                .await;
            return;
        }

        trace!(task_kind = ?task.kind, sub_id, "aborting running task");
        task.cancellation_token.cancel();
        let interrupt = async {
            if reason == TurnAbortReason::Interrupted
                && task
                    .turn_context
                    .config
                    .features
                    .enabled(Feature::CodeModeInterrupt)
            {
                self.services
                    .code_mode_service
                    .interrupt_active_cells()
                    .await;
            }
            task.turn_context
                .turn_metadata_state
                .cancel_git_enrichment_task();
        };
        // Publication can hold the writer the task needs to drain completed tool results.
        // Give the task its full grace period once that writer is available.
        tokio::join!(interrupt, publication);
        let mut handle = task.handle;
        let grace = Duration::from_millis(GRACEFULL_INTERRUPTION_TIMEOUT_MS);
        let joined = match tokio::time::timeout(grace, &mut handle).await {
            Ok(joined) => joined,
            Err(_) => {
                handle.abort();
                handle.await
            }
        };
        let session_task = task.task;
        // A task may finish normally between the deadline and the abort.
        if let Err(error) = joined {
            warn!(%error, "task {sub_id} did not finish gracefully");
            let reason = if error.is_cancelled() {
                IncompleteReason::ForcedTeardown
            } else {
                IncompleteReason::Unclassified
            };
            task.turn_context
                .turn_timing_state
                .invalidate_critical_path(&[reason]);
        }

        if let Err(error) = self
            .record_pending_initial_input(&task.turn_context, turn_state, Some(&reason))
            .await
        {
            self.send_event(
                &task.turn_context,
                EventMsg::Error(error.to_error_event(/*message_prefix*/ None)),
            )
            .await;
        }

        self.reject_realtime_handoffs_for_turn(&task.turn_context.sub_id)
            .await;

        session_task
            .abort(Arc::clone(self), Arc::clone(&task.turn_context))
            .await;

        if reason == TurnAbortReason::Interrupted {
            self.record_pending_agent_mail(&task.turn_context, active_turn)
                .await;
            if record_interrupted_turn_marker {
                self.record_interrupted_turn_history(
                    &task.turn_context,
                    error
                        .as_ref()
                        .and_then(|error| error.codex_error_info.as_ref()),
                )
                .await;
            }
            self.flush_rollout_before_terminal_event().await;
            drop(finish_recording);
            run_turn_interrupt_hooks(self, &task.turn_context, turn_state).await;
        }

        let started_at = task
            .turn_context
            .turn_timing_state
            .started_at_unix_secs()
            .await;
        let (completed_at, duration_ms, profile) = task
            .turn_context
            .turn_timing_state
            .complete_profile_and_duration_ms()
            .await;
        crate::turn_timing::record_terminal_turn_profile(
            self.thread_id,
            &task.turn_context,
            &profile,
        );
        self.services
            .analytics_events_client
            .track_turn_profile(TurnProfileFact {
                turn_id: task.turn_context.sub_id.clone(),
                profile,
            });
        self.emit_turn_abort_lifecycle(reason.clone(), task.turn_context.extension_data.as_ref())
            .await;
        let event = EventMsg::TurnAborted(TurnAbortedEvent {
            root_turn_id: Some(task.turn_context.root_turn_id()),
            turn_id: Some(task.turn_context.sub_id.clone()),
            client_turn_id: task.turn_context.client_turn_id.clone(),
            reason,
            error,
            started_at,
            completed_at,
            duration_ms,
        });
        self.finish_turn_diff(&task.turn_context, &event).await;
        self.send_event(task.turn_context.as_ref(), event).await;
        // Regular items were flushed before this terminal event was appended; buffering
        // thread writers may not flush it without another explicit barrier.
        if let Err(err) = self.flush_rollout().await {
            warn!("failed to flush rollout after emitting terminal turn event: {err}");
        }
    }
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
