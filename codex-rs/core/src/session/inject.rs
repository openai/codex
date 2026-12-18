//! Records client injections and preserves their existing active-turn delivery.

use super::DurableRecord;
use super::HistorySource;
use super::InputOrigin;
use super::TurnInput as PendingTurnInput;
use super::session::Session;
use super::step_context::StepContext;
use super::turn_context::TurnContext;
use crate::agent::host::AgentRuntimeServices;
use crate::state::ActiveTurn;
use codex_features::Feature;
use codex_history::ResponseItemEnvelope;
use codex_protocol::AgentPath;
use codex_protocol::SessionId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::MultiAgentVersion;
use codex_thread_store::PersistContext;
use std::collections::HashSet;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Native queue-only delivery accepts only ordinary plaintext agent messages.
pub(crate) fn plaintext_agent_messages<'a>(
    items: impl IntoIterator<Item = &'a ResponseItem>,
) -> Option<Vec<InterAgentCommunication>> {
    items
        .into_iter()
        .map(|item| {
            let ResponseItem::AgentMessage {
                id,
                author,
                recipient,
                content,
                internal_chat_message_metadata_passthrough,
            } = item
            else {
                return None;
            };
            let [AgentMessageInputContent::InputText { text }] = content.as_slice() else {
                return None;
            };
            Some(InterAgentCommunication {
                id: id.clone(),
                author: AgentPath::try_from(author.as_str()).ok()?,
                recipient: AgentPath::try_from(recipient.as_str()).ok()?,
                other_recipients: Vec::new(),
                content: text.clone(),
                encrypted_content: None,
                internal_chat_message_metadata_passthrough:
                    internal_chat_message_metadata_passthrough.clone(),
                trigger_turn: false,
            })
        })
        .collect()
}

impl Session {
    pub(crate) fn validate_injected_response_item(&self, item: &ResponseItem) -> CodexResult<()> {
        Self::validate_item_for_injection(item, &self.tool_policy)
    }

    pub(super) fn validate_item_for_injection(
        item: &ResponseItem,
        tool_policy: &codex_extension_api::ToolPolicy,
    ) -> CodexResult<()> {
        if tool_policy.dynamic_tools_only
            && matches!(
                item,
                ResponseItem::AdditionalTools { .. } | ResponseItem::ToolSearchOutput { .. }
            )
        {
            return Err(CodexErr::InvalidRequest(
                "Cannot inject tool declarations into a fixed tool catalog".into(),
            ));
        }
        if item.file_audio_ids().next().is_some() {
            return Err(CodexErr::InvalidRequest(
                "Uploaded audio files must be submitted as turn input.".to_string(),
            ));
        }
        Ok(())
    }

    fn hosted_mail_can_wake_root(&self) -> bool {
        // Hosted children share the root's session ID without native lineage.
        matches!(&self.agent_runtime, AgentRuntimeServices::Host(_))
            && self.session_id() == SessionId::from(self.thread_id())
            && (self.enabled(Feature::WakeOnAgentMessages) || self.has_outstanding_durable_sleep())
    }

    /// Record the reply's own sequence and return whether a completed replacement
    /// may have checked for pending work before this reply was recorded.
    pub(crate) async fn mark_deferred_mail_for_wake(
        &self,
        turn: &TurnContext,
        recorded_through: u64,
    ) -> bool {
        if !turn.session_source.is_non_root_agent() && self.hosted_mail_can_wake_root() {
            let mut state = self.state.lock().await;
            state.pending_recorded_mail_sequence =
                state.pending_recorded_mail_sequence.max(recorded_through);
            // Check before this turn publishes its own completion. An interrupt
            // also releases the slot, but must not restart the parent.
            matches!(*self.agent_status.borrow(), AgentStatus::Completed(_))
                && state
                    .turn_attribution
                    .as_ref()
                    .is_some_and(|latest| latest.turn_id != turn.sub_id)
        } else {
            false
        }
    }

    /// Seal idle input before exposing its wake to the ordinary mailbox scheduler.
    pub(crate) async fn checkpoint_client_injection(
        self: &Arc<Self>,
        recorded_mail: Option<u64>,
    ) -> std::io::Result<()> {
        self.try_ensure_rollout_materialized(PersistContext::ThreadPreparation)
            .await?;
        if let Some(recorded_through) = recorded_mail.filter(|sequence| *sequence > 0) {
            let eligible = if self.get_config().await.multi_agent_v2.disable_native_tools {
                self.hosted_mail_can_wake_root()
            } else {
                self.multi_agent_version()
                    .is_some_and(MultiAgentVersion::uses_v2_runtime)
            };
            if !eligible {
                return Ok(());
            }
            {
                let mut state = self.state.lock().await;
                if state
                    .session_configuration
                    .session_source
                    .is_non_root_agent()
                {
                    return Ok(());
                }
                state.pending_recorded_mail_sequence =
                    state.pending_recorded_mail_sequence.max(recorded_through);
            }
            self.maybe_start_turn_for_pending_work().await;
        }
        Ok(())
    }

