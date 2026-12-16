//! One command item moves between the invocation and pending reviews. A denied
//! attempt supplies its result until a launched process takes over completion.

use super::Session;
use super::TurnContext;
use crate::state::PendingApproval;
use crate::unified_exec::ProcessIdReservation;
use codex_protocol::approvals::NetworkPolicyRuleAction;
use codex_protocol::items::CommandExecutionItem;
use codex_protocol::items::CommandExecutionStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecApprovalRequestEvent;
use codex_protocol::protocol::ExecCommandSource;
use codex_protocol::protocol::ReviewDecision;
use codex_utils_path_uri::PathUri;
use std::sync::Arc;
use tokio::task::JoinHandle;
use tokio_util::task::task_tracker::TaskTrackerToken;
use tracing::Instrument;

pub(super) struct ApprovalRequestFailed;

struct PendingCommand {
    // A cancelled retry can still publish the denied attempt after dispatch drops.
    reservation: Option<Arc<ProcessIdReservation>>,
    publication: TaskTrackerToken,
    interrupted_status: CommandExecutionStatus,
    session: Arc<Session>,
    turn: Arc<TurnContext>,
    item: CommandExecutionItem,
    started_at_ms: i64,
}

/// One invocation owns the command across approvals and sandbox retries.
#[derive(Default)]
pub(crate) struct CommandApproval(Option<Box<PendingCommand>>);

impl CommandApproval {
    pub(super) async fn start(
        &mut self,
        session: &Arc<Session>,
        turn: &Arc<TurnContext>,
        request: &ExecApprovalRequestEvent,
        cwd: PathUri,
    ) -> Result<(), ApprovalRequestFailed> {
        if self.0.is_some() {
            return Ok(());
        }
        // Register before checking shutdown so it waits for every admitted proposal,
        // including the completion task spawned when the caller is dropped.
        let publication = session.approval_publications.token();
        if session.approval_publications.is_closed() {
            return Err(ApprovalRequestFailed);
        }
        let item = CommandExecutionItem {
            id: request.call_id.clone(),
            model_context: request.model_context.clone(),
            sandbox_type: None,
            executor_environment_id: None,
            plugin_id: request.plugin_id.clone(),
            script_path: request.script_path.clone(),
            command: request.command.clone(),
            cwd,
            parsed_cmd: request.parsed_cmd.clone(),
            process_id: None,
            source: ExecCommandSource::Agent,
            interaction_input: None,
            status: CommandExecutionStatus::InProgress,
            aggregated_output: None,
            exit_code: None,
            duration: None,
        };
        *self = Self::publish_start(
            Arc::clone(session),
            Arc::clone(turn),
            item,
            request.started_at_ms,
            publication,
            /*reservation*/ None,
        )
        .await;
        Ok(())
    }

    /// Reuse the start from a prompt, or open the item before a possible retry.
    pub(crate) async fn record_denial(
        &mut self,
        session: &Arc<Session>,
        turn: &Arc<TurnContext>,
        mut item: CommandExecutionItem,
        started_at_ms: i64,
        reservation: Arc<ProcessIdReservation>,
    ) {
        if let Some(command) = &mut self.0 {
            item.plugin_id = command.item.plugin_id.take();
            item.script_path = command.item.script_path.take();
            command.item = item;
            command.reservation = Some(reservation);
            return;
        }

        // A process already ran. If Stop drops the waiter, the task finishes
        // publishing the start and drops the returned owner, in that order.
        let writes = &session.services.unified_exec_manager.startup_publications;
        let publication = writes.token();
        if writes.is_closed() {
            return;
        }
        let start = Self::publish_start(
            Arc::clone(session),
            Arc::clone(turn),
            item,
            started_at_ms,
            publication,
            Some(reservation),
        );
        match tokio::spawn(start.in_current_span()).await {
            Ok(command) => *self = command,
            Err(err) => tracing::warn!(%err, "failed to publish sandboxed command start"),
        }
    }

