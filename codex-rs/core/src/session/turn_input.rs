//! Handles reply-bearing turn-input operations.
//!
//! This is the one place Core decides whether submitted input starts a turn,
//! steers an active turn, or is rejected. It replies after that decision; it
//! does not wait for user-prompt hooks, updating the in-memory model context,
//! rollout persistence, or sampling.
//!
//! Persistent thread settings apply on Started and Steered. Turn start
//! options only update turn context on Started; input provenance follows each request.
//! Host shutdown admission is checked before reserving or starting a new turn.
//! Parent-delegated input and native child results finish admitted work during drain.
//! Other automatic starts remain gated.
//! Realtime drain refusals are returned to the fanout for ordered session teardown.
//! Sender evidence is read without the active-turn lock and bound to the accepted turn.

use super::TurnInput;
use super::UserInputMetadata;
use super::cyber_fallback;
use super::input_queue::InputQueueEntry;
use super::input_queue::SubmittedAdditionalContext;
use super::session::Session;
use super::session::SessionConfiguration;
use super::session::SessionSettingsUpdate;
use super::thread_settings;
use super::turn_context::NewTurnContextOptions;
use super::turn_context::TurnContext;
use crate::WithTurnExtensionData;
use crate::agent::helper_daybreak::turn::DaybreakTurnAdmission;
use crate::agent::helper_daybreak::turn::SavedProgramResolution;
use crate::context::ContextualUserFragment;
use crate::context::GuardianSenderMessages;
use crate::realtime_history::RealtimeHistoryState;
use crate::state::ActiveTurn;
use crate::state::RunningTurn;
use crate::state::TurnState;
use codex_extension_api::NativeRealtimeOrigin;
use codex_features::Feature;
use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_history::SenderUserMessages;
use codex_history::UserInputOrigin;
use codex_protocol::config_types::ModeKind;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AdditionalContextEntry;
use codex_protocol::protocol::AdditionalContextKind;
use codex_protocol::protocol::NonSteerableTurnKind;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::turn_input::AnnotatedResponseItem;
use codex_protocol::turn_input::NotSubmittedReason;
use codex_protocol::turn_input::ResponsesApiClientMetadataUpdate;
type SubmittedTurnInput = codex_protocol::turn_input::TurnInput<ResolvedUserInput>;
use codex_protocol::turn_input::TurnInputMode;
type TurnInputRequest = codex_protocol::turn_input::TurnInputRequest<ResolvedUserInput>;
use codex_protocol::turn_input::TurnInputSubmission;
use codex_protocol::turn_input::TurnStartOptions;
use codex_user_input::ResolvedUserInput;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Weak;
use tokio::sync::Mutex;

#[path = "turn_input_agent.rs"]
mod agent;

#[cfg(test)]
#[path = "turn_input_tests.rs"]
mod tests;

/// Keeps automatic wake admission alive until the reserved turn is registered.
pub(crate) struct PendingWorkTurnReservation {
    pub(crate) turn_state: Arc<tokio::sync::Mutex<TurnState>>,
    pub(crate) previous_options: TurnStartOptions,
    pub(crate) admission: Option<Box<dyn Send>>,
}

/// Why input is starting a turn; shared by admission and input delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TurnStartKind {
    User,
    Automatic,
    Recovery,
}

impl TurnStartKind {
    fn permits_mode(self, mode: ModeKind) -> bool {
        match self {
            Self::User | Self::Recovery => true,
            Self::Automatic => mode != ModeKind::Plan,
        }
    }

    /// Automatic work may neither leave an existing Plan mode nor enter it.
    fn permits_settings(
        self,
        current: &SessionConfiguration,
        proposed: &SessionConfiguration,
    ) -> bool {
        self.permits_mode(current.step_settings.collaboration_mode.mode)
            && self.permits_mode(proposed.step_settings.collaboration_mode.mode)
    }
}

/// Thread settings and start-only options prepared before Core knows whether
/// turn input starts or steers.
///
/// Thread settings are validated up front but only applied after Core accepts
/// the input. Start-only options are only consumed by `apply_started`.
struct PreparedTurnInputSettings {
    thread_settings_update: Option<SessionSettingsUpdate>,
    start_options: TurnStartOptions,
    idle_admission: Option<DaybreakTurnAdmission>,
}

impl PreparedTurnInputSettings {
    /// Validates turn-input settings without applying them so rejected input
    /// leaves the thread unchanged.
    async fn prepare(
        session: &Session,
        thread_settings: impl Into<WithTurnExtensionData<ThreadSettingsOverrides>>,
        start_options: TurnStartOptions,
    ) -> CodexResult<Self> {
        let thread_settings = thread_settings.into();
        let thread_settings_update = if thread_settings.request
            == ThreadSettingsOverrides::default()
            && thread_settings.turn_extension_init.is_none()
        {
            None
        } else {
            let updates = thread_settings::prepare_update(
                thread_settings,
                &session.services.selected_capability_roots,
            );
            session
                .preview_settings(&updates)
                .await
                .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?;
            Some(updates)
        };
        Ok(Self {
            thread_settings_update,
            start_options,
            idle_admission: None,
        })
    }

