//! Thread event buffering and replay state for the TUI app.
//!
//! This module owns the per-thread event store used when the TUI switches between the main
//! conversation, subagents, and side conversations. It keeps buffered app-server notifications,
//! pending interactive request replay state, active-turn tracking, and saved composer state close
//! together with the replay behavior that consumes them.

use super::*;
use crate::backend_id::BackendId;
use codex_app_server_protocol::McpToolCallProgressNotification;
use codex_app_server_protocol::McpToolCallStatus;
use codex_app_server_protocol::ThreadSettings;
use codex_utils_path_uri::PathUri;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

#[derive(Debug, Clone)]
pub(super) struct ThreadEventSnapshot {
    pub(super) session: Option<ThreadSessionState>,
    pub(super) delegated_turns: Vec<String>,
    pub(super) turns: Vec<Turn>,
    pub(super) events: Vec<ThreadBufferedEvent>,
    pub(super) active_reasoning_item: Option<codex_app_server_protocol::ItemStartedNotification>,
    pub(super) input_state: Option<ThreadInputState>,
}

#[derive(Debug, Clone)]
pub(super) enum ThreadBufferedEvent {
    Notification(Box<ServerNotification>),
    Request(Box<ServerRequest>),
    HistoryEntryResponse(HistoryLookupResponse),
    FeedbackSubmission(FeedbackThreadEvent),
    InterruptFailure(Arc<ThreadInterruptFailure>),
}

impl ThreadBufferedEvent {
    pub(super) fn turn(&self) -> Option<&Turn> {
        let Self::Notification(notification) = self else {
            return None;
        };
        match notification.as_ref() {
            ServerNotification::TurnStarted(n) => Some(&n.turn),
            ServerNotification::TurnCompleted(n) => Some(&n.turn),
            _ => None,
        }
    }
}

/// A snapshot can display this warning before the app loop receives its live copy.
/// Only replaying the event consumes live delivery, not inspecting a snapshot.
#[derive(Debug)]
pub(crate) struct ThreadInterruptFailure {
    pub(super) key: crate::backend_id::ThreadKey,
    pub(super) source: std::sync::Weak<Mutex<ThreadEventStore>>,
    pub(super) warning: codex_app_server_protocol::WarningNotification,
    pub(super) displayed: AtomicBool,
}

impl ThreadInterruptFailure {
    pub(super) fn display(&self, widget: &mut ChatWidget, replay: Option<ReplayKind>) {
        // A replay rebuilds the transcript. Live delivery can arrive on either side of it.
        if !self.displayed.swap(true, Ordering::Relaxed) || replay.is_some() {
            widget.handle_server_notification(
                ServerNotification::Warning(self.warning.clone()),
                replay,
            );
        }
    }
}