    pub(crate) fn has_denial(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|command| command.item.exit_code.is_some())
    }

    async fn publish_start(
        session: Arc<Session>,
        turn: Arc<TurnContext>,
        mut item: CommandExecutionItem,
        started_at_ms: i64,
        publication: TaskTrackerToken,
        reservation: Option<Arc<ProcessIdReservation>>,
    ) -> Self {
        // Start events carry no result. Avoid cloning potentially large output.
        let output = item.aggregated_output.take();
        let start = CommandExecutionItem {
            executor_environment_id: None,
            exit_code: None,
            duration: None,
            ..item.clone()
        };
        item.aggregated_output = output;
        let event = session
            .prepare_item_started(&turn, TurnItem::CommandExecution(start), started_at_ms)
            .await;
        let started_at_ms = event.started_at_ms;
        // Sending to the client queue is the last step of send_event_raw. Take
        // ownership before the next await. The legacy begin waits for launch.
        session
            .send_event_raw(Event {
                id: turn.sub_id.clone(),
                msg: EventMsg::ItemStarted(event),
            })
            .await;
        Self(Some(Box::new(PendingCommand {
            reservation,
            publication,
            interrupted_status: CommandExecutionStatus::Declined,
            session,
            turn,
            item,
            started_at_ms,
        })))
    }

    /// Transfer the legacy begin timestamp and shutdown token to execution.
    pub(crate) fn handoff(&mut self) -> Option<(i64, TaskTrackerToken)> {
        self.0
            .take()
            .map(|command| (command.started_at_ms, command.publication))
    }

    pub(crate) async fn fail(&mut self) {
        self.finish(CommandExecutionStatus::Failed).await;
    }

    async fn finish(&mut self, status: CommandExecutionStatus) {
        if let Some(command) = self.0.take()
            && let Err(err) = command.publish_completion(status).await
        {
            tracing::warn!(%err, "command approval publication failed");
        }
    }

    fn approved(&mut self) {
        if let Some(command) = self.0.as_mut() {
            command.interrupted_status = CommandExecutionStatus::Failed;
        }
    }
}

impl PendingCommand {
    fn publish_completion(self, status: CommandExecutionStatus) -> JoinHandle<()> {
        tokio::spawn(self.complete(status).in_current_span())
    }

    async fn complete(mut self, status: CommandExecutionStatus) {
        if self.item.exit_code.is_some() {
            // Declining a retry cannot undo the failed attempt that already ran.
            self.item.status = CommandExecutionStatus::Failed;
            self.session
                .send_event(
                    &self.turn,
                    self.item
                        .as_legacy_begin_event(self.turn.sub_id.clone(), self.started_at_ms),
                )
                .await;
            self.session
                .emit_turn_item_completed(&self.turn, TurnItem::CommandExecution(self.item))
                .await;
            return;
        }
        self.item.status = status;
        let event = self
            .session
            .prepare_item_completed(
                &self.turn,
                TurnItem::CommandExecution(self.item),
                /*content_token_count*/ None,
                /*user_input_extension_data*/ None,
            )
            .await;
        // No process launched, so there is no legacy ExecCommandEnd to emit.
        self.session
            .send_event_raw(Event {
                id: self.turn.sub_id.clone(),
                msg: EventMsg::ItemCompleted(event),
            })
            .await;
        drop(self.publication);
    }
}

impl Drop for CommandApproval {
    fn drop(&mut self) {
        // A tool can be cancelled while awaiting a reply or preparing to launch.
        if let Some(command) = self.0.take() {
            let status = command.interrupted_status;
            drop(command.publish_completion(status));
        }
    }
}

impl PendingApproval {
    pub(super) async fn resolve_command(&mut self, decision: &ReviewDecision) {
        let status = match decision {
            ReviewDecision::Approved
            | ReviewDecision::ApprovedForSession
            | ReviewDecision::ApprovedExecpolicyAmendment { .. } => return self.command.approved(),
            ReviewDecision::NetworkPolicyAmendment {
                network_policy_amendment,
            } if network_policy_amendment.action == NetworkPolicyRuleAction::Allow => {
                return self.command.approved();
            }
            ReviewDecision::NetworkPolicyAmendment { .. }
            | ReviewDecision::Denied { .. }
            | ReviewDecision::Abort => CommandExecutionStatus::Declined,
            ReviewDecision::TimedOut | ReviewDecision::ApprovedMcpPolicyAmendment => {
                CommandExecutionStatus::Failed
            }
        };
        self.command.finish(status).await;
    }
}

impl Session {
    pub(crate) async fn fail_exec_approval(&self, approval_id: &str, turn_id: &str) {
        if let Some((mut pending, _)) = self.take_pending_approval(approval_id, Some(turn_id)).await
        {
            pending.command.fail().await;
            pending.reply(ReviewDecision::denied("approval request failed"));
        }
    }
}