    /// Applies persistent settings and start-only options before creating a
    /// new turn context. Returns `None` if admission rejects the candidate,
    /// without committing its settings.
    async fn apply_started(
        self,
        session: &Arc<Session>,
        submission_id: String,
        kind: TurnStartKind,
    ) -> CodexResult<Option<Arc<TurnContext>>> {
        let TurnStartOptions {
            client_turn_id,
            inferred_workspace_kind,
            turn_trigger,
            final_output_json_schema,
            direct_only_tool_namespaces,
            service_tier,
            prompt_cache_ttl,
            parent_turn_id,
            initiating_agent_path,
            root_turn_id,
            cyber_access_program,
            // Only a live user offer can carry a retry request into a new turn.
            cyber_fallback: _,
            inherited_client_metadata,
        } = self.start_options;
        // Children inherit the queue trigger for attribution. Only the original
        // queued message carries a one-shot admission, including an unset choice.
        let queued_input = matches!(self.idle_admission, Some(DaybreakTurnAdmission::Queue(_)));
        let daybreak_admission = if kind == TurnStartKind::User && !queued_input {
            DaybreakTurnAdmission::for_helper(session)
        } else {
            self.idle_admission
        };
        let emit_thread_settings_applied = self.thread_settings_update.is_some();
        let _settings_guard = if emit_thread_settings_applied {
            Some(thread_settings::acquire_persistence_lock(session).await)
        } else {
            None
        };
        let mut updates = self.thread_settings_update.unwrap_or_default();
        updates.service_tier_for_turn = service_tier;

        let options = NewTurnContextOptions {
            client_turn_id,
            direct_only_tool_namespaces,
            final_output_json_schema,
            prompt_cache_ttl,
            cyber_access_program,
            daybreak_admission,
        };
        let turn_context = match kind {
            TurnStartKind::User | TurnStartKind::Recovery => Some(
                session
                    .new_turn_with_sub_id(submission_id.clone(), updates, options)
                    .await?,
            ),
            TurnStartKind::Automatic => {
                session
                    .new_turn_with_sub_id_if(
                        submission_id.clone(),
                        updates,
                        options,
                        |current, proposed| kind.permits_settings(current, proposed),
                    )
                    .await?
            }
        };
        let Some((turn_context, settings_snapshot)) = turn_context else {
            return Ok(None);
        };
        // Both queue dispatchers remove the item on Started. Reject it before
        // recording any input so the user can retry it with a compatible model.
        if queued_input
            && let Some(saved) = turn_context.extension_data.get::<SavedProgramResolution>()
        {
            saved.validate()?;
        }
        if kind == TurnStartKind::Recovery {
            // Recovered prompts are already in model history, but their live provenance
            // cannot be renewed. A later steer must not reinterpret the recovered input.
            super::InputOrigin::UNKNOWN.record(&turn_context);
        }
        turn_context
            .turn_metadata_state
            .update_responsesapi_client_metadata(ResponsesApiClientMetadataUpdate {
                replacement: Some(inherited_client_metadata),
                ..Default::default()
            });
        if let Some(kind) = inferred_workspace_kind {
            turn_context
                .turn_metadata_state
                .set_inferred_workspace_kind(kind);
        }
        if let Some(turn_trigger) = turn_trigger {
            turn_context
                .turn_metadata_state
                .set_turn_trigger(turn_trigger);
        }
        if emit_thread_settings_applied {
            thread_settings::emit_applied(session, submission_id, settings_snapshot).await;
        }
        if let Some(parent_turn_id) = parent_turn_id {
            if let Some(initiating_agent_path) = initiating_agent_path {
                turn_context
                    .turn_metadata_state
                    .set_initiating_agent_path(initiating_agent_path);
            }
            turn_context
                .turn_metadata_state
                .set_parent_turn_id(parent_turn_id);
        }
        if let Some(root_turn_id) = root_turn_id {
            turn_context
                .turn_metadata_state
                .set_root_turn_id(root_turn_id);
        }
        Ok(Some(turn_context))
    }

    /// Applies only persistent settings after steering succeeds. The active
    /// turn keeps its existing context; subsequent turns see the update.
    async fn apply_steered(self, session: &Session, submission_id: String) -> CodexResult<()> {
        let Some(thread_settings_update) = self.thread_settings_update else {
            return Ok(());
        };
        thread_settings::apply_update(session, submission_id, thread_settings_update)
            .await
            .map_err(|error| CodexErr::InvalidRequest(error.to_string()))
    }
}

#[cfg(test)]
pub(super) async fn handle(
    session: &Arc<Session>,
    request: impl Into<WithTurnExtensionData<TurnInputRequest>>,
    mode: TurnInputMode,
    submission_id: String,
) -> CodexResult<TurnInputSubmission> {
    admit(
        session,
        &tracing::Span::none(),
        request.into(),
        mode,
        submission_id,
        /*realtime_admission*/ None,
    )
    .await
}

#[derive(Clone, Copy)]
pub(super) struct RealtimeAdmission<'a> {
    pub(super) handoff_id: Option<uuid::Uuid>,
    pub(super) media_call_id: Option<&'a str>,
}