pub(super) fn confirmed_user_message_ids<'a>(
    turns: &'a [Turn],
    events: impl Iterator<Item = &'a ThreadBufferedEvent>,
) -> Vec<String> {
    turns
        .iter()
        .flat_map(Turn::item_payloads)
        .chain(events.filter_map(|event| {
            let ThreadBufferedEvent::Notification(notification) = event else {
                return None;
            };
            if let ServerNotification::ItemStarted(notification) = notification.as_ref() {
                Some(&notification.item.payload)
            } else if let ServerNotification::ItemCompleted(notification) = notification.as_ref() {
                Some(&notification.item.payload)
            } else {
                None
            }
        }))
        .filter_map(|item| {
            if let ThreadItemPayload::UserMessage { client_id, .. } = item {
                client_id.clone()
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
}

fn is_voice_handoff_item(item: &ThreadItemPayload) -> bool {
    matches!(item, ThreadItemPayload::UserMessage { content, .. }
        if crate::chatwidget::realtime_delegation_input(content).is_some())
}

fn hide_private_items_after_voice_handoff(
    items: &mut Vec<codex_app_server_protocol::ThreadItem>,
    delegated: bool,
) {
    let has_marker = items
        .iter()
        .any(|entry| is_voice_handoff_item(&entry.payload));
    // An evicted marker leaves no reliable order, so hide private items
    // conservatively. A present marker lets earlier typed output survive.
    let mut voice_started = delegated && !has_marker;
    items.retain(|entry| {
        let item = &entry.payload;
        if is_voice_handoff_item(item) {
            voice_started = true;
        }
        !voice_started || !crate::chatwidget::is_private_realtime_agent_item(item)
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FeedbackThreadEvent {
    pub(super) category: FeedbackCategory,
    pub(super) include_logs: bool,
    pub(super) feedback_audience: FeedbackAudience,
    pub(super) result: Result<crate::app_event::FeedbackReceipt, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ThreadEventAttachment {
    Live,
    ReplayOnly,
    ExternalWriter,
}

#[derive(Debug)]
pub(super) struct ThreadEventStore {
    pub(super) session: Option<ThreadSessionState>,
    pub(super) cloud_reads: super::cloud_task_reads::CloudTaskReads,
    pub(super) turns: Vec<Turn>,
    pub(super) buffer: VecDeque<ThreadBufferedEvent>,
    pub(super) attachment_prefix: Option<usize>,
    pub(super) pending_interactive_replay: PendingInteractiveReplayState,
    pub(super) active_turn_id: Option<String>,
    // One replaceable status per open item, outside the bounded event log so
    // polls cannot evict the lifecycle events that put the row on screen.
    mcp_progress: BTreeMap<String, Option<McpToolCallProgressNotification>>,
    // A continuous attachment still owes this turn's saved reply after navigation.
    pub(super) parked_cloud_probe: Option<String>,
    pub(super) pending_cloud_turn: Option<tokio::sync::oneshot::Receiver<String>>,
    // Replay still needs the current turn's start after it falls out of the event buffer.
    pub(super) evicted_active_turn: Option<Box<Turn>>,
    /// Ignore delayed starts and deltas for superseded replies, but accept real completions.
    pub(super) discarded_fragments: HashMap<String, String>,
    /// This snapshot was read after opening the live stream.
    pub(super) preloaded: bool,
    pub(super) buffer_truncated: bool,
    // Retain the active item even if its start falls out of the bounded replay buffer.
    pub(super) active_reasoning_item: Option<codex_app_server_protocol::ItemStartedNotification>,
    // Lifecycle identity must survive bounded replay-buffer eviction.
    pub(super) latest_turn_id: Option<String>,
    feedback_turn_stale: bool,
    pub(super) pending_interrupt_turn_id: Option<String>,
    pub(super) input_state: Option<ThreadInputState>,
    pub(super) capacity: usize,
    /// Output received since deactivation can change the transcript rebuilt on replay.
    pub(super) replay_may_have_output: bool,
    pub(super) buffered_agent_message_delta_bytes: usize,
    delegated_turns: VecDeque<String>,
    recap_progress: recap::RecapProgress,
}

impl ThreadEventStore {
    pub(super) fn event_survives_session_refresh(event: &mut ThreadBufferedEvent) -> bool {
        if let ThreadBufferedEvent::Notification(notification) = event
            && let ServerNotification::ItemCompleted(notification) = notification.as_mut()
            && let ThreadItemPayload::AgentMessage {
                questions: Some(_),
                text,
                ..
            } = &mut notification.item.payload
        {
            // Refreshed turns contain the text; retain only the live question state.
            text.clear();
            return true;
        }
        match event {
            ThreadBufferedEvent::Request(_) | ThreadBufferedEvent::FeedbackSubmission(_) => true,
            ThreadBufferedEvent::Notification(notification) => matches!(
                notification.as_ref(),
                ServerNotification::HookStarted(_)
                    | ServerNotification::HookCompleted(_)
                    | ServerNotification::McpServerStatusUpdated(_)
                    | ServerNotification::McpServerOauthLoginCompleted(_)
            ),
            ThreadBufferedEvent::InterruptFailure(failure) => {
                !failure.displayed.load(Ordering::Relaxed)
            }
            ThreadBufferedEvent::HistoryEntryResponse(_) => false,
        }
    }

    pub(super) fn new(capacity: usize) -> Self {
        Self {
            session: None,
            cloud_reads: Default::default(),
            turns: Vec::new(),
            buffer: VecDeque::new(),
            attachment_prefix: None,
            pending_interactive_replay: PendingInteractiveReplayState::default(),
            active_turn_id: None,
            mcp_progress: BTreeMap::new(),
            parked_cloud_probe: None,
            pending_cloud_turn: None,
            evicted_active_turn: None,
            discarded_fragments: HashMap::new(),
            preloaded: false,
            buffer_truncated: false,
            active_reasoning_item: None,
            latest_turn_id: None,
            feedback_turn_stale: false,
            pending_interrupt_turn_id: None,
            input_state: None,
            capacity,
            replay_may_have_output: false,
            buffered_agent_message_delta_bytes: 0,
            delegated_turns: VecDeque::new(),
            recap_progress: recap::RecapProgress::default(),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn new_with_session(
        capacity: usize,
        session: ThreadSessionState,
        turns: Vec<Turn>,
    ) -> Self {
        let mut store = Self::new(capacity);
        store.session = Some(session);
        store.set_turns(turns);
        store
    }

    pub(super) fn replays_discarded_fragment(&self, event: &ServerNotification) -> bool {
        let stale = |id: &str, turn| self.discarded_fragments.get(id) == Some(turn);
        match event {
            ServerNotification::AgentMessageDelta(n) => stale(&n.item_id, &n.turn_id),
            ServerNotification::ItemStarted(n) => stale(n.item.id(), &n.turn_id),
            _ => false,
        }
    }

    /// Ignore overlapping lifecycle events and don't reopen questions from completed turns.
    pub(super) fn repeats_cloud_history(&self, notification: &mut ServerNotification) -> bool {
        let saved = |id: &str| self.turns.iter().rev().find(|turn| turn.id == id);
        // Rollout can truncate results. Only a terminal item for the same call
        // supersedes both the queued start and the live completion.
        let settled_mcp = |turn: &Turn, item_id: &str| {
            turn.item_payloads().any(|item| {
                matches!(item, ThreadItemPayload::McpToolCall { id, status, .. }
                    if id == item_id && *status != McpToolCallStatus::InProgress)
            })
        };
        match notification {
            ServerNotification::TurnStarted(n) => saved(&n.turn.id).is_some(),
            ServerNotification::TurnCompleted(n) => saved(&n.turn.id).is_some_and(|turn| {
                turn.status != TurnStatus::InProgress && turn.status == n.turn.status
            }),
            ServerNotification::ItemStarted(n)
                if matches!(n.item.payload, ThreadItemPayload::McpToolCall { .. }) =>
            {
                saved(&n.turn_id).is_some_and(|turn| settled_mcp(turn, n.item.id()))
            }
            ServerNotification::ItemCompleted(n) => saved(&n.turn_id).is_some_and(|turn| {
                if let ThreadItemPayload::AgentMessage { questions, .. } = &mut n.item.payload
                    && turn.status != TurnStatus::InProgress
                {
                    *questions = None;
                }
                if matches!(n.item.payload, ThreadItemPayload::McpToolCall { .. }) {
                    return settled_mcp(turn, n.item.id());
                }
                matches!(n.item.payload, ThreadItemPayload::UserMessage { .. })
                    && turn.items.iter().any(|item| item.id() == n.item.id())
            }),
            _ => false,
        }
    }

    pub(super) fn set_session(&mut self, session: ThreadSessionState, turns: Vec<Turn>) {
        self.session = Some(session);
        self.set_turns(turns);
    }

    pub(super) fn rebase_buffer_after_session_refresh(&mut self) {
        self.rebase_buffer(Self::event_survives_session_refresh);
    }

    pub(super) fn rebase_buffer(&mut self, keep: impl FnMut(&mut ThreadBufferedEvent) -> bool) {
        self.buffer_truncated = false;
        let tail = self
            .attachment_prefix
            .take()
            .map(|prefix| self.buffer.split_off(prefix.min(self.buffer.len())));
        self.buffer.retain_mut(keep);
        self.buffered_agent_message_delta_bytes = 0;
        if let Some(tail) = tail {
            // Status broadcasts can predate the subscription. Only replay the latest
            // status against the snapshot, even if we missed the newer TurnStarted.
            let is_status = |event: &ThreadBufferedEvent| {
                matches!(event, ThreadBufferedEvent::Notification(n)
                    if matches!(n.as_ref(), ServerNotification::ThreadStatusChanged(_)))
            };
            let latest = tail.iter().rposition(is_status);
            for (index, event) in tail.into_iter().enumerate() {
                if Some(index) == latest || !is_status(&event) {
                    if let ThreadBufferedEvent::Notification(n) = &event {
                        self.cloud_reads.observe(n);
                    }
                    self.push_buffered_event(event);
                }
            }
        }
    }

    pub(super) fn set_turns(&mut self, turns: Vec<Turn>) {
        // A truncated attachment may have lost a revert newer than this snapshot.
        if self.attachment_prefix.is_some() && self.buffer_truncated {
            self.cloud_reads = Default::default();
        } else {
            self.cloud_reads.refresh(&turns);
        }
        self.discarded_fragments.retain(|id, owner| {
            turns
                .iter()
                .any(|turn| &turn.id == owner && !turn.items.iter().any(|row| row.id() == id))
        });
        self.parked_cloud_probe = None;
        self.evicted_active_turn = None;
        if self.active_reasoning_item.as_ref().is_some_and(|started| {
            turns.iter().any(|turn| {
                (turn.id == started.turn_id && turn.status != TurnStatus::InProgress)
                    || (turn.id != started.turn_id && turn.status == TurnStatus::InProgress)
            })
        }) {
            self.active_reasoning_item = None;
        }
        self.recap_progress
            .merge(recap::RecapProgress::from_turns(&turns));
        let active = turns
            .iter()
            .rev()
            .find(|turn| matches!(turn.status, TurnStatus::InProgress));
        let mut open_calls = BTreeMap::new();
        if let Some(turn) = active {
            for item in turn.item_payloads() {
                if let ThreadItemPayload::McpToolCall {
                    id,
                    status: codex_app_server_protocol::McpToolCallStatus::InProgress,
                    ..
                } = item
                {
                    open_calls.insert(id.as_str(), turn.id.as_str());
                }
            }
        }
        // The subscription can start or finish a call while the snapshot is in flight.
        // Apply that same replay tail before discarding progress absent from the snapshot.
        if let Some(prefix) = self.attachment_prefix {
            for event in self.buffer.iter().skip(prefix) {
                let ThreadBufferedEvent::Notification(notification) = event else {
                    continue;
                };
                match notification.as_ref() {
                    ServerNotification::ItemStarted(n)
                        if matches!(n.item.payload, ThreadItemPayload::McpToolCall { .. }) =>
                    {
                        open_calls.insert(n.item.id(), n.turn_id.as_str());
                    }
                    ServerNotification::ItemCompleted(n) => {
                        open_calls.remove(n.item.id());
                    }
                    ServerNotification::TurnStarted(n) => {
                        open_calls.retain(|_, turn| *turn == n.turn.id);
                    }
                    ServerNotification::TurnCompleted(n) => {
                        open_calls.retain(|_, turn| *turn != n.turn.id);
                    }
                    _ => {}
                }
            }
        }
        let mut previous = std::mem::take(&mut self.mcp_progress);
        for (id, turn_id) in open_calls {
            let progress = previous
                .remove(id)
                .flatten()
                .filter(|p| p.turn_id == turn_id);
            self.mcp_progress.insert(id.to_owned(), progress);
        }
        self.active_turn_id = active.map(|turn| turn.id.clone());
        self.feedback_turn_stale = false;
        self.latest_turn_id = turns.last().map(|turn| turn.id.clone());
        self.turns = turns;
    }

    pub(super) fn feedback_turn_id(&self, live: Option<&str>) -> Option<&str> {
        let latest = self.latest_turn_id.as_deref()?;
        // An idle resumed chat may have only a snapshot.
        let displayed = live.or_else(|| self.turns.last().map(|turn| turn.id.as_str()));
        (!self.feedback_turn_stale && displayed == Some(latest)).then_some(latest)
    }

    pub(super) fn set_active_turn_id(&mut self, turn_id: String) {
        if self.active_turn_id() != Some(turn_id.as_str()) {
            self.mcp_progress.clear();
        }
        self.pending_cloud_turn = None;
        self.latest_turn_id = Some(turn_id.clone());
        self.active_turn_id = Some(turn_id);
    }

    pub(super) fn push_notification(&mut self, notification: ServerNotification) {
        self.push_notification_inner(Cow::Owned(notification));
    }

    /// The worker sends the ID before forwarding its first transcript event.
    pub(super) fn poll_cloud_turn(&mut self) {
        use tokio::sync::oneshot::error::TryRecvError;
        if let Some(pending) = &mut self.pending_cloud_turn {
            match pending.try_recv() {
                Ok(id) => self.set_active_turn_id(id),
                Err(TryRecvError::Closed) => self.pending_cloud_turn = None,
                Err(TryRecvError::Empty) => {}
            }
        }
    }

    pub(super) fn has_parked_turn(&mut self) -> bool {
        self.poll_cloud_turn();
        self.active_turn_id().is_some() || self.pending_cloud_turn.is_some()
    }

    pub(super) fn push_notification_ref(&mut self, notification: &ServerNotification) {
        self.push_notification_inner(Cow::Borrowed(notification));
    }

    pub(super) fn is_realtime_delegated_turn(&self, turn_id: &str) -> bool {
        self.delegated_turns.iter().any(|id| id == turn_id)
            || self.turns.iter().any(|turn| {
                turn.id == turn_id
                    && turn
                        .items
                        .iter()
                        .any(|entry| is_voice_handoff_item(&entry.payload))
            })
    }

    fn push_notification_inner(&mut self, notification: Cow<'_, ServerNotification>) {
        self.cloud_reads.observe(&notification);
        let user_item = match notification.as_ref() {
            ServerNotification::ItemStarted(n) => Some((&n.turn_id, &n.item.payload)),
            ServerNotification::ItemCompleted(n) => Some((&n.turn_id, &n.item.payload)),
            _ => None,
        };
        if let Some((turn_id, ThreadItemPayload::UserMessage { content, .. })) = user_item
            && turn_id.len() <= 512
            && crate::chatwidget::realtime_delegation_input(content).is_some()
            && !self.delegated_turns.contains(turn_id)
        {
            self.delegated_turns.push_back(turn_id.clone());
        }
        self.pending_interactive_replay
            .note_server_notification(notification.as_ref());
        match notification.as_ref() {
            // A revert does not tell subscribers which turns remain.
            ServerNotification::ThreadReverted(_) => self.feedback_turn_stale = true,
            // Inline review can appear before the delegate emits TurnStarted.
            ServerNotification::ItemStarted(n)
                if matches!(n.item.payload, ThreadItemPayload::EnteredReviewMode { .. })
                    && self.latest_turn_id.as_ref() != Some(&n.turn_id) =>
            {
                self.feedback_turn_stale = true;
            }
            ServerNotification::ItemStarted(started)
                if (self.attachment_prefix.is_some()
                    || self.active_turn_id() == Some(started.turn_id.as_str()))
                    && matches!(started.item.payload, ThreadItemPayload::McpToolCall { .. }) =>
            {
                self.mcp_progress
                    .entry(started.item.id().to_owned())
                    .or_default();
            }
            ServerNotification::McpToolCallProgress(progress) => {
                if self.attachment_prefix.is_some() {
                    // The matching start may be in the snapshot we have yet to install.
                    self.mcp_progress
                        .insert(progress.item_id.clone(), Some(progress.clone()));
                } else if self.active_turn_id() == Some(progress.turn_id.as_str())
                    && let Some(latest) = self.mcp_progress.get_mut(&progress.item_id)
                {
                    *latest = Some(progress.clone());
                }
                return;
            }
            ServerNotification::ItemCompleted(completed)
                if (self.attachment_prefix.is_some()
                    || self.active_turn_id() == Some(completed.turn_id.as_str()))
                    && matches!(
                        completed.item.payload,
                        ThreadItemPayload::McpToolCall { .. }
                    ) =>
            {
                self.mcp_progress.remove(completed.item.id());
            }
            ServerNotification::TurnStarted(turn) => {
                self.feedback_turn_stale = false;
                self.set_active_turn_id(turn.turn.id.clone());
                if self
                    .active_reasoning_item
                    .as_ref()
                    .is_some_and(|started| started.turn_id != turn.turn.id)
                {
                    self.active_reasoning_item = None;
                }
            }
            ServerNotification::TurnCompleted(turn) => {
                if self.preloaded && turn.turn.status != TurnStatus::InProgress {
                    let retire_questions = |item: &mut ThreadItemPayload| {
                        if let ThreadItemPayload::AgentMessage { questions, .. } = item {
                            *questions = None;
                        }
                    };
                    if let Some(saved) = self.turns.iter_mut().find(|t| t.id == turn.turn.id) {
                        for item in &mut saved.items {
                            retire_questions(&mut item.payload);
                        }
                    }
                    for event in &mut self.buffer {
                        if let ThreadBufferedEvent::Notification(n) = event
                            && let ServerNotification::ItemCompleted(n) = n.as_mut()
                            && n.turn_id == turn.turn.id
                        {
                            retire_questions(&mut n.item.payload);
                        }
                    }
                }
                if self
                    .active_reasoning_item
                    .as_ref()
                    .is_some_and(|started| started.turn_id == turn.turn.id)
                {
                    self.active_reasoning_item = None;
                }
                if self.active_turn_id.is_none() {
                    self.latest_turn_id = Some(turn.turn.id.clone());
                }
                if matches!(turn.turn.status, TurnStatus::Completed) {
                    self.recap_progress.completed_turns += 1;
                }
                if self.active_turn_id.as_deref() == Some(turn.turn.id.as_str()) {
                    self.clear_active_turn_id();
                }
                if self.pending_interrupt_turn_id.as_deref() == Some(turn.turn.id.as_str()) {
                    self.pending_interrupt_turn_id = None;
                }
            }
            ServerNotification::Error(n)
                if self.active_turn_id.is_none()
                    && !n.will_retry
                    && n.error.codex_error_info
                        == Some(AppServerCodexErrorInfo::MisalignmentPolicyViolation) =>
            {
                self.latest_turn_id = Some(n.turn_id.clone());
            }
            ServerNotification::ThreadClosed(_) => {
                self.clear_active_turn_id();
                self.active_reasoning_item = None;
                self.pending_interrupt_turn_id = None;
            }
            ServerNotification::ItemStarted(
                started @ codex_app_server_protocol::ItemStartedNotification {
                    item:
                        codex_app_server_protocol::ThreadItem {
                            payload: ThreadItemPayload::Reasoning { .. },
                            ..
                        },
                    ..
                },
            ) => {
                // Only typed reasoning starts belong in the replay buffer. Decide while
                // the handoff order is known, before bounded eviction can obscure it.
                if self.is_realtime_delegated_turn(&started.turn_id) {
                    return;
                }
                self.active_reasoning_item = Some(started.clone());
            }
            ServerNotification::ItemCompleted(completed)
                if matches!(&completed.item.payload, ThreadItemPayload::Reasoning { .. })
                    && self.active_reasoning_item.as_ref().is_some_and(|started| {
                        started.turn_id == completed.turn_id
                            && started.item.id() == completed.item.id()
                    }) =>
            {
                self.active_reasoning_item = None;
            }
            _ => {}
        }

        // These notifications add no replayable content. Turn diffs only refresh the status
        // line, which replay_thread_snapshot already refreshes after rebuilding the widget.
        if matches!(
            notification.as_ref(),
            ServerNotification::RawResponseItemCompleted(_)
                | ServerNotification::TurnDiffUpdated(_)
                | ServerNotification::FileChangePatchUpdated(_)
                | ServerNotification::ServerRequestResolved(_)
                | ServerNotification::ThreadAttachmentUpdated(_)
                | ServerNotification::ThreadRealtimeItemAdded(_)
                | ServerNotification::ThreadRealtimeOutputAudioDelta(_)
                | ServerNotification::ThreadRealtimeSdp(_)
                | ServerNotification::ThreadRealtimeTranscriptDelta(_)
                | ServerNotification::ThreadRealtimeTranscriptDone(_)
                | ServerNotification::CommandExecOutputDelta(_)
                | ServerNotification::ProcessOutputDelta(_)
                | ServerNotification::ProcessExited(_)
                | ServerNotification::ThreadSampleTextDelta(_)
        ) {
            return;
        }

        self.push_replay_notification(notification);
        self.trim_delegated_turns();
    }

    fn trim_delegated_turns(&mut self) {
        while self.delegated_turns.len() > self.capacity {
            // Keep an evicted user marker while this turn still has buffered output.
            let stale = self.delegated_turns.iter().position(|turn_id| {
                !self.buffer.iter().any(|event| {
                    matches!(event, ThreadBufferedEvent::Notification(n) if match n.as_ref() {
                        ServerNotification::ItemCompleted(item) => &item.turn_id == turn_id,
                        ServerNotification::AgentMessageDelta(delta) => &delta.turn_id == turn_id,
                        ServerNotification::ReasoningSummaryTextDelta(delta) => &delta.turn_id == turn_id,
                        ServerNotification::ReasoningTextDelta(delta) => &delta.turn_id == turn_id,
                        ServerNotification::ReasoningSummaryPartAdded(part) => &part.turn_id == turn_id,
                        ServerNotification::TurnCompleted(turn) => &turn.turn.id == turn_id,
                        _ => false,
                    })
                })
            });
            self.delegated_turns.remove(stale.unwrap_or(0));
        }
    }

    pub(super) fn push_request(&mut self, request: ServerRequest) {
        // Returning to a tree restores reply handles even if the original store
        // still holds the unanswered prompt.
        if self.pending_interactive_replay.should_replay_snapshot_request(&request)
            && self.buffer.iter().any(|event|
                matches!(event, ThreadBufferedEvent::Request(pending) if **pending == request))
        {
            return;
        }
        self.pending_interactive_replay
            .note_server_request(&request);
        self.push_buffered_event(ThreadBufferedEvent::Request(Box::new(request)));
    }

    pub(super) fn pending_replay_requests(&self) -> Vec<ServerRequest> {
        self.buffer
            .iter()
            .filter_map(|event| match event {
                ThreadBufferedEvent::Request(request)
                    if self
                        .pending_interactive_replay
                        .should_replay_snapshot_request(request.as_ref()) =>
                {
                    Some(request.as_ref().clone())
                }
                ThreadBufferedEvent::Request(_)
                | ThreadBufferedEvent::Notification(_)
                | ThreadBufferedEvent::HistoryEntryResponse(_)
                | ThreadBufferedEvent::InterruptFailure(_)
                | ThreadBufferedEvent::FeedbackSubmission(_) => None,
            })
            .collect()
    }

    pub(super) fn file_change_changes(
        &self,
        turn_id: &str,
        item_id: &str,
    ) -> Option<Vec<codex_app_server_protocol::FileUpdateChange>> {
        file_change_changes(self.buffer.iter(), &self.turns, turn_id, item_id)
    }

    pub(super) fn retain_notifications(&mut self) {
        self.buffer.retain(|event| {
            matches!(
                event,
                ThreadBufferedEvent::Notification(_) | ThreadBufferedEvent::InterruptFailure(_)
            )
        });
    }

    /// A continuous attachment's snapshot ends exactly where the unread events
    /// begin. A new history page may be ahead of or behind that boundary.
    pub(super) fn can_resume_parked_turn(&mut self, session: &ThreadSessionState) -> bool {
        self.poll_cloud_turn();
        !session.read_only_history && !self.buffer_truncated && self.active_turn_id().is_some()
    }

    pub(super) fn resume_parked_turn(
        &mut self,
        session: &ThreadSessionState,
    ) -> Option<ThreadEventSnapshot> {
        if !self.can_resume_parked_turn(session) {
            return None;
        }
        self.session = Some(session.clone());
        // Requests and input follow their existing navigation handoff.
        self.input_state = None;
        self.pending_interactive_replay = PendingInteractiveReplayState::default();
        self.retain_notifications();
        Some(self.snapshot())
    }

    pub(super) fn snapshot(&self) -> ThreadEventSnapshot {
        let mut snapshot = ThreadEventSnapshot {
            session: self.session.clone(),
            delegated_turns: self.delegated_turns.iter().cloned().collect(),
            turns: self.turns.clone(),
            // Thread switches replay buffered events into a rebuilt ChatWidget. Only replay
            // interactive prompts that are still pending, or answered approvals/input will reappear.
            events: self
                .buffer
                .iter()
                .filter(|event| match event {
                    ThreadBufferedEvent::Request(request) => self
                        .pending_interactive_replay
                        .should_replay_snapshot_request(request.as_ref()),
                    ThreadBufferedEvent::Notification(_)
                    | ThreadBufferedEvent::HistoryEntryResponse(_)
                    | ThreadBufferedEvent::InterruptFailure(_)
                    | ThreadBufferedEvent::FeedbackSubmission(_) => true,
                })
                .cloned()
                .chain(self.mcp_progress.values().flatten().map(|progress| {
                    ThreadBufferedEvent::Notification(Box::new(
                        ServerNotification::McpToolCallProgress(progress.clone()),
                    ))
                }))
                .collect(),
            active_reasoning_item: self.active_reasoning_item.clone(),
            input_state: self.input_state.clone(),
        };
        if let Some(started) = self.evicted_active_turn.as_deref()
            && self.active_turn_id() == Some(started.id.as_str())
            && !snapshot.turns.iter().any(|turn| turn.id == started.id)
        {
            snapshot.turns.push(started.clone());
        }
        if let Some(latest_turn_id) = &self.latest_turn_id {
            replay_filter::omit_resolved_misalignment_errors(&mut snapshot, latest_turn_id);
        }
        let delegated = snapshot
            .turns
            .iter()
            .filter(|turn| {
                turn.items.iter().any(|item| {
                    matches!(&item.payload, ThreadItemPayload::UserMessage { content, .. }
                    if crate::chatwidget::realtime_delegation_input(content).is_some())
                })
            })
            .map(|turn| turn.id.clone())
            .chain(self.delegated_turns.iter().cloned())
            .collect::<std::collections::HashSet<_>>();
        for turn in &mut snapshot.turns {
            // Keep the failure in the store for the page that owns its notice.
            if self.preloaded
                && turn.status == TurnStatus::Failed
                && turn.items_view == codex_app_server_protocol::TurnItemsView::NotLoaded
                && turn.items.is_empty()
            {
                turn.error = None;
            }
            hide_private_items_after_voice_handoff(&mut turn.items, delegated.contains(&turn.id));
        }
        let buffered_markers = snapshot
            .events
            .iter()
            .filter_map(|event| match event {
                ThreadBufferedEvent::Notification(notification) => match notification.as_ref() {
                    ServerNotification::ItemStarted(n)
                        if is_voice_handoff_item(&n.item.payload) =>
                    {
                        Some(n.turn_id.clone())
                    }
                    ServerNotification::ItemCompleted(n)
                        if is_voice_handoff_item(&n.item.payload) =>
                    {
                        Some(n.turn_id.clone())
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect::<std::collections::HashSet<_>>();
        let mut voice_started = delegated
            .difference(&buffered_markers)
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        let mut typed_items = self
            .active_reasoning_item
            .iter()
            .map(|started| (started.turn_id.clone(), started.item.id().to_string()))
            .collect::<std::collections::HashSet<_>>();
        snapshot.events.retain_mut(|event| {
            let ThreadBufferedEvent::Notification(notification) = event else {
                return true;
            };
            match notification.as_ref() {
                ServerNotification::ItemStarted(n) if is_voice_handoff_item(&n.item.payload) => {
                    voice_started.insert(n.turn_id.clone());
                }
                ServerNotification::ItemCompleted(n) if is_voice_handoff_item(&n.item.payload) => {
                    voice_started.insert(n.turn_id.clone());
                }
                ServerNotification::ItemStarted(n) => {
                    if let ThreadItemPayload::AgentMessage { id, .. } | ThreadItemPayload::Reasoning { id, .. } =
                        &n.item.payload
                    {
                        let key = (n.turn_id.clone(), id.clone());
                        if voice_started.contains(&n.turn_id) {
                            typed_items.remove(&key);
                            return false;
                        } else {
                            typed_items.insert(key);
                        }
                    }
                }
                _ => {}
            }
            match notification.as_mut() {
                ServerNotification::AgentMessageDelta(n) => {
                    !voice_started.contains(&n.turn_id)
                        || typed_items.contains(&(n.turn_id.clone(), n.item_id.clone()))
                }
                ServerNotification::ReasoningSummaryTextDelta(n) => {
                    !voice_started.contains(&n.turn_id)
                        || typed_items.contains(&(n.turn_id.clone(), n.item_id.clone()))
                }
                ServerNotification::ReasoningTextDelta(n) => {
                    !voice_started.contains(&n.turn_id)
                        || typed_items.contains(&(n.turn_id.clone(), n.item_id.clone()))
                }
                ServerNotification::ReasoningSummaryPartAdded(n) => {
                    !voice_started.contains(&n.turn_id)
                        || typed_items.contains(&(n.turn_id.clone(), n.item_id.clone()))
                }
                ServerNotification::ItemCompleted(n) if voice_started.contains(&n.turn_id) => {
                    matches!(&n.item.payload, ThreadItemPayload::AgentMessage { id, .. } | ThreadItemPayload::Reasoning { id, .. }
                        if typed_items.contains(&(n.turn_id.clone(), id.clone())))
                        || !crate::chatwidget::is_private_realtime_agent_item(&n.item.payload)
                }
                ServerNotification::TurnCompleted(n) if delegated.contains(&n.turn.id) => {
                    hide_private_items_after_voice_handoff(
                        &mut n.turn.items,
                        /*delegated*/ true,
                    );
                    true
                }
                _ => true,
            }
        });
        snapshot
    }

    pub(super) fn recap_progress(&self) -> recap::RecapProgress {
        self.recap_progress
    }

    pub(super) fn merge_recap_progress(&mut self, progress: recap::RecapProgress) {
        self.recap_progress.merge(progress);
    }

    pub(super) fn note_outbound_op<T>(&mut self, op: T)
    where
        T: Into<AppCommand>,
    {
        self.pending_interactive_replay.note_outbound_op(op);
    }

    pub(super) fn op_can_change_pending_replay_state<T>(op: T) -> bool
    where
        T: Into<AppCommand>,
    {
        PendingInteractiveReplayState::op_can_change_state(op)
    }

    pub(super) fn has_pending_thread_approvals(&self) -> bool {
        self.pending_interactive_replay
            .has_pending_thread_approvals()
    }

    pub(super) fn side_parent_pending_status(&self) -> Option<SideParentStatus> {
        if self
            .pending_interactive_replay
            .has_pending_thread_user_input()
        {
            Some(SideParentStatus::NeedsInput)
        } else if self
            .pending_interactive_replay
            .has_pending_thread_approvals()
        {
            Some(SideParentStatus::NeedsApproval)
        } else {
            None
        }
    }

    pub(super) fn active_turn_id(&self) -> Option<&str> {
        self.active_turn_id.as_deref()
    }

    pub(super) fn clear_active_turn_id(&mut self) {
        self.mcp_progress.clear();
        self.active_turn_id = None;
        self.evicted_active_turn = None;
    }
}

fn turn_id_matches(request_turn_id: &str, candidate_turn_id: &str) -> bool {
    request_turn_id.is_empty() || request_turn_id == candidate_turn_id
}

pub(super) fn file_change_changes<'a>(
    events: impl DoubleEndedIterator<Item = &'a ThreadBufferedEvent>,
    turns: &'a [Turn],
    turn_id: &str,
    item_id: &str,
) -> Option<Vec<codex_app_server_protocol::FileUpdateChange>> {
    let event_items = events.rev().filter_map(|event| {
        let ThreadBufferedEvent::Notification(notification) = event else {
            return None;
        };
        let (candidate_turn_id, item) = match notification.as_ref() {
            ServerNotification::ItemStarted(notification) => {
                (&notification.turn_id, &notification.item.payload)
            }
            ServerNotification::ItemCompleted(notification) => {
                (&notification.turn_id, &notification.item.payload)
            }
            _ => return None,
        };
        turn_id_matches(turn_id, candidate_turn_id).then_some(item)
    });
    event_items
        .chain(
            turns
                .iter()
                .rev()
                .filter(|turn| turn_id_matches(turn_id, &turn.id))
                .flat_map(|turn| turn.item_payloads().rev()),
        )
        .find_map(|item| file_change_item_changes(item, item_id))
}

fn file_change_item_changes(
    item: &ThreadItemPayload,
    item_id: &str,
) -> Option<Vec<codex_app_server_protocol::FileUpdateChange>> {
    match item {
        ThreadItemPayload::FileChange { id, changes, .. } if id == item_id => Some(changes.clone()),
        _ => None,
    }
}

#[derive(Debug)]
pub(super) struct ThreadEventChannel {
    /// Set on backend handoff so a retained channel is detached through its owning session.
    pub(super) backend_id: Option<BackendId>,
    /// Pending work for the foreground app loop, independent of bounded replay.
    pub(super) pending_events: VecDeque<ThreadBufferedEvent>,
    pub(super) store: Arc<Mutex<ThreadEventStore>>,
    /// Live Attach restored delivery without reading the history from the gap.
    pub(super) history_may_be_incomplete: bool,
    /// Live settings can reconfirm the workspace without recovering skipped history.
    pub(super) local_workspace_after_gap: Option<PathUri>,
    pub(super) recovered_cloud_history: bool,
    /// A probe or replacement stream observed this turn end, but its items have not been reconciled yet.
    pub(super) confirmed_cloud_turn: Option<String>,
    attachment: ThreadEventAttachment,
    pub(super) archived: bool,
}

impl ThreadEventChannel {
    pub(super) fn new(capacity: usize) -> Self {
        Self::with_store(Arc::new(Mutex::new(ThreadEventStore::new(capacity))))
    }

    pub(super) fn with_store(store: Arc<Mutex<ThreadEventStore>>) -> Self {
        Self {
            pending_events: VecDeque::new(),
            store,
            backend_id: None,
            history_may_be_incomplete: false,
            local_workspace_after_gap: None,
            recovered_cloud_history: false,
            confirmed_cloud_turn: None,
            attachment: ThreadEventAttachment::Live,
            archived: false,
        }
    }

    pub(super) fn mark_history_gap(&mut self) {
        self.history_may_be_incomplete = true;
        self.local_workspace_after_gap = None;
    }

    pub(super) fn observe_live_workspace(&mut self, owner: BackendId, settings: &ThreadSettings) {
        if !self.history_may_be_incomplete || self.backend_id.is_some_and(|id| id != owner) {
            return;
        }
        if let Some(environments) = &settings.environments {
            self.local_workspace_after_gap =
                crate::session_state::default_environment_cwd(environments)
                    .filter(|env| env.is_server_local)
                    .and_then(|env| env.path.to_inferred_path_uri());
        }
        if self.local_workspace_after_gap != settings.cwd.to_inferred_path_uri() {
            self.local_workspace_after_gap = None;
        }
    }

    pub(super) fn mark_live(&mut self) {
        self.recovered_cloud_history = false;
        self.confirmed_cloud_turn = None;
        self.attachment = ThreadEventAttachment::Live;
    }

    pub(super) fn mark_replay_only(&mut self) {
        self.recovered_cloud_history = false;
        self.attachment = ThreadEventAttachment::ReplayOnly;
    }

    pub(super) fn mark_external_writer(&mut self) {
        self.recovered_cloud_history = false;
        self.attachment = ThreadEventAttachment::ExternalWriter;
    }

    pub(super) fn attachment(&self) -> ThreadEventAttachment {
        self.attachment
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn new_with_session(
        capacity: usize,
        session: ThreadSessionState,
        turns: Vec<Turn>,
    ) -> Self {
        Self::with_store(Arc::new(Mutex::new(ThreadEventStore::new_with_session(
            capacity, session, turns,
        ))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::PathBufExt;
    use crate::test_support::test_path_buf;
    use codex_app_server_protocol::AskForApproval;
    use codex_app_server_protocol::CommandExecutionRequestApprovalParams;
    use codex_app_server_protocol::HookCompletedNotification;
    use codex_app_server_protocol::HookEventName as AppServerHookEventName;
    use codex_app_server_protocol::HookExecutionMode as AppServerHookExecutionMode;
    use codex_app_server_protocol::HookHandlerType as AppServerHookHandlerType;
    use codex_app_server_protocol::HookOutputEntry as AppServerHookOutputEntry;
    use codex_app_server_protocol::HookOutputEntryKind as AppServerHookOutputEntryKind;
    use codex_app_server_protocol::HookRunStatus as AppServerHookRunStatus;
    use codex_app_server_protocol::HookRunSummary as AppServerHookRunSummary;
    use codex_app_server_protocol::HookScope as AppServerHookScope;
    use codex_app_server_protocol::HookStartedNotification;
    use codex_app_server_protocol::ItemCompletedNotification;
    use codex_app_server_protocol::ItemStartedNotification;
    use codex_app_server_protocol::ReasoningSummaryTextDeltaNotification;
    use codex_app_server_protocol::RequestId as AppServerRequestId;
    use codex_app_server_protocol::ThreadAttachmentOperation;
    use codex_app_server_protocol::ThreadAttachmentUpdatedNotification;
    use codex_app_server_protocol::ThreadItem;
    use codex_app_server_protocol::ThreadRealtimeAudioChunk;
    use codex_app_server_protocol::ThreadRealtimeOutputAudioDeltaNotification;
    use codex_app_server_protocol::TurnCompletedNotification;
    use codex_app_server_protocol::TurnDiffUpdatedNotification;
    use codex_app_server_protocol::TurnStartedNotification;
    use codex_app_server_protocol::UserInput;
    use codex_config::types::ApprovalsReviewer;
    use codex_protocol::models::PermissionProfile;
    use pretty_assertions::assert_eq;
    use std::path::PathBuf;

    fn test_thread_session(thread_id: ThreadId, cwd: PathBuf) -> ThreadSessionState {
        ThreadSessionState {
            read_only_history: false,
            thread_settings_confirmed: true,
            confirmed_permissions: None,
            default_environment_cwd: None,
            daybreak_enabled: false,
            windows_sandbox_host: crate::app::WindowsSandboxHost::Local,
            thread_id,
            forked_from_id: None,
            fork_parent_title: None,
            thread_name: None,
            model: "gpt-test".to_string(),
            model_provider_id: "test-provider".to_string(),
            service_tier: None,
            approval_policy: AskForApproval::Never,
            approvals_reviewer: ApprovalsReviewer::User,
            permission_profile: PermissionProfile::read_only(),
            active_permission_profile: None,
            cwd: cwd.abs().into(),
            runtime_workspace_roots: Vec::new(),
            instruction_source_paths: Vec::new(),
            reasoning_effort: None,
            collaboration_mode: None,
            message_history: None,
            network_proxy: None,
            rollout_path: Some(PathBuf::new()),
        }
    }

    fn test_turn(turn_id: &str, status: TurnStatus, items: Vec<ThreadItemPayload>) -> Turn {
        Turn {
            id: turn_id.to_string(),
            client_turn_id: None,
            root_turn_id: None,
            items_view: codex_app_server_protocol::TurnItemsView::Full,
            items: items.into_iter().map(ThreadItem::untimed).collect(),
            status,
            error: None,
            started_at: None,
            completed_at: None,
            duration_ms: None,
        }
    }

    fn turn_started_notification(thread_id: ThreadId, turn_id: &str) -> ServerNotification {
        ServerNotification::TurnStarted(TurnStartedNotification {
            thread_id: thread_id.to_string(),
            turn: Turn {
                started_at: Some(0),
                ..test_turn(turn_id, TurnStatus::InProgress, Vec::new())
            },
        })
    }

    fn turn_completed_notification(
        thread_id: ThreadId,
        turn_id: &str,
        status: TurnStatus,
    ) -> ServerNotification {
        ServerNotification::TurnCompleted(TurnCompletedNotification {
            thread_id: thread_id.to_string(),
            turn: Turn {
                completed_at: Some(0),
                duration_ms: Some(1),
                ..test_turn(turn_id, status, Vec::new())
            },
        })
    }

    fn hook_started_notification(thread_id: ThreadId, turn_id: &str) -> ServerNotification {
        ServerNotification::HookStarted(HookStartedNotification {
            thread_id: thread_id.to_string(),
            turn_id: Some(turn_id.to_string()),
            run: AppServerHookRunSummary {
                id: "user-prompt-submit:0:/tmp/hooks.json".to_string(),
                event_name: AppServerHookEventName::UserPromptSubmit,
                handler_type: AppServerHookHandlerType::Command,
                execution_mode: AppServerHookExecutionMode::Sync,
                scope: AppServerHookScope::Turn,
                source_path: test_path_buf("/tmp/hooks.json").abs().into(),
                source: codex_app_server_protocol::HookSource::User,
                display_order: 0,
                status: AppServerHookRunStatus::Running,
                status_message: Some("checking go-workflow input policy".to_string()),
                started_at: 1,
                completed_at: None,
                duration_ms: None,
                entries: Vec::new(),
            },
        })
    }

    fn hook_completed_notification(thread_id: ThreadId, turn_id: &str) -> ServerNotification {
        ServerNotification::HookCompleted(HookCompletedNotification {
            thread_id: thread_id.to_string(),
            turn_id: Some(turn_id.to_string()),
            run: AppServerHookRunSummary {
                id: "user-prompt-submit:0:/tmp/hooks.json".to_string(),
                event_name: AppServerHookEventName::UserPromptSubmit,
                handler_type: AppServerHookHandlerType::Command,
                execution_mode: AppServerHookExecutionMode::Sync,
                scope: AppServerHookScope::Turn,
                source_path: test_path_buf("/tmp/hooks.json").abs().into(),
                source: codex_app_server_protocol::HookSource::User,
                display_order: 0,
                status: AppServerHookRunStatus::Stopped,
                status_message: Some("checking go-workflow input policy".to_string()),
                started_at: 1,
                completed_at: Some(11),
                duration_ms: Some(10),
                entries: vec![
                    AppServerHookOutputEntry {
                        kind: AppServerHookOutputEntryKind::Warning,
                        text: "go-workflow must start from PlanMode".to_string(),
                    },
                    AppServerHookOutputEntry {
                        kind: AppServerHookOutputEntryKind::Stop,
                        text: "prompt blocked".to_string(),
                    },
                ],
            },
        })
    }

    fn exec_approval_request(
        thread_id: ThreadId,
        turn_id: &str,
        item_id: &str,
        approval_id: Option<&str>,
    ) -> ServerRequest {
        ServerRequest::CommandExecutionRequestApproval {
            request_id: AppServerRequestId::Integer(1),
            params: CommandExecutionRequestApprovalParams {
                kind: Default::default(),
                thread_id: thread_id.to_string(),
                turn_id: turn_id.to_string(),
                item_id: item_id.to_string(),
                started_at_ms: 0,
                approval_id: approval_id.map(str::to_string),
                environment_id: None,
                reason: Some("needs approval".to_string()),
                network_approval_context: None,
                command: Some("echo hello".to_string()),
                cwd: Some(test_path_buf("/tmp/project").abs().into()),
                command_actions: None,
                additional_permissions: None,
                proposed_execpolicy_amendment: None,
                proposed_network_policy_amendments: None,
                available_decisions: None,
            },
        }
    }

    #[test]
    fn thread_event_store_tracks_active_turn_lifecycle() {
        let mut store = ThreadEventStore::new(/*capacity*/ 8);
        assert_eq!(store.active_turn_id(), None);

        let thread_id = ThreadId::new();
        store.push_notification(turn_started_notification(thread_id, "turn-1"));
        assert_eq!(store.active_turn_id(), Some("turn-1"));

        store.push_notification(turn_completed_notification(
            thread_id,
            "turn-2",
            TurnStatus::Completed,
        ));
        assert_eq!(store.active_turn_id(), Some("turn-1"));

        store.push_notification(turn_completed_notification(
            thread_id,
            "turn-1",
            TurnStatus::Interrupted,
        ));
        assert_eq!(store.active_turn_id(), None);
    }

    #[test]
    fn thread_event_store_preserves_recap_progress_across_replay() {
        let thread_id = ThreadId::new();
        let mut store = ThreadEventStore::new(/*capacity*/ 8);
        store.set_turns(vec![
            test_turn("turn-1", TurnStatus::Completed, Vec::new()),
            test_turn("turn-2", TurnStatus::Failed, Vec::new()),
        ]);
        store.push_notification(turn_completed_notification(
            thread_id,
            "turn-3",
            TurnStatus::Completed,
        ));
        store.push_notification(turn_completed_notification(
            thread_id,
            "turn-4",
            TurnStatus::Interrupted,
        ));
        store.merge_recap_progress(recap::RecapProgress {
            completed_turns: 2,
            last_recapped_turn_count: Some(2),
        });

        assert_eq!(
            store.recap_progress(),
            recap::RecapProgress {
                completed_turns: 2,
                last_recapped_turn_count: Some(2),
            }
        );
    }

    #[test]
    fn revert_invalidates_feedback_until_a_fresh_turn_or_snapshot() {
        let thread_id = ThreadId::new();
        let mut store = ThreadEventStore::new(/*capacity*/ 8);
        store.set_turns(vec![test_turn("b", TurnStatus::Completed, vec![])]);
        let revert = ServerNotification::ThreadReverted(
            codex_app_server_protocol::ThreadRevertedNotification {
                thread_id: thread_id.to_string(),
            },
        );
        store.push_notification_ref(&revert);
        assert_eq!(store.feedback_turn_id(Some("b")), None);
        assert_eq!(store.feedback_turn_id(/*live*/ None), None);

        store.push_notification(turn_started_notification(thread_id, "c"));
        assert_eq!(store.feedback_turn_id(Some("b")), None);
        assert_eq!(store.feedback_turn_id(Some("c")), Some("c"));

        store.push_notification(revert);
        store.set_turns(vec![test_turn("a", TurnStatus::Completed, vec![])]);
        assert_eq!(store.feedback_turn_id(/*live*/ None), Some("a"));
    }

    #[test]
    fn thread_event_store_restores_active_turn_from_snapshot_turns() {
        let thread_id = ThreadId::new();
        let session = test_thread_session(thread_id, test_path_buf("/tmp/project"));
        let turns = vec![
            test_turn("turn-1", TurnStatus::Completed, Vec::new()),
            test_turn("turn-2", TurnStatus::InProgress, Vec::new()),
        ];

        let store =
            ThreadEventStore::new_with_session(/*capacity*/ 8, session.clone(), turns.clone());
        assert_eq!(store.active_turn_id(), Some("turn-2"));

        let mut refreshed_store = ThreadEventStore::new(/*capacity*/ 8);
        refreshed_store.set_session(session, turns);
        assert_eq!(refreshed_store.active_turn_id(), Some("turn-2"));

        let status = |status| {
            ServerNotification::ThreadStatusChanged(
                codex_app_server_protocol::ThreadStatusChangedNotification {
                    thread_id: thread_id.to_string(),
                    status,
                },
            )
        };
        let idle = status(codex_app_server_protocol::ThreadStatus::Idle);
        // Before subscription we can see both broadcasts but miss turn-2's start.
        refreshed_store.attachment_prefix = Some(0);
        refreshed_store.push_notification(idle.clone());
        refreshed_store.push_notification(status(
            codex_app_server_protocol::ThreadStatus::Active {
                active_flags: Vec::new(),
            },
        ));
        refreshed_store.set_turns(store.turns.clone());
        refreshed_store.rebase_buffer_after_session_refresh();
        assert_eq!(refreshed_store.active_turn_id(), Some("turn-2"));
        assert_eq!(refreshed_store.snapshot().events.len(), 1);

        // Idle can also arrive after subscription before the history is installed.
        refreshed_store.attachment_prefix = Some(0);
        refreshed_store.push_notification(idle.clone());
        refreshed_store.set_turns(store.turns);
        refreshed_store.rebase_buffer_after_session_refresh();
        assert_eq!(refreshed_store.active_turn_id(), None);
        refreshed_store.push_notification(turn_started_notification(thread_id, "turn-3"));
        refreshed_store.push_notification(idle);
        assert_eq!(refreshed_store.active_turn_id(), Some("turn-3"));
    }

    #[test]
    fn thread_event_store_clear_active_turn_id_resets_cached_turn() {
        let mut store = ThreadEventStore::new(/*capacity*/ 8);
        let thread_id = ThreadId::new();
        store.push_notification(turn_started_notification(thread_id, "turn-1"));

        store.clear_active_turn_id();

        assert_eq!(store.active_turn_id(), None);
    }

    #[test]
    fn mcp_tool_call_progress_replays_only_the_last_live_update_after_a_thread_switch() {
        let thread = ThreadId::new();
        let mut store = ThreadEventStore::new(/*capacity*/ 4);
        let item = |status: &str, result: Option<&str>| {
            serde_json::from_value(serde_json::json!({
                "type": "mcpToolCall", "id": "query", "server": "warehouse", "tool": "query",
                "status": status, "arguments": {},
                "result": result.map(|text| serde_json::json!({"content": [{"type": "text", "text": text}]}))
            }))
            .expect("MCP query")
        };
        let progress = |message: &str| {
            ServerNotification::McpToolCallProgress(McpToolCallProgressNotification {
                thread_id: thread.to_string(),
                turn_id: "turn".into(),
                item_id: "query".into(),
                message: message.into(),
            })
        };
        let messages = |store: &ThreadEventStore| {
            store
                .snapshot()
                .events
                .into_iter()
                .filter_map(|event| match event {
                    ThreadBufferedEvent::Notification(notification) => match *notification {
                        ServerNotification::McpToolCallProgress(p) => Some(p.message),
                        _ => None,
                    },
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        store.push_notification(turn_started_notification(thread, "turn"));
        store.attachment_prefix = Some(store.buffer.len());
        let mut start = ServerNotification::ItemStarted(ItemStartedNotification::new(
            thread.to_string(),
            "turn".into(),
            item("inProgress", /*result*/ None),
            /*started_at_ms*/ 1,
        ));
        store.push_notification(start.clone());
        for status in ["Queued", "Scanning", "Aggregating", "Finishing"] {
            store.push_notification(progress(status));
        }
        assert_eq!(messages(&store), ["Finishing"]);
        assert!(!store.buffer_truncated);
        // A snapshot taken before ItemStarted must keep both the buffered start
        // and its latest status. Future updates must still reach this row.
        store.set_turns(vec![test_turn("turn", TurnStatus::InProgress, vec![])]);
        store.rebase_buffer_after_session_refresh();
        assert_eq!(messages(&store), ["Finishing"]);
        store.push_notification(progress("Saving"));
        assert_eq!(messages(&store), ["Saving"]);
        store.set_turns(vec![test_turn(
            "turn",
            TurnStatus::InProgress,
            vec![item("inProgress", /*result*/ None)],
        )]);
        store.rebase_buffer_after_session_refresh();
        assert_eq!(messages(&store), ["Saving"]);
        store.attachment_prefix = Some(store.buffer.len());
        let mut completion = ServerNotification::ItemCompleted(ItemCompletedNotification::new(
            thread.to_string(),
            "turn".into(),
            item("completed", Some("full result")),
            Some(1),
            /*completed_at_ms*/ 2,
        ));
        assert!(!store.repeats_cloud_history(&mut start));
        assert!(!store.repeats_cloud_history(&mut completion));
        store.push_notification(completion.clone());
        store.set_turns(store.turns.clone());
        store.rebase_buffer_after_session_refresh();
        store.push_notification(progress("Too late"));
        assert!(messages(&store).is_empty());
        store.set_turns(vec![test_turn(
            "turn",
            TurnStatus::Completed,
            vec![item("completed", Some("truncated"))],
        )]);
        assert!(store.repeats_cloud_history(&mut start));
        assert!(store.repeats_cloud_history(&mut completion));
    }

    #[test]
    fn thread_event_store_skips_large_replay_irrelevant_notifications() {
        let thread_id = ThreadId::new();
        let mut store = ThreadEventStore::new(/*capacity*/ 2);
        store.push_notification(turn_started_notification(thread_id, "turn-1"));
        let approval = exec_approval_request(
            thread_id,
            "turn-1",
            "command-approval",
            /*approval_id*/ None,
        );
        store.push_request(approval.clone());
        store.push_request(approval.clone());
        assert_eq!(store.pending_replay_requests(), [approval]);
        let large_payload = "x".repeat(1024 * 1024);

        for _ in 0..32 {
            store.push_notification_ref(&ServerNotification::TurnDiffUpdated(
                TurnDiffUpdatedNotification {
                    thread_id: thread_id.to_string(),
                    turn_id: "turn-1".to_string(),
                    diff: large_payload.clone(),
                },
            ));
            store.push_notification_ref(&ServerNotification::ThreadAttachmentUpdated(
                ThreadAttachmentUpdatedNotification {
                    thread_id: thread_id.to_string(),
                    attachment_type: "pullRequest".to_string(),
                    identity_key: "openai/codex#1".to_string(),
                    attachment_id: "attachment-1".to_string(),
                    operation: ThreadAttachmentOperation::Created,
                },
            ));
            store.push_notification_ref(&ServerNotification::McpToolCallProgress(
                McpToolCallProgressNotification {
                    thread_id: thread_id.to_string(),
                    turn_id: "turn-1".to_string(),
                    item_id: "mcp-1".to_string(),
                    message: large_payload.clone(),
                },
            ));
            store.push_notification_ref(&ServerNotification::ThreadRealtimeOutputAudioDelta(
                ThreadRealtimeOutputAudioDeltaNotification {
                    thread_id: thread_id.to_string(),
                    audio: ThreadRealtimeAudioChunk {
                        data: large_payload.clone(),
                        sample_rate: 24_000,
                        num_channels: 1,
                        samples_per_channel: None,
                        item_id: None,
                    },
                },
            ));
        }

        assert_eq!(store.buffer.len(), 2);
        assert!(store.has_pending_thread_approvals());
        assert_eq!(store.active_turn_id(), Some("turn-1"));
    }

    #[test]
    fn thread_event_store_rebase_preserves_resolved_request_state() {
        let thread_id = ThreadId::new();
        let mut store = ThreadEventStore::new(/*capacity*/ 8);
        store.push_request(exec_approval_request(
            thread_id,
            "turn-approval",
            "call-approval",
            /*approval_id*/ None,
        ));
        store.push_notification(ServerNotification::ServerRequestResolved(
            codex_app_server_protocol::ServerRequestResolvedNotification {
                request_id: AppServerRequestId::Integer(1),
                thread_id: thread_id.to_string(),
            },
        ));

        store.rebase_buffer_after_session_refresh();

        let snapshot = store.snapshot();
        assert!(snapshot.events.is_empty());
        assert_eq!(store.has_pending_thread_approvals(), false);
    }

    #[test]
    fn preloaded_failure_waits_for_its_history_page() {
        use codex_app_server_protocol::TurnItemsView;

        let mut store = ThreadEventStore::new(/*capacity*/ 8);
        let mut failure = test_turn("failed", TurnStatus::Failed, vec![]);
        failure.error =
            Some(serde_json::from_value(serde_json::json!({"message":"failure"})).unwrap());
        failure.items_view = TurnItemsView::NotLoaded;
        store.set_turns(vec![failure.clone()]);
        assert_eq!(store.snapshot().turns, [failure.clone()]);
        store.preloaded = true;
        assert!(store.snapshot().turns[0].error.is_none());
        store.turns[0].items_view = TurnItemsView::Summary;
        failure.items_view = TurnItemsView::Summary;
        assert_eq!(store.snapshot().turns, [failure]);
    }

    #[test]
    fn refresh_retains_live_questions_without_replaying_their_text() {
        let mut expected = serde_json::json!({
            "method": "item/completed", "params": {
                "threadId": "thread", "turnId": "turn", "completedAtMs": 20,
                "contentTokenCount": null,
                "item": {
                    "type": "agentMessage", "id": "question", "text": "already in the snapshot",
                    "startedAtMs": 10, "completedAtMs": 20,
                    "phase": null, "memoryCitation": null, "delivery": null,
                    "questions": [{"title": "Which way?", "options": null}]
                }
            }
        });
        let mut store = ThreadEventStore::new(/*capacity*/ 8);
        let item = serde_json::from_value(expected["params"]["item"].clone()).unwrap();
        store.set_turns(vec![test_turn("turn", TurnStatus::InProgress, vec![item])]);
        store.push_notification(serde_json::from_value(expected.clone()).unwrap());
        store.rebase_buffer_after_session_refresh();
        expected["params"]["item"]["text"] = serde_json::json!("");
        expected["params"]["item"]["moderation"] = serde_json::Value::Null;
        expected["params"]["item"]["fileEnvironment"] = serde_json::Value::Null;
        let ThreadBufferedEvent::Notification(actual) = &store.snapshot().events[0] else {
            panic!("missing live question");
        };
        assert_eq!(serde_json::to_value(actual).unwrap(), expected);
        store.preloaded = true;
        let done = turn_completed_notification(ThreadId::new(), "turn", TurnStatus::Completed);
        store.push_notification(done);
        let ThreadBufferedEvent::Notification(actual) = &store.snapshot().events[0] else {
            panic!("missing completed item");
        };
        assert!(serde_json::to_value(actual).unwrap()["params"]["item"]["questions"].is_null());
        let saved = serde_json::to_value(&store.turns[0].items[0]).unwrap();
        assert!(saved["questions"].is_null());
        assert_eq!(saved["text"], "already in the snapshot");
    }

    #[test]
    fn thread_event_store_rebase_preserves_hook_notifications() {
        let thread_id = ThreadId::new();
        let mut store = ThreadEventStore::new(/*capacity*/ 8);
        store.push_notification(hook_started_notification(thread_id, "turn-hook"));
        store.push_notification(hook_completed_notification(thread_id, "turn-hook"));

        store.rebase_buffer_after_session_refresh();

        let snapshot = store.snapshot();
        let hook_notifications = snapshot
            .events
            .into_iter()
            .map(|event| match event {
                ThreadBufferedEvent::Notification(notification) => {
                    serde_json::to_value(notification).expect("hook notification should serialize")
                }
                other => panic!("expected buffered hook notification, saw: {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            hook_notifications,
            vec![
                serde_json::to_value(hook_started_notification(thread_id, "turn-hook"))
                    .expect("hook notification should serialize"),
                serde_json::to_value(hook_completed_notification(thread_id, "turn-hook"))
                    .expect("hook notification should serialize"),
            ]
        );
    }

    #[test]
    fn thread_event_store_rebase_preserves_mcp_startup_notifications() {
        let thread_id = ThreadId::new();
        let notification = ServerNotification::McpServerStatusUpdated(
            codex_app_server_protocol::McpServerStatusUpdatedNotification {
                environment_id: None,
                thread_id: Some(thread_id.to_string()),
                name: "sentry".to_string(),
                status: codex_app_server_protocol::McpServerStartupState::Failed,
                duration_ms: None,
                error: Some("sentry is not logged in".to_string()),
                failure_reason: None,
            },
        );
        let mut store = ThreadEventStore::new(/*capacity*/ 8);
        store.push_notification_ref(&notification);

        store.rebase_buffer_after_session_refresh();

        let snapshot = store.snapshot();
        let actual = match snapshot.events.as_slice() {
            [ThreadBufferedEvent::Notification(actual)] => actual,
            other => panic!("expected one buffered MCP notification, saw: {other:?}"),
        };
        assert_eq!(
            serde_json::to_value(actual).expect("MCP notification should serialize"),
            serde_json::to_value(notification).expect("MCP notification should serialize"),
        );
    }

    #[test]
    fn buffered_voice_handoff_retains_only_preexisting_typed_reasoning() {
        let thread_id = ThreadId::new().to_string();
        let turn_id = "mixed-reasoning-turn".to_string();
        let mut store = ThreadEventStore::new(/*capacity*/ 16);
        let typed = ThreadItemPayload::Reasoning {
            id: "typed-reasoning".into(),
            summary: Vec::new(),
            content: Vec::new(),
        };
        store.push_notification(ServerNotification::ItemStarted(
            ItemStartedNotification::new(
                thread_id.clone(),
                turn_id.clone(),
                typed,
                /*started_at_ms*/ 0,
            ),
        ));
        store.push_notification(ServerNotification::ItemStarted(
            ItemStartedNotification::new(
                thread_id.clone(),
                turn_id.clone(),
                ThreadItemPayload::UserMessage {
                    id: "voice-marker".into(),
                    client_id: None,
                    content: vec![UserInput::Text {
                    text:
                        "<realtime_delegation><input>spoken follow-up</input></realtime_delegation>"
                            .into(),
                    text_elements: Vec::new(),
                }],
                },
                /*started_at_ms*/ 0,
            ),
        ));
        for (id, text) in [
            ("typed-reasoning", "Typed tail"),
            ("private-reasoning", "Private voice reasoning"),
        ] {
            if id == "private-reasoning" {
                store.push_notification(ServerNotification::ItemStarted(
                    ItemStartedNotification::new(
                        thread_id.clone(),
                        turn_id.clone(),
                        ThreadItemPayload::Reasoning {
                            id: id.into(),
                            summary: Vec::new(),
                            content: Vec::new(),
                        },
                        /*started_at_ms*/ 0,
                    ),
                ));
            }
            store.push_notification(ServerNotification::ReasoningSummaryTextDelta(
                ReasoningSummaryTextDeltaNotification {
                    thread_id: thread_id.clone(),
                    turn_id: turn_id.clone(),
                    item_id: id.into(),
                    delta: text.into(),
                    summary_index: 0,
                },
            ));
            store.push_notification(ServerNotification::ItemCompleted(
                ItemCompletedNotification::new(
                    thread_id.clone(),
                    turn_id.clone(),
                    ThreadItemPayload::Reasoning {
                        id: id.into(),
                        summary: vec![text.into()],
                        content: Vec::new(),
                    },
                    /*started_at_ms*/ None,
                    /*completed_at_ms*/ 0,
                ),
            ));
        }

        let retained = store
            .snapshot()
            .events
            .into_iter()
            .filter_map(|event| match event {
                ThreadBufferedEvent::Notification(notification) => match *notification {
                    ServerNotification::ReasoningSummaryTextDelta(n) => Some(n.delta),
                    ServerNotification::ItemCompleted(n) => match n.item.payload {
                        ThreadItemPayload::Reasoning { summary, .. } => Some(summary.join("")),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(retained, vec!["Typed tail", "Typed tail"]);
    }
}
