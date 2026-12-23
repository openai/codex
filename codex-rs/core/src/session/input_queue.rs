use super::session::Session;
use super::turn_context::TurnContext;
use crate::agent::api::AgentControl;
use crate::agent_communication::PENDING_MAILBOX_MESSAGES;
use crate::state::ActiveTurn;
use crate::state::RunningTurn;
use crate::state::TurnState;
use codex_diagnostics::GaugeGuard;
use codex_history::ResponseItemEnvelope;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::FunctionCallOutputKind;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AdditionalContextEntry;
use codex_protocol::turn_input::TurnStartOptions;
use codex_user_input::ResolvedUserInput;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::Weak;
use tokio::sync::Mutex;
use tokio::sync::MutexGuard as AsyncMutexGuard;
use tokio::sync::Notify;
use tokio::sync::Semaphore;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Host capture metadata belonging to one input, including steers within another turn.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInputMetadata {
    /// Never restore a trusted live attachment from a persisted queue or caller metadata.
    #[serde(skip)]
    pub native_realtime_origin: codex_extension_api::NativeRealtimeOrigin,
    /// Private extension data carried with this queued input through completion.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extension_data: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_order: Option<u64>,
    /// User message ID reserved at admission. Keep the persisted queue field name.
    #[serde(
        rename = "response_item_uuid",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub user_item_uuid: Option<uuid::Uuid>,
    /// Core-assigned handoff identity carried through the input queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realtime_handoff_id: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_dictation: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "codex_history::UserInputOrigin::is_user"
    )]
    pub origin: codex_history::UserInputOrigin,
}

/// Input consumed by a regular turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum TurnInput {
    UserInput {
        content: Vec<ResolvedUserInput>,
        client_id: Option<String>,
        #[serde(flatten)]
        metadata: UserInputMetadata,
    },
    FunctionCallOutput {
        // Keep the output kind with this input, separate from the model's item.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<FunctionCallOutputKind>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_steer: bool,
        #[serde(flatten, with = "turn_input_response_item")]
        item: ResponseItemEnvelope,
    },
    // Preserve the existing serialized format while carrying injection API metadata
    // through the in-memory queue.
    ResponseItem(#[serde(with = "turn_input_response_item")] ResponseItemEnvelope),
    InterAgentCommunication(crate::PendingAgentMessage),
}

/// Client context attached to one submitted input.
#[derive(Debug, PartialEq)]
pub(crate) struct SubmittedAdditionalContext(pub(crate) BTreeMap<String, AdditionalContextEntry>);

/// The sampler owns a batch that handoff can no longer save from the queue.
pub(super) struct PendingInputInFlight;

/// An existing input and the optional client context submitted with it.
#[derive(Debug, PartialEq)]
pub(crate) struct InputQueueEntry {
    pub(crate) input: TurnInput,
    pub(crate) additional_context: Option<SubmittedAdditionalContext>,
    /// Automatic turns queue their opening submission alongside later input.
    pub(super) is_initial_submission: bool,
}

impl InputQueueEntry {
    pub(crate) fn input_and_context(&self) -> (&TurnInput, Option<&SubmittedAdditionalContext>) {
        (&self.input, self.additional_context.as_ref())
    }
}

impl From<TurnInput> for InputQueueEntry {
    fn from(input: TurnInput) -> Self {
        Self {
            input,
            additional_context: None,
            is_initial_submission: false,
        }
    }
}

mod turn_input_response_item {
    use super::ResponseItem;
    use super::ResponseItemEnvelope;
    use serde::Deserialize;
    use serde::Deserializer;
    use serde::Serialize;
    use serde::Serializer;
    use serde::ser::Error as _;

    pub(super) fn serialize<S>(
        item: &ResponseItemEnvelope,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if item.metadata.is_some() {
            return Err(S::Error::custom(
                "annotated response items cannot cross the turn-input serialization boundary",
            ));
        }
        item.item.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<ResponseItemEnvelope, D::Error>
    where
        D: Deserializer<'de>,
    {
        ResponseItem::deserialize(deserializer).map(ResponseItemEnvelope::new)
    }
}

/// Steering takes precedence when several kinds of input are pending together.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum InputQueueActivity {
    Mailbox,
    Steer,
}