#[tracing::instrument(
    name = "codex.turn_input",
    level = "trace",
    skip_all,
    fields(conversation.id = %session.thread_id, turn.id)
)]
pub(super) async fn admit(
    session: &Arc<Session>,
    dispatch_span: &tracing::Span,
    request: WithTurnExtensionData<TurnInputRequest>,
    mode: TurnInputMode,
    submission_id: String,
    realtime_admission: Option<RealtimeAdmission<'_>>,
) -> CodexResult<TurnInputSubmission> {
    session.conversation.check_history_recovery()?;
    if request.request.start.service_tier.is_some()
        && let Some(reason) = crate::agent::host::service_tier_override_rejection(session)
    {
        return Err(CodexErr::InvalidRequest(reason.into()));
    }
    if let SubmittedTurnInput::ResponseItem(item)
    | SubmittedTurnInput::AnnotatedResponseItem(AnnotatedResponseItem { item, .. }) =
        &request.request.input
    {
        session.validate_injected_response_item(item)?;
    }
    // Native agent follow-ups do not use the request's additional context.
    if !(matches!(mode, TurnInputMode::StartOrSteer)
        && matches!(
            request.request.input,
            SubmittedTurnInput::InterAgentCommunication(_)
        ))
    {
        request
            .request
            .additional_context
            .iter()
            .flat_map(BTreeMap::values)
            .try_for_each(AdditionalContextEntry::validate)
            .map_err(|message| CodexErr::InvalidRequest(message.to_owned()))?;
    }
    let result = match mode {
        TurnInputMode::StartOrSteer => {
            start_or_steer(
                session,
                dispatch_span,
                request,
                /*expected_turn_id*/ None,
                submission_id,
                realtime_admission,
            )
            .await
        }
        TurnInputMode::StartIfIdle => {
            let kind = match &request.request.input {
                SubmittedTurnInput::UserInput { content, .. } if !content.is_empty() => {
                    TurnStartKind::User
                }
                SubmittedTurnInput::UserInput { .. }
                | SubmittedTurnInput::ResponseItem(_)
                | SubmittedTurnInput::AnnotatedResponseItem(_)
                | SubmittedTurnInput::InterAgentCommunication(_) => TurnStartKind::Automatic,
            };
            start_if_idle(
                session,
                request,
                submission_id,
                kind,
                /*expected_previous_turn_id*/ None,
                realtime_admission,
            )
            .await
        }
        TurnInputMode::ContinueIfIdle {
            expected_previous_turn_id,
        } => {
            let mut request = request;
            match &request.request.input {
                SubmittedTurnInput::ResponseItem(_)
                | SubmittedTurnInput::AnnotatedResponseItem(_) => {
                    request.request.start.client_turn_id = None;
                }
                SubmittedTurnInput::UserInput { content, .. } if content.is_empty() => {
                    request.request.start = session.agent_message_wake_options().await;
                }
                SubmittedTurnInput::UserInput { .. }
                | SubmittedTurnInput::InterAgentCommunication(_) => {
                    return Err(CodexErr::InvalidRequest(
                        "continuation requires internal response input or an empty wake"
                            .to_string(),
                    ));
                }
            }
            start_if_idle(
                session,
                request,
                submission_id,
                TurnStartKind::Recovery,
                Some(expected_previous_turn_id),
                realtime_admission,
            )
            .await
        }
        TurnInputMode::Steer { expected_turn_id } => {
            start_or_steer(
                session,
                dispatch_span,
                request,
                Some(expected_turn_id),
                submission_id,
                realtime_admission,
            )
            .await
        }
    };
    // Record the turn ID on the input span, including when it starts a new turn.
    if let Ok(
        TurnInputSubmission::Started { turn_id, .. } | TurnInputSubmission::Steered { turn_id, .. },
    ) = &result
    {
        tracing::Span::current().record("turn.id", turn_id);
    }
    result
}

#[tracing::instrument(
    name = "codex.turn_input",
    level = "trace",
    skip_all,
    fields(conversation.id = %session.thread_id, turn.id)
)]
pub(super) async fn handle_recovery(
    session: &Arc<Session>,
    thread_settings: impl Into<WithTurnExtensionData<ThreadSettingsOverrides>>,
    start_options: TurnStartOptions,
    submission_id: String,
) -> CodexResult<TurnInputSubmission> {
    session.conversation.check_history_recovery()?;
    let WithTurnExtensionData {
        request: thread_settings,
        turn_extension_init,
    } = thread_settings.into();
    let request = TurnInputRequest::user_input(Vec::new())
        .with_thread_settings(thread_settings)
        .on_start(start_options);
    let result = start_if_idle(
        session,
        WithTurnExtensionData {
            request,
            turn_extension_init,
        },
        submission_id,
        TurnStartKind::Recovery,
        /*expected_previous_turn_id*/ None,
        /*realtime_admission*/ None,
    )
    .await;
    if let Ok(TurnInputSubmission::Started { turn_id, .. }) = &result {
        tracing::Span::current().record("turn.id", turn_id);
    }
    result
}

fn take_input_metadata(
    ids: &codex_thread_context_ids::ThreadContextIds,
    request: &mut TurnInputRequest,
    realtime_admission: Option<RealtimeAdmission<'_>>,
) -> UserInputMetadata {
    const DICTATION_KEY: &str = "codex_app_used_dictation";
    // Capture provenance on this input before applying mutable turn metadata.
    let metadata = &mut request.responsesapi_client_metadata;
    let replacement = metadata
        .replacement
        .as_mut()
        .and_then(|map| map.remove(DICTATION_KEY));
    let patch = metadata
        .patch
        .as_mut()
        .and_then(|map| map.remove(DICTATION_KEY));
    let native_realtime_origin = match realtime_admission {
        Some(admission) => super::input_origin::voice_origin(admission.media_call_id),
        None if request.start.turn_trigger.as_deref() == Some("realtime") => {
            NativeRealtimeOrigin::Ambiguous
        }
        None => NativeRealtimeOrigin::Typed,
    };
    let realtime_handoff_id = realtime_admission.and_then(|admission| admission.handoff_id);
    let user_item_uuid = match &request.input {
        SubmittedTurnInput::UserInput { content, .. } if !content.is_empty() => {
            Some(realtime_handoff_id.unwrap_or_else(|| ids.next_turn_item_id()))
        }
        _ => None,
    };
    UserInputMetadata {
        native_realtime_origin,
        used_dictation: patch.or(replacement).and_then(|value| value.parse().ok()),
        origin: UserInputOrigin::from_turn_trigger(request.start.turn_trigger.as_deref()),
        user_item_uuid,
        realtime_handoff_id,
        extension_data: std::mem::take(&mut request.user_input_extension_data),
        ..Default::default()
    }
}