    /// History injection can precede the first turn. Capture full initial context
    /// only when the thread has no reference context, including after compaction.
    pub(crate) async fn history_injection_context(
        self: &Arc<Self>,
    ) -> CodexResult<Arc<TurnContext>> {
        self.conversation.check_history_recovery()?;
        if self.reference_context_item().await.is_some() {
            let turn = self.new_inject_items_context().await;
            // Compaction can clear the baseline while we build this context.
            // Rebuilding initial context requires a full skills snapshot.
            if self.reference_context_item().await.is_some() {
                return Ok(turn);
            }
        }
        let turn = self.new_default_turn().await;
        if self.reference_context_item().await.is_none() {
            let step = self
                .capture_step_context(Arc::clone(&turn), &CancellationToken::new())
                .await?;
            self.try_publish_initial_context(step.as_ref(), /*with_input*/ false)
                .await?;
        }
        Ok(turn)
    }

    pub(crate) async fn record_inherited_items(
        self: &Arc<Self>,
        items: Vec<ResponseItemEnvelope>,
    ) -> CodexResult<()> {
        if items.is_empty() {
            return Ok(());
        }
        let turn = self.history_injection_context().await?;
        // The parent already prepared the images and their dimension notices.
        self.record_prepared_conversation_items(&turn, turn.model_info(), items, Vec::new())
            .await;
        self.flush_rollout().await?;
        Ok(())
    }