impl TurnInput {
    fn is_queue_only_mail(&self) -> bool {
        match self {
            Self::InterAgentCommunication(communication) => !communication.trigger_turn,
            Self::ResponseItem(ResponseItemEnvelope {
                item: ResponseItem::AgentMessage { .. },
                ..
            }) => true,
            Self::UserInput { .. } | Self::FunctionCallOutput { .. } | Self::ResponseItem(_) => {
                false
            }
        }
    }

    fn wait_activity(&self) -> InputQueueActivity {
        match self {
            Self::InterAgentCommunication(_)
            | Self::ResponseItem(ResponseItemEnvelope {
                item: ResponseItem::AgentMessage { .. },
                ..
            }) => InputQueueActivity::Mailbox,
            Self::UserInput { .. } | Self::FunctionCallOutput { .. } | Self::ResponseItem(_) => {
                InputQueueActivity::Steer
            }
        }
    }
}

/// Admission, sampling and the final handoff all use the active turn lock.
#[derive(Default)]
pub(crate) struct TurnInputQueue {
    pub(super) items: Vec<InputQueueEntry>,
    pub(super) queued_steer: Option<Arc<crate::elicitation::QueuedSteer>>,
    /// Activity from notifying writes. Passive response items do not wake a wait.
    notified_activity: Option<InputQueueActivity>,
    /// A terminal answer leaves mail for the next turn until a steer or tool call reopens this one.
    mail_deferred: bool,
    /// Only the current sampling request listens for user input.
    preempt: Weak<CancellationToken>,
}

/// Session-scoped pending input storage and active-turn mailbox delivery coordination.
pub(crate) struct InputQueue {
    activity_tx: watch::Sender<InputQueueActivity>,
    controller: Option<(ThreadId, Arc<dyn AgentControl>, watch::Receiver<bool>)>,
    mailbox_pending_mails: StdMutex<VecDeque<PendingMailboxCommunication>>,
    publication: Semaphore,
    pub(super) pending_work_wake: Notify,
}

pub(crate) struct PendingMailboxCommunication {
    pub(crate) communication: crate::PendingAgentMessage,
    start_options: TurnStartOptions,
    injected_after: Vec<ResponseItemEnvelope>,
    _diagnostics_guard: GaugeGuard,
}

impl PendingMailboxCommunication {
    fn new(communication: crate::PendingAgentMessage, start_options: TurnStartOptions) -> Self {
        Self {
            communication,
            start_options,
            injected_after: Vec::new(),
            _diagnostics_guard: PENDING_MAILBOX_MESSAGES.track(),
        }
    }
}

impl Session {
    /// Check and publish against one live turn. Never wait for the second lock
    /// with the turn locked, so cancellation and teardown can still proceed.
    pub(super) async fn lock_active_with<'a, T>(
        &'a self,
        other: &'a Mutex<T>,
    ) -> (
        AsyncMutexGuard<'a, Option<ActiveTurn>>,
        AsyncMutexGuard<'a, T>,
    ) {
        // Keep competing publishers from repeatedly queuing behind each other.
        let _permit = self
            .input_queue
            .publication
            .acquire()
            .await
            .unwrap_or_else(|_| unreachable!("input publication remains open"));
        loop {
            {
                let active = self.active_turn.lock().await;
                if let Ok(guard) = other.try_lock() {
                    return (active, guard);
                }
            }
            drop(other.lock().await);
        }
    }
}

impl InputQueue {
    pub(crate) fn new() -> Self {
        let (activity_tx, _) = watch::channel(InputQueueActivity::Mailbox);
        Self {
            activity_tx,
            controller: None,
            mailbox_pending_mails: StdMutex::new(VecDeque::new()),
            publication: Semaphore::new(/*permits*/ 1),
            pending_work_wake: Notify::new(),
        }
    }

    pub(crate) fn with_controller(thread_id: ThreadId, control: Arc<dyn AgentControl>) -> Self {
        let updates = control.watch_mailbox(thread_id);
        Self {
            controller: Some((thread_id, control, updates)),
            ..Self::new()
        }
    }

    pub(crate) fn mailbox_updates(&self) -> Option<watch::Receiver<bool>> {
        self.controller
            .as_ref()
            .map(|(_, _, updates)| updates.clone())
    }

    pub(crate) fn notify_mailbox(&self) {
        self.activity_tx.send_replace(InputQueueActivity::Mailbox);
    }