/// Keep the input with its settings and metadata until we decide where to send it.
struct TurnOffer {
    fallback: Option<cyber_fallback::Admission>,
    settings: PreparedTurnInputSettings,
    input: SubmittedTurnInput,
    sender: Option<GuardianSenderMessages>,
    metadata: UserInputMetadata,
    additional_context: Option<SubmittedAdditionalContext>,
    client: ResponsesApiClientMetadataUpdate,
}

impl TurnOffer {
    async fn prepare(
        session: &Session,
        request: WithTurnExtensionData<TurnInputRequest>,
        realtime: Option<RealtimeAdmission<'_>>,
    ) -> CodexResult<Self> {
        let WithTurnExtensionData {
            mut request,
            turn_extension_init,
        } = request;
        let fallback = cyber_fallback::Admission::capture(session, &mut request);
        let metadata = take_input_metadata(&session.context_ids, &mut request, realtime);
        let settings = PreparedTurnInputSettings::prepare(
            session,
            WithTurnExtensionData {
                request: request.thread_settings,
                turn_extension_init,
            },
            request.start,
        )
        .await?;
        let sender = capture_sender_user_messages(session, &mut request.input).await;
        Ok(Self {
            fallback,
            settings,
            input: request.input,
            sender,
            metadata,
            additional_context: request.additional_context.map(SubmittedAdditionalContext),
            client: request.responsesapi_client_metadata,
        })
    }

    fn check_steer(
        &self,
        running: &RunningTurn,
        expected_turn_id: Option<&str>,
    ) -> Result<(), NotSubmittedReason> {
        let active_turn_id = &running.turn_context.sub_id;

        if let Some(expected_turn_id) = expected_turn_id
            && expected_turn_id != active_turn_id
        {
            return Err(NotSubmittedReason::ExpectedTurnMismatch {
                expected: expected_turn_id.to_string(),
                actual: active_turn_id.clone(),
            });
        }

        match running.kind {
            crate::state::TurnKind::Regular => {}
            crate::state::TurnKind::Review => {
                return Err(NotSubmittedReason::ActiveTurnNotSteerable {
                    turn_kind: NonSteerableTurnKind::Review,
                });
            }
            crate::state::TurnKind::Compact => {
                return Err(NotSubmittedReason::ActiveTurnNotSteerable {
                    turn_kind: NonSteerableTurnKind::Compact,
                });
            }
        }

        if matches!(&self.input, SubmittedTurnInput::UserInput { content, .. } if content.is_empty())
        {
            return Err(NotSubmittedReason::EmptyInput);
        }
        // Compare JSON values directly instead of serialized schema text.
        // Value equality ignores object key order while preserving array and
        // scalar distinctions; broader JSON Schema equivalence is out of scope.
        if let Some(required_schema) = &self.settings.start_options.final_output_json_schema
            && running.turn_context.final_output_json_schema.as_ref() != Some(required_schema)
        {
            return Err(NotSubmittedReason::ActiveTurnOutputSchemaMismatch);
        }
        Ok(())
    }

    async fn start(
        self,
        session: &Arc<Session>,
        submission_id: String,
    ) -> CodexResult<TurnInputSubmission> {
        // MAv1 sends explicit input to spawned agents as part of an existing
        // parent's work. Client RPCs are gated separately by the host.
        let is_delegated_input = self.settings.start_options.parent_turn_id.is_some()
            && matches!(
                session
                    .state
                    .lock()
                    .await
                    .session_configuration
                    .session_source,
                SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
            );
        let _admission = if is_delegated_input {
            None
        } else {
            let Some(admission) = session.services.extensions.admit_turn_start() else {
                return Ok(TurnInputSubmission::NotSubmitted {
                    reason: NotSubmittedReason::ServerDraining,
                });
            };
            Some(admission)
        };
        let Some(turn_context) = self
            .settings
            .apply_started(session, submission_id, TurnStartKind::User)
            .await?
        else {
            unreachable!("explicit user input can enter Plan mode");
        };
        if is_delegated_input {
            // V1 delegates via user input, without a source response ID.
            turn_context.turn_metadata_state.sampling.mark_unknown();
        }
        turn_context
            .turn_metadata_state
            .apply_start_responsesapi_client_metadata(self.client);
        session
            .maybe_emit_model_warnings_for_turn(turn_context.as_ref())
            .await;
        if let Some(fallback) = self.fallback {
            turn_context.extension_data.insert(fallback);
        }
        if let Some(context) = self.additional_context {
            turn_context.extension_data.insert(context);
        }
        let mut initial_input = Vec::new();
        if !matches!(&self.input, SubmittedTurnInput::UserInput { content, .. } if content.is_empty())
        {
            initial_input.push(
                pending_turn_input(
                    session,
                    self.input,
                    self.sender.as_ref(),
                    &turn_context.sub_id,
                    self.metadata,
                )
                .await,
            );
        }
        Ok(session.spawn_agent_turn(turn_context, initial_input).await)
    }
}

