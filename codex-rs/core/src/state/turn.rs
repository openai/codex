//! Turn-scoped queues, request waiters and accounting shared by one execution.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as SyncMutex;
use std::sync::PoisonError;
use std::sync::Weak;

use codex_protocol::dynamic_tools::DynamicToolCallResult;
use codex_rmcp_client::ElicitationResponse;
use rmcp::model::RequestId;
use tokio::sync::oneshot;

use super::TurnTokenUsage;
use crate::elicitation::PauseGuard;
use crate::session::TurnInputQueue;
use crate::session::command_approval::CommandApproval;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::TokenUsage;

/// Whether mailbox deliveries should still be folded into the current turn.
///
/// State machine:
/// - A turn starts in `CurrentTurn`, so queued child mail can join the next
///   model request for that turn.
/// - After a terminal answer is recorded, even an empty one, we switch to
///   `NextTurn` to leave late child mail queued instead of extending the answer.
/// - If the same task later gets explicit same-turn work again (a steered user
///   prompt or a tool call after an untagged preamble), we reopen `CurrentTurn`
///   so that pending child mail is drained into that follow-up request.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum MailboxDeliveryPhase {
    /// Incoming mailbox messages can still be consumed by the current turn.
    #[default]
    CurrentTurn,
    /// The current turn already emitted a terminal answer; mailbox
    /// messages should remain queued for a later turn.
    NextTurn,
}

/// Mutable state for a single turn.
#[derive(Default)]
pub(crate) struct TurnState {
    pending_approvals: Arc<PendingApprovals>,
    pending_elicitations: HashMap<(String, RequestId), oneshot::Sender<ElicitationResponse>>,
    pending_dynamic_tools: HashMap<String, oneshot::Sender<DynamicToolCallResult>>,
    pub(crate) pending_input: TurnInputQueue,
    mailbox_delivery_phase: MailboxDeliveryPhase,
    pub(crate) tool_calls: u64,
    pub(crate) has_memory_citation: bool,
    pub(crate) token_usage_at_turn_start: TokenUsage,
    pub(crate) token_usage_by_model: TurnTokenUsage,
    /// The last step captured for execution or selected from a speculative fallback.
    /// Remains absent until a step is captured; standalone local compaction has no step.
    pub(crate) last_known_step_context: Option<Arc<StepContext>>,
}

pub(crate) struct PendingApproval {
    pub(crate) command: CommandApproval,
    pub(crate) sender: oneshot::Sender<(ReviewDecision, CommandApproval)>,
    pub(crate) kind: codex_protocol::approvals::ExecApprovalKind,
    // A yielded cell can emit a prompt for its original turn while a later turn services it.
    pub(crate) turn_id: String,
    pub(crate) execution: Weak<codex_extension_api::ExtensionData>,
}

impl PendingApproval {
    pub(crate) fn requested_by(&self, turn: &TurnContext) -> bool {
        self.execution.as_ptr() == Arc::as_ptr(&turn.extension_data)
    }

    pub(crate) fn reply(self, decision: ReviewDecision) {
        let _ = self.sender.send((decision, self.command));
    }

    pub(crate) fn validate(&self, decision: ReviewDecision) -> ReviewDecision {
        if self.kind == codex_protocol::approvals::ExecApprovalKind::HumanCommand
            && !matches!(
                decision,
                ReviewDecision::Approved | ReviewDecision::Denied { .. } | ReviewDecision::Abort
            )
        {
            ReviewDecision::denied("Managed command policy requires a one-time human approval.")
        } else {
            decision
        }
    }
}

struct RegisteredApproval {
    approval: PendingApproval,
    _timeout_pause: Option<PauseGuard>,
}

type PendingApprovals = SyncMutex<HashMap<String, RegisteredApproval>>;

/// Remove the pending approval from its original registry if the caller goes away.
pub(crate) struct ApprovalPrompt<'a> {
    approvals: Weak<PendingApprovals>,
    network_events: Option<&'a async_channel::Sender<Event>>,
    pub(crate) reply: oneshot::Receiver<(ReviewDecision, CommandApproval)>,
    turn_id: &'a str,
    approval_id: &'a str,
}