    /// The sampler can hold `active_turn` here. Keep mailbox work synchronous
    /// and release this guard before acquiring `active_turn`.
    fn lock_mailbox(&self) -> MutexGuard<'_, VecDeque<PendingMailboxCommunication>> {
        self.mailbox_pending_mails
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn read_mailbox(&self, pending: &mut VecDeque<PendingMailboxCommunication>) {
        if let Some((thread_id, control, _)) = &self.controller {
            pending.extend(
                control
                    .take_mailbox(*thread_id)
                    .into_iter()
                    .map(|communication| {
                        PendingMailboxCommunication::new(communication, TurnStartOptions::default())
                    }),
            );
        }
    }

    pub(super) fn subscribe_activity(&self) -> watch::Receiver<InputQueueActivity> {
        self.activity_tx.subscribe()
    }

    pub(crate) fn enqueue_mailbox_communication(
        &self,
        communication: crate::PendingAgentMessage,
        start_options: TurnStartOptions,
    ) {
        let mut pending = self.lock_mailbox();
        // Mail retained while unloaded precedes new submissions to the loaded session.
        self.read_mailbox(&mut pending);
        pending.push_back(PendingMailboxCommunication::new(
            communication,
            start_options,
        ));
        self.activity_tx.send_replace(InputQueueActivity::Mailbox);
    }

    /// Turn-local input drains before the mailbox. Keep queue-only mail behind a
    /// pending task, even if that task has to wait for the next turn.
    pub(super) fn try_enqueue_after_followup(&self, items: &mut Vec<ResponseItemEnvelope>) -> bool {
        let mut pending = self.lock_mailbox();
        if pending.iter().any(|mail| mail.communication.trigger_turn)
            && items.iter().all(|item| item.metadata.is_none())
            && super::inject::plaintext_agent_messages(items.iter().map(|item| &item.item))
                .is_some()
        {
            // Between turns the mailbox is the only owner of these IDs.
            let mut queued_ids = pending
                .iter()
                .flat_map(|mail| &mail.injected_after)
                .filter_map(|queued| queued.item.id());
            if items.len() > 1 && items.iter().any(|item| item.item.id().is_some()) {
                let queued_ids = queued_ids.collect::<HashSet<_>>();
                items.retain(|item| item.item.id().is_none_or(|id| !queued_ids.contains(id)));
            } else if let [item] = items.as_slice()
                && let Some(id) = item.item.id()
                && queued_ids.any(|queued| queued == id)
            {
                items.clear();
            }
            if !items.is_empty()
                && let Some(tail) = pending.back_mut()
            {
                // Keep these as injected items so interruption and shutdown can save them.
                tail.injected_after.append(items);
                self.notify_mailbox();
            }
            return true;
        }
        false
    }

    pub(super) fn take_injected_mail(&self) -> Vec<ResponseItemEnvelope> {
        self.lock_mailbox()
            .iter_mut()
            .flat_map(|mail| std::mem::take(&mut mail.injected_after))
            .collect()
    }

    pub(crate) fn has_pending_mailbox_items(&self) -> bool {
        !self.lock_mailbox().is_empty()
            || self
                .controller
                .as_ref()
                .is_some_and(|(_, _, updates)| *updates.borrow())
    }

    pub(crate) fn has_trigger_turn_mailbox_items(&self) -> bool {
        self.has_mailbox_items_matching(|mail| mail.trigger_turn)
    }

    pub(crate) fn has_mailbox_items_matching(
        &self,
        predicate: impl Fn(&crate::PendingAgentMessage) -> bool,
    ) -> bool {
        self.lock_mailbox()
            .iter()
            .any(|mail| predicate(&mail.communication))
    }

    pub(crate) fn drain_mailbox(&self) -> Vec<PendingMailboxCommunication> {
        let mut pending = self.lock_mailbox();
        self.read_mailbox(&mut pending);
        pending.drain(..).collect()
    }

    pub(crate) fn pending_wake_options(&self) -> Option<TurnStartOptions> {
        // Controller mail never triggers a turn. Leave it for the session that takes delivery.
        let mails = self.lock_mailbox();
        let mut options = Self::trigger_turn_options(&mails)?;
        if let Some(mail) = mails.iter().find(|mail| mail.communication.trigger_turn) {
            options.initiating_agent_path = Some(mail.communication.author.clone());
        }
        Some(options)
    }