async fn start_or_steer(
    session: &Arc<Session>,
    dispatch_span: &tracing::Span,
    request: WithTurnExtensionData<TurnInputRequest>,
    expected_turn_id: Option<String>,
    submission_id: String,
    realtime_admission: Option<RealtimeAdmission<'_>>,
) -> CodexResult<TurnInputSubmission> {
    match &request.request.input {
        SubmittedTurnInput::UserInput { .. } => {}
        _ if expected_turn_id.is_some() => {
            return Err(CodexErr::InvalidRequest(
                "only user input can steer a turn".to_string(),
            ));
        }
        SubmittedTurnInput::InterAgentCommunication(_) => {
            return agent::submit(session, request, submission_id).await;
        }
        SubmittedTurnInput::ResponseItem(ResponseItem::FunctionCallOutput {
            call_id: None,
            ..
        })
        | SubmittedTurnInput::AnnotatedResponseItem(AnnotatedResponseItem {
            item: ResponseItem::FunctionCallOutput { call_id: None, .. },
            ..
        }) => {}
        _ => {
            return Err(CodexErr::InvalidRequest(
                "only user input, agent messages, or standalone function-call outputs \
                 can start or steer a turn"
                    .to_string(),
            ));
        }
    }
    let offer = TurnOffer::prepare(session, request, realtime_admission).await?;
    session
        .admit_offer(
            offer,
            dispatch_span,
            expected_turn_id.as_deref(),
            submission_id,
        )
        .await
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "the previous turn check and idle reservation must be atomic"
)]
async fn start_if_idle(
    session: &Arc<Session>,
    request: WithTurnExtensionData<TurnInputRequest>,
    submission_id: String,
    kind: TurnStartKind,
    expected_previous_turn_id: Option<String>,
    realtime_admission: Option<RealtimeAdmission<'_>>,
) -> CodexResult<TurnInputSubmission> {
    let WithTurnExtensionData {
        mut request,
        mut turn_extension_init,
    } = request;
    // Goals and queued messages supply a private one-shot attachment. Consume it
    // without replacing the host's persistent turn defaults.
    let idle_admission = turn_extension_init
        .as_ref()
        .and_then(codex_extension_api::ExtensionDataInit::get::<DaybreakTurnAdmission>);
    if idle_admission.is_some() {
        turn_extension_init = None;
    }
    let input_metadata =
        take_input_metadata(&session.context_ids, &mut request, realtime_admission);
    let TurnInputRequest {
        mut input,
        thread_settings,
        start,
        additional_context,
        responsesapi_client_metadata,
        ..
    } = request;
    let recovering = kind == TurnStartKind::Recovery && expected_previous_turn_id.is_none();
    if expected_previous_turn_id.is_none() && session.input_queue.has_trigger_turn_mailbox_items() {
        return Ok(TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::PendingTriggerTurn,
        });
    }
    // Preserve current-Plan rejection before reservation and settings errors.
    // The commit-time decision also checks the proposed mode.
    if kind == TurnStartKind::Automatic
        && !kind.permits_mode(session.collaboration_mode().await.mode)
    {
        return Ok(TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::PlanMode,
        });
    }

    let _admission = session.services.extensions.admit_turn_start();
    // A one-shot review delegate completes its already-running parent's work.
    // Its explicit input carries parent lineage; automatic starts do not qualify.
    if _admission.is_none()
        && !(kind == TurnStartKind::User
            && start.parent_turn_id.is_some()
            && matches!(
                session
                    .state
                    .lock()
                    .await
                    .session_configuration
                    .session_source,
                SessionSource::SubAgent(SubAgentSource::Review)
            ))
    {
        return Ok(TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::ServerDraining,
        });
    }

    let turn_state = {
        let mut active_turn = session.active_turn.lock().await;
        if let Some(expected) = expected_previous_turn_id {
            let state = session.state.lock().await;
            // A registered successor already owns this work, even if it is still running.
            // An unregistered reservation can still fail to start and must be retried.
            if state.last_started_turn_id.as_ref() != Some(&expected)
                && (state.last_started_turn_id.is_some() || active_turn.is_none())
            {
                return Ok(TurnInputSubmission::NotSubmitted {
                    reason: NotSubmittedReason::Superseded,
                });
            }
        }
        if active_turn.is_some() {
            return Ok(TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::NotIdle,
            });
        }
        // Idle observers can retry a failed turn. Check before reserving so a permanent
        // stop cannot create a loop of new turns that never reach the provider.
        if kind != TurnStartKind::User {
            session.check_rollout_budget()?;
        }
        let active_turn = active_turn.get_or_insert_with(ActiveTurn::default);
        Arc::clone(&active_turn.turn_state)
    };

    if session.input_queue.has_trigger_turn_mailbox_items() {
        session.clear_inactive_turn(&turn_state).await;
        session.maybe_start_turn_for_pending_work().await;
        return Ok(TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::PendingTriggerTurn,
        });
    }

    let mut settings = match PreparedTurnInputSettings::prepare(
        session,
        WithTurnExtensionData {
            request: thread_settings,
            turn_extension_init,
        },
        start,
    )
    .await
    {
        Ok(settings) => settings,
        Err(error) => {
            session.clear_inactive_turn(&turn_state).await;
            return Err(error);
        }
    };
    settings.idle_admission = idle_admission
        .map(Arc::unwrap_or_clone)
        .filter(|admission| {
            matches!(
                (kind, admission),
                (TurnStartKind::Automatic, DaybreakTurnAdmission::Goal(_))
                    | (TurnStartKind::User, DaybreakTurnAdmission::Queue(_))
            )
        });
    let turn_context = match settings
        .apply_started(session, submission_id.clone(), kind)
        .await
    {
        Ok(Some(turn_context)) => turn_context,
        Ok(None) => {
            session.clear_inactive_turn(&turn_state).await;
            return Ok(TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::PlanMode,
            });
        }
        Err(error) => {
            session.clear_inactive_turn(&turn_state).await;
            return Err(error);
        }
    };
    // Only recovery reuses a turn ID. ContinueIfIdle starts a fresh chain.
    if recovering {
        turn_context.turn_metadata_state.sampling.mark_unknown();
        if session.enabled(Feature::AdditionalContextGetter)
            && let Some(snapshot) = session.state.lock().await.history.world_state_baseline()
        {
            snapshot.restore_deferred_values(session.thread_id(), &turn_context);
        }
    }
    turn_context
        .turn_metadata_state
        .apply_start_responsesapi_client_metadata(responsesapi_client_metadata);
    session
        .maybe_emit_model_warnings_for_turn(turn_context.as_ref())
        .await;

    let mut additional_context = additional_context.map(SubmittedAdditionalContext);
    let mut initial_input = Vec::new();
    let mut queued = None;
    let sender_messages = capture_sender_user_messages(session, &mut input).await;
    match kind {
        TurnStartKind::User => {
            session.clear_connector_selection().await;
            initial_input.push(
                pending_turn_input(
                    session,
                    input,
                    sender_messages.as_ref(),
                    &turn_context.sub_id,
                    input_metadata,
                )
                .await,
            );
        }
        TurnStartKind::Automatic | TurnStartKind::Recovery => {
            // Empty automatic user input resumes sampling without a new message.
            if !matches!(&input, SubmittedTurnInput::UserInput { .. }) {
                // Automatic turns drain their queued input before sampling. Keep the
                // context and the input it describes together for the first request.
                queued = Some(Box::new(InputQueueEntry {
                    input: pending_turn_input(
                        session,
                        input,
                        sender_messages.as_ref(),
                        &turn_context.sub_id,
                        input_metadata,
                    )
                    .await,
                    additional_context: additional_context.take(),
                    is_initial_submission: !recovering,
                }));
            }
        }
    }
    if let Some(context) = additional_context {
        turn_context.extension_data.insert(context);
    }
    Ok(session
        .start_reserved_turn(turn_context, &turn_state, initial_input, queued)
        .await)
}