impl Drop for ApprovalPrompt<'_> {
    fn drop(&mut self) {
        self.reply.close();
        if let Some(approvals) = self.approvals.upgrade() {
            let mut approvals = approvals.lock().unwrap_or_else(PoisonError::into_inner);
            // A retry can already have a live waiter under the same command ID.
            if approvals
                .get(self.approval_id)
                .is_some_and(|entry| entry.approval.sender.is_closed())
            {
                approvals.remove(self.approval_id);
            }
        }
        // The session channel is unbounded. Enqueue resolution before a same-host waiter can prompt.
        let Some(events) = self.network_events else {
            return;
        };
        let _ = events.try_send(Event {
            id: self.turn_id.to_owned(),
            msg: EventMsg::NetworkApprovalResolved {
                approval_id: self.approval_id.to_owned(),
            },
        });
    }
}

impl TurnState {
    pub(crate) fn track_prompt<'a>(
        &self,
        network_events: Option<&'a async_channel::Sender<Event>>,
        reply: oneshot::Receiver<(ReviewDecision, CommandApproval)>,
        turn_id: &'a str,
        approval_id: &'a str,
    ) -> ApprovalPrompt<'a> {
        ApprovalPrompt {
            approvals: Arc::downgrade(&self.pending_approvals),
            network_events,
            reply,
            turn_id,
            approval_id,
        }
    }

    pub(crate) fn insert_pending_approval(
        &mut self,
        key: String,
        approval: PendingApproval,
        timeout_pause: Option<PauseGuard>,
    ) -> Option<PendingApproval> {
        self.pending_approvals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                key,
                RegisteredApproval {
                    approval,
                    _timeout_pause: timeout_pause,
                },
            )
            .map(|entry| entry.approval)
    }

    pub(super) fn remove_pending_approval(
        &mut self,
        key: &str,
        expected_turn_id: Option<&str>,
    ) -> Option<PendingApproval> {
        let mut approvals = self
            .pending_approvals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(expected) = expected_turn_id
            && approvals.get(key)?.approval.turn_id != expected
        {
            return None;
        }
        approvals.remove(key).map(|entry| entry.approval)
    }

    pub(crate) fn clear_pending_waiters(&mut self) {
        self.pending_approvals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.pending_elicitations.clear();
        self.pending_dynamic_tools.clear();
    }

    pub(crate) fn insert_pending_elicitation(
        &mut self,
        server_name: String,
        request_id: RequestId,
        tx: oneshot::Sender<ElicitationResponse>,
    ) -> Option<oneshot::Sender<ElicitationResponse>> {
        self.pending_elicitations
            .insert((server_name, request_id), tx)
    }

    pub(crate) fn remove_pending_elicitation(
        &mut self,
        server_name: &str,
        request_id: &RequestId,
    ) -> Option<oneshot::Sender<ElicitationResponse>> {
        self.pending_elicitations
            .remove(&(server_name.to_string(), request_id.clone()))
    }

    pub(crate) fn insert_pending_dynamic_tool(
        &mut self,
        key: String,
        tx: oneshot::Sender<DynamicToolCallResult>,
    ) -> Option<oneshot::Sender<DynamicToolCallResult>> {
        self.pending_dynamic_tools.insert(key, tx)
    }

    pub(crate) fn remove_pending_dynamic_tool(
        &mut self,
        key: &str,
    ) -> Option<oneshot::Sender<DynamicToolCallResult>> {
        self.pending_dynamic_tools.remove(key)
    }

    pub(crate) fn accept_mailbox_delivery_for_current_turn(&mut self) {
        self.set_mailbox_delivery_phase(MailboxDeliveryPhase::CurrentTurn);
    }

    pub(crate) fn accepts_mailbox_delivery_for_current_turn(&self) -> bool {
        self.mailbox_delivery_phase == MailboxDeliveryPhase::CurrentTurn
    }

    pub(crate) fn set_mailbox_delivery_phase(&mut self, phase: MailboxDeliveryPhase) {
        self.mailbox_delivery_phase = phase;
    }
}