    fn trigger_turn_options(
        pending_mails: &VecDeque<PendingMailboxCommunication>,
    ) -> Option<TurnStartOptions> {
        // A later follow-up supersedes the earlier choice, including an omitted choice.
        let mut start_options = pending_mails
            .iter()
            .rev()
            .find(|mail| mail.communication.trigger_turn)
            .map(|mail| mail.start_options.clone())?;
        start_options.parent_turn_id = pending_mails
            .iter()
            .filter(|mail| mail.communication.trigger_turn)
            .map(|mail| mail.start_options.parent_turn_id.as_deref())
            .reduce(|expected, candidate| expected.filter(|id| candidate == Some(*id)))
            .and_then(|id| id.filter(|id| !id.trim().is_empty()).map(str::to_string));
        start_options.root_turn_id = pending_mails
            .iter()
            .find(|mail| mail.communication.trigger_turn)
            .and_then(|mail| {
                mail.start_options
                    .parent_turn_id
                    .as_deref()
                    .filter(|id| !id.trim().is_empty())
                    .and(mail.start_options.root_turn_id.as_deref())
                    .filter(|id| !id.trim().is_empty())
            })
            .map(str::to_string);
        Some(start_options)
    }

    pub(crate) fn drain_mailbox_input_items(&self) -> Vec<TurnInput> {
        let mut pending_mails = self.lock_mailbox();
        self.read_mailbox(&mut pending_mails);
        pending_mails
            .drain(..)
            .flat_map(|mail| {
                std::iter::once(TurnInput::InterAgentCommunication(mail.communication))
                    .chain(mail.injected_after.into_iter().map(TurnInput::ResponseItem))
            })
            .collect()
    }

    /// Clear the stopped turn's waiters. Return unread results to the mailbox.
    pub(crate) async fn clear_pending(
        &self,
        state: &Mutex<TurnState>,
        prompts: &super::prompts::Prompts,
        pending: TurnInputQueue,
    ) {
        // Pending mail can own extension attachments whose destructors need the lock released.
        let pending_input = {
            let mut turn_state = state.lock().await;
            prompts.clear();
            turn_state.clear_pending_waiters();
            pending.into_items()
        };
        // A terminal result still in the queue has no writer yet. Keep it available
        // to the next turn or to the source writer during a graceful drain.
        let results: Vec<_> = pending_input
            .into_iter()
            .filter_map(|entry| match entry.input {
                TurnInput::InterAgentCommunication(message) => message.into_unread_result(),
                _ => None,
            })
            .collect();
        if !results.is_empty() {
            let mut pending = self.lock_mailbox();
            for communication in results.into_iter().rev() {
                pending.push_front(PendingMailboxCommunication::new(
                    communication,
                    TurnStartOptions::default(),
                ));
            }
        }
    }

    pub(super) fn enqueue_and_notify(
        &self,
        queue: &mut TurnInputQueue,
        input: impl IntoIterator<Item = impl Into<InputQueueEntry>>,
    ) {
        let start = queue.items.len();
        queue.extend(input);
        let added = &queue.items[start..];
        if added.is_empty() || added.iter().any(|entry| !entry.input.is_queue_only_mail()) {
            queue.mail_deferred = false;
        }
        if let Some(preempt) = queue.preempt.upgrade()
            && added
                .iter()
                .any(|entry| matches!(entry.input, TurnInput::UserInput { .. }))
        {
            preempt.cancel();
        }
        let activity = added.iter().map(|entry| entry.input.wait_activity()).max();
        queue.notified_activity = queue.notified_activity.max(activity);
        self.activity_tx
            .send_replace(activity.unwrap_or(InputQueueActivity::Steer));
    }

    fn take_eligible(&self, running: &mut RunningTurn) -> Vec<InputQueueEntry> {
        if running.pending_input.mail_deferred {
            return Vec::new();
        }
        let mailbox_items = self.drain_mailbox_input_items();
        if running
            .turn_context
            .config
            .multi_agent_v2
            .disable_native_tools
        {
            running
                .turn_context
                .extension_data
                .insert(PendingInputInFlight);
        }
        let mut pending_input = running.pending_input.take();
        pending_input.extend(mailbox_items.into_iter().map(InputQueueEntry::from));
        pending_input
    }

    fn pending_activity(
        &self,
        turn_activity: Option<InputQueueActivity>,
    ) -> Option<InputQueueActivity> {
        if turn_activity.is_some() {
            turn_activity
        } else if self.has_pending_mailbox_items() {
            Some(InputQueueActivity::Mailbox)
        } else {
            None
        }
    }
}