impl Session {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "deliver context atomically to its originating turn"
    )]
    pub(crate) async fn inject_untrusted_context_for_turn(
        &self,
        turn_id: &str,
        key: &str,
        value: String,
    ) {
        let active = self.active_turn.lock().await;
        let Some(running) = active
            .as_ref()
            .and_then(ActiveTurn::running)
            .filter(|running| running.turn_context.sub_id == turn_id)
        else {
            return;
        };
        let context = SubmittedAdditionalContext(BTreeMap::from([(
            key.to_owned(),
            AdditionalContextEntry::new(value, AdditionalContextKind::Untrusted),
        )]));
        // Tool-produced context belongs after tool results and before the next prompt.
        running
            .turn_context
            .extension_data
            .get_or_init(super::turn_recording::PendingToolContext::default)
            .lock()
            .await
            .push(context);
    }

    /// Called under the active-turn lock when registering a task (or a realtime transcript turn).
    pub(crate) async fn record_started_turn(
        &self,
        turn_id: &str,
        attribution: Option<codex_history::TurnAttribution>,
    ) {
        let mut state = self.state.lock().await;
        state.last_started_turn_id = Some(turn_id.to_owned());
        if let Some(attribution) = attribution {
            state.pending_recorded_mail_sequence = 0;
            state.turn_attribution = Some(attribution);
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "The admission lock keeps the previous turn stable while capturing its attribution."
    )]
    pub(crate) async fn reserve_pending_work_turn(&self) -> Option<PendingWorkTurnReservation> {
        let mut active_turn = self.active_turn.lock().await;
        if active_turn.is_some() || self.turn_starts_closed() {
            return None;
        }
        let from_recorded_mail = !self.input_queue.has_pending_mailbox_items();
        if from_recorded_mail {
            let mut state = self.state.lock().await;
            // An intervening turn may already have sampled the durable injection.
            if state.pending_recorded_mail_sequence == 0
                || state.pending_recorded_mail_sequence
                    <= crate::context_manager::sampled_through(state.history.annotated_items())
            {
                state.pending_recorded_mail_sequence = 0;
                return None;
            }
        }
        let has_trigger_turn = self.input_queue.has_trigger_turn_mailbox_items();
        if !has_trigger_turn
            && !self.has_outstanding_durable_sleep()
            && !self.should_wake_on_agent_messages().await
        {
            return None;
        }
        // Triggered mail and durable sleep bypass start_if_idle. Leave their mail
        // pending rather than consuming it to start a turn that the work gate will refuse.
        if let Err(error) = self.check_rollout_budget() {
            tracing::debug!(%error, "rollout budget stopped a pending-work wake");
            return None;
        }
        // Explicit follow-ups and terminal child results finish already-admitted work.
        // Ordinary messages still need admission, even when their writes are tracked.
        let admission = if has_trigger_turn
            || self
                .input_queue
                .has_mailbox_items_matching(crate::PendingAgentMessage::is_terminal_result)
        {
            None
        } else {
            Some(self.services.extensions.admit_turn_start()?)
        };
        let active_turn = active_turn.insert(ActiveTurn::default());
        active_turn.from_recorded_mail = from_recorded_mail;
        let previous_options = if has_trigger_turn {
            Default::default()
        } else {
            self.agent_message_wake_options().await
        };
        Some(PendingWorkTurnReservation {
            turn_state: Arc::clone(&active_turn.turn_state),
            previous_options,
            admission,
        })
    }

    async fn agent_message_wake_options(&self) -> TurnStartOptions {
        let state = self.state.lock().await;
        let mut options = state
            .turn_attribution
            .as_ref()
            .map(codex_history::TurnAttribution::start_options)
            .unwrap_or_default();
        options.cyber_access_program = state
            .reference_context_item()
            .and_then(|context| context.cyber_access_program);
        options
    }

    /// Revalidates a reserved wake and selects its settings before any mail is consumed.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "capture wake settings and cancel rejected reservations under the admission lock"
    )]
    pub(crate) async fn pending_work_turn_configuration(
        &self,
        turn_state: &Arc<tokio::sync::Mutex<TurnState>>,
    ) -> Option<SessionConfiguration> {
        // Discovery can outlive an interrupt or a settings update. Keep cancellation
        // atomic with admission so newly arriving mail can retry a rejected wake.
        let mut active = self.active_turn.lock().await;
        if active
            .as_ref()
            .is_none_or(|turn| !Arc::ptr_eq(&turn.turn_state, turn_state))
        {
            return None;
        }
        let has_trigger_turn = self.input_queue.has_trigger_turn_mailbox_items();
        let state = self.state.lock().await;
        let configuration = &state.session_configuration;
        if (self.enabled(Feature::WakeOnAgentMessages)
            && !has_trigger_turn
            && !self.has_outstanding_durable_sleep()
            && !TurnStartKind::Automatic
                .permits_mode(configuration.step_settings.collaboration_mode.mode))
            || configuration
                .step_settings
                .validate(&configuration.step_settings_constraints(&configuration.environments))
                .is_err()
        {
            *active = None;
            return None;
        }
        Some(configuration.clone())
    }

    pub(crate) async fn should_wake_on_agent_messages(&self) -> bool {
        if !self.features.enabled(Feature::WakeOnAgentMessages) || self.is_interrupted() {
            return false;
        }

        let state = self.state.lock().await;
        let config = &state.session_configuration;
        !config.session_source.is_non_root_agent()
            && TurnStartKind::Automatic.permits_mode(config.step_settings.collaboration_mode.mode)
    }

    pub(crate) async fn clear_inactive_turn(
        &self,
        turn_state: &Arc<tokio::sync::Mutex<TurnState>>,
    ) -> bool {
        let mut active_turn_guard = self.active_turn.lock().await;
        if let Some(active_turn) = active_turn_guard.as_ref()
            && active_turn.running().is_none()
            && Arc::ptr_eq(&active_turn.turn_state, turn_state)
        {
            let removed = active_turn_guard.take();
            drop(active_turn_guard);
            drop(removed);
            true
        } else {
            false
        }
    }

    async fn admit_offer(
        self: &Arc<Self>,
        mut offer: TurnOffer,
        dispatch_span: &tracing::Span,
        expected_turn_id: Option<&str>,
        submission_id: String,
    ) -> CodexResult<TurnInputSubmission> {
        let reject = |reason| Ok(TurnInputSubmission::NotSubmitted { reason });
        enum Pending {
            Start,
            Interrupt(tokio_util::sync::CancellationToken),
            Prepare {
                turn_id: String,
                slot: Weak<Mutex<TurnState>>,
            },
        }

        // Input ordering can wait for persistence. Keep the offer intact until
        // we can commit to the same running turn, even if its turn ID is reused.
        let mut prepared = None;
        let (settings, accepted) = loop {
            let next = {
                // Only a realtime handoff needs a second lock at commit. Ordinary
                // submissions should never wait for an unrelated publisher.
                let (mut active, mut realtime) = if let Some(history) = &self.realtime_history
                    && prepared.is_some()
                    && offer.metadata.realtime_handoff_id.is_some()
                {
                    let (active, history) = self.lock_active_with(history).await;
                    (active, Some(history))
                } else {
                    (self.active_turn.lock().await, None)
                };
                let slot = active.as_ref().map(|turn| Arc::downgrade(&turn.turn_state));
                if let Some(interrupt) = active
                    .as_ref()
                    .and_then(|turn| turn.sampling_interrupt.as_ref())
                    .filter(|interrupt| interrupt.is_requested())
                {
                    if expected_turn_id.is_some() {
                        return reject(NotSubmittedReason::NoActiveTurn);
                    }
                    Pending::Interrupt(interrupt.finished.clone())
                } else if let Some(slot) = slot
                    && let Some(running) = active.as_mut().and_then(ActiveTurn::running_mut)
                {
                    if let Err(reason) = offer.check_steer(running, expected_turn_id) {
                        return reject(reason);
                    }
                    if let Some((_, input)) = prepared
                        .take()
                        .filter(|(target, _)| Weak::ptr_eq(target, &slot))
                    {
                        break self.commit_steer(
                            running,
                            offer,
                            input,
                            realtime.as_deref_mut(),
                            dispatch_span,
                        )?;
                    }
                    if cyber_fallback::is_retrying(&running.turn_context) {
                        return Err(cyber_fallback::steer_error());
                    }
                    Pending::Prepare {
                        turn_id: running.turn_context.sub_id.clone(),
                        slot,
                    }
                } else if expected_turn_id.is_some() {
                    return reject(NotSubmittedReason::NoActiveTurn);
                } else {
                    Pending::Start
                }
            };
            match next {
                Pending::Start => return offer.start(self, submission_id).await,
                Pending::Interrupt(finished) => {
                    // Start a new turn only after the old terminal event is published.
                    tokio::select! {
                        () = finished.cancelled() => {}
                        () = self.services.local_agent_runtime.shutdown.cancelled() => return reject(NotSubmittedReason::ServerDraining),
                    }
                }
                Pending::Prepare { turn_id, slot } => {
                    let input = if matches!(offer.input, SubmittedTurnInput::UserInput { .. }) {
                        offer.metadata.acceptance_order =
                            Some(self.reserve_user_input_order().await);
                        None
                    } else {
                        Some(
                            pending_turn_input(
                                self,
                                offer.input.clone(),
                                offer.sender.as_ref(),
                                &turn_id,
                                offer.metadata.clone(),
                            )
                            .await,
                        )
                    };
                    prepared = Some((slot, input));
                }
            }
        };
        settings.apply_steered(self, submission_id).await?;
        Ok(accepted)
    }

    /// Publish the input, metadata and handoff together while the turn is locked.
    fn commit_steer(
        &self,
        running: &mut RunningTurn,
        offer: TurnOffer,
        pending: Option<TurnInput>,
        realtime: Option<&mut RealtimeHistoryState>,
        dispatch_span: &tracing::Span,
    ) -> CodexResult<(PreparedTurnInputSettings, TurnInputSubmission)> {
        let active_turn_id = &running.turn_context.sub_id;
        // Disarm recovery only when the steer and its metadata can commit.
        cyber_fallback::before_steer(&running.turn_context)
            .map_err(|_| cyber_fallback::steer_error())?;
        running
            .turn_context
            .turn_metadata_state
            .update_responsesapi_client_metadata(offer.client);
        let user_item_uuid = offer.metadata.user_item_uuid;
        let mut input = match offer.input {
            SubmittedTurnInput::UserInput { content, client_id } => TurnInput::UserInput {
                content,
                client_id,
                metadata: offer.metadata,
            },
            _ => pending
                .unwrap_or_else(|| unreachable!("non-user steers are prepared before publication")),
        };
        // The first visible item can be a steer when a turn starts with context alone.
        // Keep the sender's output kind but never promote this delivery to the opener.
        if let TurnInput::FunctionCallOutput { is_steer, .. } = &mut input {
            *is_steer = true;
        }
        if let Some(realtime) = realtime
            && let TurnInput::UserInput { metadata, .. } = &input
            && let Some(id) = metadata.realtime_handoff_id
        {
            realtime.bind_handoff_to_turn(id, active_turn_id);
        }
        let user_steer =
            matches!(&input, TurnInput::UserInput { metadata, .. } if metadata.origin.is_user());
        let queue = &mut running.pending_input;
        // Keep the steer and its delivery hold in the same batch, even if
        // verification opens after the message arrives.
        if user_steer {
            queue.queued_steer = Some(
                self.services
                    .elicitations
                    .on_user_steer(&running.turn_context.retained_prompts),
            );
        }
        self.input_queue.enqueue_and_notify(
            queue,
            [InputQueueEntry {
                input,
                additional_context: offer.additional_context,
                is_initial_submission: false,
            }],
        );
        if let Some(link) = running.span_link.clone() {
            link.add_to(dispatch_span);
        }
        let accepted = TurnInputSubmission::Steered {
            user_item_uuid,
            turn_id: active_turn_id.clone(),
            root_turn_id: running.turn_context.root_turn_id(),
        };
        Ok((offer.settings, accepted))
    }
}