    /// Returns the input if there is no active turn to inject into.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub(crate) async fn inject_if_running<T: Into<ResponseItemEnvelope>>(
        &self,
        input: Vec<T>,
    ) -> Result<(), Vec<T>> {
        let mut active = self.active_turn.lock().await;
        match active.as_mut().filter(|turn| !turn.is_finishing()) {
            Some(active_turn) => {
                self.input_queue
                    .extend_pending_input_and_notify_for_turn_state(
                        active_turn.turn_state.as_ref(),
                        input
                            .into_iter()
                            .map(Into::into)
                            .map(PendingTurnInput::ResponseItem)
                            .collect(),
                    )
                    .await;
                Ok(())
            }
            None => Err(input),
        }
    }

    /// Injects hook context into the running turn atomically.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn provenance and turn state updates must remain atomic"
    )]
    pub(crate) async fn inject_hook_context_if_running(
        &self,
        input: Vec<ResponseItem>,
    ) -> Result<(), Vec<ResponseItem>> {
        let mut active = self.active_turn.lock().await;
        let Some(active_turn) = active.as_mut() else {
            return Err(input);
        };
        if active_turn.task().is_none() {
            return Err(input);
        }
        self.input_queue
            .extend_pending_input_and_notify_for_turn_state(
                active_turn.turn_state.as_ref(),
                input
                    .into_iter()
                    .map(ResponseItemEnvelope::new)
                    .map(PendingTurnInput::ResponseItem)
                    .collect(),
            )
            .await;
        Ok(())
    }

    /// Applies client developer-message retention before queueing or recording items.
    /// Returns the recorded history sequence, or zero for queued input.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub(crate) async fn inject_client_response_items(
        &self,
        items: Vec<impl Into<ResponseItemEnvelope>>,
        turn_context: &TurnContext,
    ) -> std::io::Result<u64> {
        let mut items = items
            .into_iter()
            .map(Into::into)
            .map(|item| self.annotate_client_response_item(item))
            .collect::<Vec<_>>();
        let mut active = self.active_turn.lock().await;
        let hosted = turn_context.config.multi_agent_v2.disable_native_tools;
        let mut mail_ids = HashSet::new();
        if hosted {
            // Completion can move mail into history after the host's retry check.
            // Check both owners while the active turn cannot change.
            let turn = active.as_ref();
            let state = self.state.lock().await;
            let history = &state.history;
            items.retain(|item| match &item.item {
                ResponseItem::AgentMessage { id: Some(id), .. } => {
                    !turn.is_some_and(|turn| turn.injected_mail_ids.contains(id))
                        && !history
                            .raw_items()
                            .rev()
                            .any(|saved| saved.id() == Some(id))
                        && mail_ids.insert(id.clone())
                }
                _ => true,
            });
            if items.is_empty() {
                return Ok(0);
            }
        }
        if hosted
            && self
                .input_queue
                .try_enqueue_after_followup(&mut items)
                .await
        {
            if let Some(turn) = active.as_mut() {
                turn.injected_mail_ids.extend(mail_ids);
            }
            return Ok(0);
        }
        // Keep hosted input with the mail that triggered this wake until a task
        // owns it. Other reservations can already have earlier input queued.
        let waking_for_mail = hosted
            && active
                .as_ref()
                .is_some_and(|turn| turn.from_recorded_mail && turn.task().is_none());
        if !waking_for_mail
            && let Some(active_turn) = active.as_mut().filter(|turn| !turn.is_finishing())
        {
            self.input_queue
                .extend_pending_input_and_notify_for_turn_state(
                    active_turn.turn_state.as_ref(),
                    items
                        .into_iter()
                        .map(PendingTurnInput::ResponseItem)
                        .collect(),
                )
                .await;
            // Publish the IDs under the same lock, only after enqueue succeeds.
            active_turn.injected_mail_ids.extend(mail_ids);
            return Ok(0);
        }
        let finishing = active.as_ref().and_then(ActiveTurn::input_barrier);
        drop(active);
        if let Some(finishing) = finishing {
            finishing.cancelled().await;
        }
        self.record_idle_client_items(turn_context, items).await
    }

    #[tracing::instrument(
        name = "record_conversation_items",
        level = "trace",
        skip_all,
        fields(item_count = items.len())
    )]
    async fn record_idle_client_items(
        &self,
        turn_context: &TurnContext,
        items: Vec<ResponseItemEnvelope>,
    ) -> std::io::Result<u64> {
        let (items, images) = self
            .prepare_input_items(turn_context, turn_context.model_info(), items)
            .await?;
        Ok(self
            .record_prepared_conversation_items(
                turn_context,
                turn_context.model_info(),
                items,
                images,
            )
            .await)
    }

    pub(crate) fn annotate_client_response_item(
        &self,
        mut envelope: ResponseItemEnvelope,
    ) -> ResponseItemEnvelope {
        if self.enabled(Feature::RetainClientDeveloperMessages)
            && matches!(&envelope.item, ResponseItem::Message { role, .. } if role == "developer")
        {
            envelope
                .metadata
                .get_or_insert_default()
                .retain_across_windows
                .get_or_insert(true);
        }
        envelope
    }

    pub(crate) async fn record_annotated_conversation_items(
        &self,
        turn_context: &TurnContext,
        model_info: &ModelInfo,
        items: Vec<ResponseItemEnvelope>,
    ) -> u64 {
        self.record_history_items(turn_context, model_info, items, HistorySource::Internal)
            .await
    }

    pub(super) async fn record_step_items(
        &self,
        step: &StepContext,
        items: Vec<ResponseItemEnvelope>,
        tool_cancellation: &CancellationToken,
    ) -> u64 {
        self.record_history_items(
            &step.turn,
            &step.settings.model_info,
            items,
            HistorySource::Tool(tool_cancellation),
        )
        .await
    }

    #[tracing::instrument(
        name = "record_conversation_items",
        level = "trace",
        skip_all,
        fields(item_count = items.len())
    )]
    async fn record_history_items(
        &self,
        turn: &TurnContext,
        model: &ModelInfo,
        items: Vec<ResponseItemEnvelope>,
        source: HistorySource<'_>,
    ) -> u64 {
        let (items, images) = self.prepare_history_media(turn, model, items, source).await;
        self.record_prepared_conversation_items(turn, model, items, images)
            .await
    }

    pub(crate) async fn record_input_item(
        &self,
        turn: &TurnContext,
        model_info: &ModelInfo,
        item: ResponseItemEnvelope,
        origin: InputOrigin,
    ) -> std::io::Result<u64> {
        let sealed_chunk = matches!(origin, InputOrigin::Transcript(_))
            && item
                .metadata
                .as_ref()
                .is_some_and(|m| m.realtime_session_input.is_some());
        if sealed_chunk {
            self.try_ensure_rollout_materialized(PersistContext::Standard)
                .await?;
        }
        let (items, images) = self
            .prepare_input_items(turn, model_info, vec![item])
            .await?;
        self.record_prepared_items(
            turn,
            model_info,
            items,
            images,
            sealed_chunk.then_some(DurableRecord::RealtimeChunk),
            Some(origin),
        )
        .await
    }

    /// Injects items into active work, or records them without starting a turn.
    pub(crate) async fn inject_no_new_turn(
        &self,
        items: Vec<ResponseItem>,
        current_turn_context: Option<&TurnContext>,
    ) {
        let Err(items) = self.inject_if_running(items).await else {
            return;
        };
        let finishing = self
            .active_turn
            .lock()
            .await
            .as_ref()
            .and_then(ActiveTurn::input_barrier);
        if let Some(finishing) = finishing {
            finishing.cancelled().await;
        }
        let default_turn_context;
        let turn_context = match current_turn_context {
            Some(turn_context) => turn_context,
            None => {
                default_turn_context = self.new_default_turn().await;
                default_turn_context.as_ref()
            }
        };
        self.record_conversation_items(turn_context, turn_context.model_info(), &items)
            .await;
    }
}

#[cfg(test)]
#[path = "inject_tests.rs"]
mod tests;