impl Session {
    pub(crate) async fn subscribe_input_activity(
        &self,
        matches: impl FnOnce(&TurnContext) -> bool,
    ) -> (
        watch::Receiver<InputQueueActivity>,
        Option<InputQueueActivity>,
    ) {
        let (activity, pending) = {
            let active = self.active_turn.lock().await;
            let activity = self.input_queue.subscribe_activity();
            let pending = active
                .as_ref()
                .and_then(ActiveTurn::running)
                .filter(|running| matches(&running.turn_context))
                .and_then(|running| running.pending_input.pending_activity());
            (activity, pending)
        };
        (activity, self.input_queue.pending_activity(pending))
    }

    /// A delayed callback must not change the turn that recovered the same turn ID.
    pub(crate) async fn turn_state_for(
        &self,
        context: &TurnContext,
    ) -> Option<Arc<Mutex<TurnState>>> {
        let active = self.active_turn.lock().await;
        let turn = active.as_ref()?;
        turn.running_for(context)?;
        Some(Arc::clone(&turn.turn_state))
    }

    /// Only the worker still serving this turn can plan a follow-up step.
    pub(crate) async fn has_input_for_sampling(&self, context: &TurnContext) -> CodexResult<bool> {
        let active = self.active_turn.lock().await;
        let running = active
            .as_ref()
            .and_then(|turn| turn.running_for(context))
            .ok_or(CodexErr::TurnAborted)?;
        if running.pending_input.mail_deferred {
            return Ok(false);
        }
        if !running.pending_input.is_empty() {
            return Ok(true);
        }
        Ok(self.input_queue.has_pending_mailbox_items())
    }

    /// A replaced worker can still reach the next sampling step during cancellation.
    pub(super) async fn take_for_sampling(
        &self,
        ctx: &TurnContext,
    ) -> CodexResult<Vec<InputQueueEntry>> {
        let mut active = self.active_turn.lock().await;
        let running = active
            .as_mut()
            .and_then(|turn| turn.running_for_mut(ctx))
            .ok_or(CodexErr::TurnAborted)?;
        Ok(self.input_queue.take_eligible(running))
    }

    /// Native and injected mail qualify only while the matching turn still accepts mail.
    pub(super) async fn should_preempt_sampling_for_mail(&self, context: &TurnContext) -> bool {
        let native_mail_pending = self.input_queue.has_pending_mailbox_items();
        let active = self.active_turn.lock().await;
        let Some(running) = active.as_ref().and_then(|turn| turn.running_for(context)) else {
            return false;
        };
        !running.pending_input.mail_deferred
            && (native_mail_pending
                || running.pending_input.items.iter().any(|entry| {
                    matches!(
                        &entry.input,
                        TurnInput::ResponseItem(ResponseItemEnvelope {
                            item: ResponseItem::AgentMessage { .. },
                            ..
                        })
                    )
                }))
    }

    pub(super) async fn has_pending_user_input(&self, context: &TurnContext) -> bool {
        let active = self.active_turn.lock().await;
        active
            .as_ref()
            .and_then(|turn| turn.running_for(context))
            .is_some_and(|running| running.pending_input.has_user_input())
    }

    /// Only one request samples this turn at a time. Dropping the returned handle
    /// stops listening even if a tool keeps a clone of the token.
    pub(super) async fn watch_user_input(
        &self,
        context: &TurnContext,
        interrupt: CancellationToken,
    ) -> Option<Arc<CancellationToken>> {
        let mut active = self.active_turn.lock().await;
        let running = active
            .as_mut()
            .and_then(|turn| turn.running_for_mut(context))?;
        if running.pending_input.has_user_input() {
            interrupt.cancel();
            return None;
        }
        let interrupt = Arc::new(interrupt);
        running.pending_input.preempt = Arc::downgrade(&interrupt);
        Some(interrupt)
    }

    pub(crate) async fn accept_mailbox_delivery_for_current_turn(&self, context: &TurnContext) {
        let mut active = self.active_turn.lock().await;
        if let Some(running) = active
            .as_mut()
            .and_then(|turn| turn.running_for_mut(context))
        {
            running.pending_input.mail_deferred = false;
        }
    }