async fn capture_sender_user_messages(
    session: &Session,
    input: &mut SubmittedTurnInput,
) -> Option<GuardianSenderMessages> {
    let (SubmittedTurnInput::ResponseItem(item)
    | SubmittedTurnInput::AnnotatedResponseItem(AnnotatedResponseItem { item, .. })) = input
    else {
        return None;
    };
    if !matches!(item, ResponseItem::FunctionCallOutput { call_id: None, .. }) {
        return None;
    }
    session.assign_missing_response_item_id(item);
    session
        .services
        .local_agent_runtime
        .capture_sender_user_messages(item, session.thread_id)
        .await
}

async fn pending_turn_input(
    session: &Session,
    input: SubmittedTurnInput,
    sender_messages: Option<&GuardianSenderMessages>,
    turn_id: &str,
    input_metadata: UserInputMetadata,
) -> TurnInput {
    let (retain, kind) = match &input {
        SubmittedTurnInput::AnnotatedResponseItem(input) => {
            (input.annotations.retain, input.annotations.kind)
        }
        _ => (false, None),
    };
    match input {
        SubmittedTurnInput::UserInput { content, client_id } => TurnInput::UserInput {
            content,
            client_id,
            metadata: super::UserInputMetadata {
                acceptance_order: Some(session.reserve_user_input_order().await),
                ..input_metadata
            },
        },
        SubmittedTurnInput::ResponseItem(item)
        | SubmittedTurnInput::AnnotatedResponseItem(AnnotatedResponseItem { item, .. })
            if matches!(
                &item,
                ResponseItem::FunctionCallOutput { call_id: None, .. }
            ) =>
        {
            let mut metadata = if let Some(fragment) = sender_messages {
                let config = session.get_config().await;
                let text = if let Some(budget) = &config.guardian_sync_elastic_budget {
                    fragment.render_elastic(budget)
                } else {
                    const FIXED_SENDER_CONTEXT_BYTES: usize = 3_600;
                    let text = fragment.render().into_text().unwrap_or_default();
                    if text.len() <= FIXED_SENDER_CONTEXT_BYTES {
                        text
                    } else {
                        "Host: Sender context exceeds the evidence budget. Do not infer permission from missing evidence.\n".to_owned()
                    }
                };
                let mut messages = SenderUserMessages {
                    receiver_turn_id: turn_id.to_owned(),
                    receiver_message_id: fragment.delivery.clone(),
                    text,
                };
                messages.bound();
                Some(CodexHarnessMetadata {
                    user_input_order: Some(session.reserve_user_input_order().await),
                    sender_user_messages: Some(Box::new(messages)),
                    ..Default::default()
                })
            } else {
                None
            };
            if retain
                && session.enabled(Feature::RetainClientToolOutputs)
                && matches!(item, ResponseItem::FunctionCallOutput { name: Some(_), .. })
            {
                metadata.get_or_insert_default().retain_across_windows = Some(true);
            }
            TurnInput::FunctionCallOutput {
                item: ResponseItemEnvelope { item, metadata },
                kind,
                is_steer: false,
            }
        }
        SubmittedTurnInput::ResponseItem(item)
        | SubmittedTurnInput::AnnotatedResponseItem(AnnotatedResponseItem { item, .. }) => {
            TurnInput::ResponseItem(item.into())
        }
        SubmittedTurnInput::InterAgentCommunication(communication) => {
            TurnInput::InterAgentCommunication(communication.into())
        }
    }
}