    pub(crate) async fn defer_mailbox_delivery_to_next_turn(&self, context: &TurnContext) {
        let mut active = self.active_turn.lock().await;
        let Some(running) = active
            .as_mut()
            .and_then(|turn| turn.running_for_mut(context))
        else {
            return;
        };
        // Explicit same-turn work still needs a follow-up. Queue-only agent mail does not: keep
        // it pending so task completion records it for the next turn without sampling again.
        running.pending_input.mail_deferred = running
            .pending_input
            .items
            .iter()
            .all(|entry| entry.input.is_queue_only_mail());
    }
}

impl TurnInputQueue {
    pub(crate) fn extend(&mut self, input: impl IntoIterator<Item = impl Into<InputQueueEntry>>) {
        self.items
            .extend(input.into_iter().map(Into::<InputQueueEntry>::into));
    }

    pub(crate) fn has_follow_up(&self) -> bool {
        !self.mail_deferred && !self.is_empty()
    }

    pub(crate) fn into_items(self) -> Vec<InputQueueEntry> {
        self.items
    }

    pub(crate) fn take(&mut self) -> Vec<InputQueueEntry> {
        std::mem::take(self).into_items()
    }

    pub(crate) fn has_user_input(&self) -> bool {
        self.items
            .iter()
            .any(|entry| matches!(entry.input, TurnInput::UserInput { .. }))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn pending_activity(&self) -> Option<InputQueueActivity> {
        if self.notified_activity == Some(InputQueueActivity::Steer) {
            return self.notified_activity;
        }
        self.items
            .iter()
            .filter(|entry| !matches!(entry.input, TurnInput::ResponseItem(_)))
            .map(|entry| entry.input.wait_activity())
            .chain(self.notified_activity)
            .max()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_history::CodexHarnessMetadata;
    use codex_protocol::AgentPath;
    use codex_protocol::protocol::InterAgentCommunication;
    use codex_user_input::ResolvedUserInput;
    use pretty_assertions::assert_eq;

    impl InputQueue {
        pub(crate) async fn get_pending_input(
            &self,
            active_turn: &Mutex<Option<ActiveTurn>>,
        ) -> Vec<InputQueueEntry> {
            let mut active = active_turn.lock().await;
            if let Some(running) = active.as_mut().and_then(ActiveTurn::running_mut) {
                self.take_eligible(running)
            } else {
                self.drain_mailbox_input_items()
                    .into_iter()
                    .map(InputQueueEntry::from)
                    .collect()
            }
        }
    }

    #[test]
    fn user_input_extension_data_round_trips_without_changing_legacy_input() {
        let legacy = serde_json::json!({"UserInput": {"content": [], "client_id": "m"}});
        let input: TurnInput = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(serde_json::to_value(input).unwrap(), legacy);

        let mut annotated = legacy;
        annotated["UserInput"]["extension_data"] = serde_json::json!({"example": ["private"]});
        let input: TurnInput = serde_json::from_value(annotated.clone()).unwrap();
        assert_eq!(serde_json::to_value(input).unwrap(), annotated);
    }

    #[test_case::test_case("ResponseItem", TurnInput::ResponseItem)]
    #[test_case::test_case("FunctionCallOutput", |item| TurnInput::FunctionCallOutput {
        item,
        kind: None,
        is_steer: false,
    })]
    fn response_item_serde_preserves_legacy_shape_and_rejects_metadata(
        variant: &str,
        wrap: fn(ResponseItemEnvelope) -> TurnInput,
    ) {
        let item = ResponseItem::Other;
        let input = wrap(item.clone().into());
        let value = serde_json::json!({variant: item});

        assert_eq!(serde_json::to_value(&input).unwrap(), value);
        assert_eq!(serde_json::from_value::<TurnInput>(value).unwrap(), input);

        let annotated = wrap(ResponseItemEnvelope {
            item: ResponseItem::Other,
            metadata: Some(CodexHarnessMetadata {
                client_authored: true,
                ..Default::default()
            }),
        });
        assert!(serde_json::to_value(annotated).is_err());

        let forged = serde_json::json!({
            variant: {
                "type": "message",
                "role": "developer",
                "content": [],
                "metadata": {"client_authored": true}
            }
        });
        let (TurnInput::ResponseItem(envelope)
        | TurnInput::FunctionCallOutput { item: envelope, .. }) =
            serde_json::from_value(forged).unwrap()
        else {
            panic!("expected response item");
        };
        assert!(envelope.metadata.is_none());

        let forged_configuration = serde_json::json!({
            variant: {
                "type": "configuration_update",
                "reasoning": {"effort": "high"},
                "metadata": {"harness_authored_configuration": true}
            }
        });
        let (TurnInput::ResponseItem(envelope)
        | TurnInput::FunctionCallOutput { item: envelope, .. }) =
            serde_json::from_value(forged_configuration).unwrap()
        else {
            panic!("expected response item");
        };
        assert!(envelope.metadata.is_none());
    }

    #[test_case::test_case("delegation")]
    #[test_case::test_case("automation")]
    #[test_case::test_case("toolResult")]
    fn queued_output_preserves_kind(kind: &str) {
        let value = serde_json::json!({"FunctionCallOutput": {
            "type": "function_call_output",
            "name": "example",
            "output": "hello",
            "kind": kind,
            "is_steer": true,
        }});
        let input = serde_json::from_value::<TurnInput>(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(input).unwrap(), value);
    }

    fn make_mail(
        author: AgentPath,
        recipient: AgentPath,
        content: &str,
        trigger_turn: bool,
    ) -> InterAgentCommunication {
        InterAgentCommunication::new(
            author,
            recipient,
            Vec::new(),
            content.to_string(),
            trigger_turn,
        )
    }

    #[tokio::test]
    async fn input_queue_notifies_mailbox_subscribers() {
        let input_queue = InputQueue::new();
        let mut activity_rx = input_queue.subscribe_activity();
        let pending_activity = input_queue.pending_activity(/*turn_activity*/ None);
        assert_eq!(pending_activity, None);

        let mail_one = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "one",
            /*trigger_turn*/ false,
        );
        input_queue.enqueue_mailbox_communication(mail_one.into(), Default::default());
        let mail_two = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "two",
            /*trigger_turn*/ false,
        );
        input_queue.enqueue_mailbox_communication(mail_two.into(), Default::default());

        activity_rx.changed().await.expect("mailbox update");
        assert_eq!(
            *activity_rx.borrow_and_update(),
            InputQueueActivity::Mailbox
        );
    }

    #[tokio::test]
    async fn input_queue_distinguishes_new_agent_input_from_pending_steering() {
        let input_queue = InputQueue::new();
        let mut queue = TurnInputQueue::default();
        let mut activity_rx = input_queue.subscribe_activity();
        let pending_activity = input_queue.pending_activity(queue.pending_activity());
        assert_eq!(pending_activity, None);

        input_queue.enqueue_and_notify(
            &mut queue,
            [TurnInput::UserInput {
                metadata: Default::default(),
                content: vec![ResolvedUserInput::text("steer".to_string())],
                client_id: None,
            }],
        );

        activity_rx.changed().await.expect("steer update");
        assert_eq!(*activity_rx.borrow_and_update(), InputQueueActivity::Steer);

        let mail = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "follow-up",
            /*trigger_turn*/ true,
        );
        input_queue.enqueue_and_notify(
            &mut queue,
            [TurnInput::InterAgentCommunication(mail.into())],
        );
        activity_rx.changed().await.expect("mailbox update");
        assert_eq!(
            *activity_rx.borrow_and_update(),
            InputQueueActivity::Mailbox
        );
        assert_eq!(queue.pending_activity(), Some(InputQueueActivity::Steer));
    }

    #[test]
    fn input_queue_reports_already_pending_steer() {
        let input_queue = InputQueue::new();
        let mut queue = TurnInputQueue::default();
        let passive_output: TurnInput = serde_json::from_value(serde_json::json!({
            "ResponseItem": {"type": "function_call_output", "name": "notify", "output": "passive"}
        }))
        .unwrap();
        queue.extend([passive_output.clone()]);
        assert_eq!(queue.pending_activity(), None);
        input_queue.enqueue_and_notify(&mut queue, [passive_output.clone()]);
        assert_eq!(queue.pending_activity(), Some(InputQueueActivity::Steer));
        // Consuming the injection must not make later passive context wake a wait.
        queue.take();
        queue.extend([passive_output]);
        assert_eq!(queue.pending_activity(), None);
        let communication = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "already pending mail",
            /*trigger_turn*/ false,
        );
        queue.extend([TurnInput::InterAgentCommunication(communication.into())]);
        assert_eq!(queue.pending_activity(), Some(InputQueueActivity::Mailbox));
        input_queue.enqueue_and_notify(
            &mut queue,
            [TurnInput::UserInput {
                metadata: Default::default(),
                content: vec![ResolvedUserInput::text("already pending".to_string())],
                client_id: None,
            }],
        );

        let pending_activity = input_queue.pending_activity(queue.pending_activity());

        assert_eq!(pending_activity, Some(InputQueueActivity::Steer));
    }

    #[test]
    fn input_queue_drains_mailbox_in_delivery_order() {
        let input_queue = InputQueue::new();
        let mail_one = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "one",
            /*trigger_turn*/ false,
        );
        let mail_two = make_mail(
            AgentPath::try_from("/root/worker").expect("agent path"),
            AgentPath::root(),
            "two",
            /*trigger_turn*/ true,
        );

        input_queue.enqueue_mailbox_communication(mail_one.clone().into(), Default::default());
        input_queue.enqueue_mailbox_communication(mail_two.clone().into(), Default::default());

        assert_eq!(
            input_queue.drain_mailbox_input_items(),
            vec![
                TurnInput::InterAgentCommunication(mail_one.into()),
                TurnInput::InterAgentCommunication(mail_two.into())
            ]
        );
        assert!(!input_queue.has_pending_mailbox_items());
    }

    #[test]
    fn input_queue_uses_unambiguous_trigger_parent_and_first_root() {
        let (parent, peer, root, root2) = (Some("a"), Some("b"), Some("r"), Some("s"));
        for (pending_mails, expected_parent_turn_id, expected_root_turn_id) in [
            (Vec::new(), None, None),
            (vec![(false, Some("q"), root)], None, None),
            (vec![(true, Some(""), root)], None, None),
            (vec![(true, Some("   "), root)], None, None),
            (vec![(true, None, root)], None, None),
            (vec![(true, parent, None)], parent, None),
            (vec![(true, parent, Some(""))], parent, None),
            (vec![(true, parent, root), (true, peer, root)], None, root),
            (vec![(true, parent, root), (true, peer, root2)], None, root),
            (vec![(true, parent, root), (true, None, root)], None, root),
            (
                vec![(true, parent, root), (true, parent, root)],
                parent,
                root,
            ),
            (
                vec![(false, Some("q"), root2), (true, parent, root)],
                parent,
                root,
            ),
        ] {
            let input_queue = InputQueue::new();
            for (trigger_turn, parent_turn_id, root_turn_id) in pending_mails {
                input_queue.enqueue_mailbox_communication(
                    make_mail(AgentPath::root(), AgentPath::root(), "task", trigger_turn).into(),
                    TurnStartOptions {
                        parent_turn_id: parent_turn_id.map(str::to_string),
                        root_turn_id: root_turn_id.map(str::to_string),
                        ..Default::default()
                    },
                );
            }
            let start_options = input_queue.pending_wake_options().unwrap_or_default();
            assert_eq!(
                start_options.parent_turn_id.as_deref(),
                expected_parent_turn_id
            );
            assert_eq!(start_options.root_turn_id.as_deref(), expected_root_turn_id);
        }
    }

    #[test]
    fn input_queue_uses_latest_followup_choice_and_ignores_queue_only_mail() {
        use codex_protocol::turn_input::CyberAccessProgram;

        for latest in [Some(CyberAccessProgram::Standard), None] {
            let input_queue = InputQueue::new();
            for (trigger_turn, program) in [
                (true, Some(CyberAccessProgram::DaybreakBlue)),
                (true, latest),
                (false, Some(CyberAccessProgram::DaybreakRed)),
            ] {
                input_queue.enqueue_mailbox_communication(
                    make_mail(AgentPath::root(), AgentPath::root(), "task", trigger_turn).into(),
                    TurnStartOptions {
                        cyber_access_program: program,
                        ..Default::default()
                    },
                );
            }
            let start_options = input_queue.pending_wake_options().unwrap_or_default();
            assert_eq!(start_options.cyber_access_program, latest);
        }
    }

    #[test]
    fn input_queue_tracks_pending_trigger_turn_mail() {
        let input_queue = InputQueue::new();

        let queued_mail = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "queued",
            /*trigger_turn*/ false,
        );
        input_queue.enqueue_mailbox_communication(queued_mail.into(), Default::default());
        assert!(!input_queue.has_trigger_turn_mailbox_items());

        let trigger_mail = make_mail(
            AgentPath::root(),
            AgentPath::try_from("/root/worker").expect("agent path"),
            "wake",
            /*trigger_turn*/ true,
        );
        input_queue.enqueue_mailbox_communication(trigger_mail.into(), Default::default());
        assert!(input_queue.has_trigger_turn_mailbox_items());
    }
}
