//! Thread replay rendering for `ChatWidget`.
//!
//! This module rehydrates turns and items into transcript state while avoiding
//! live-only side effects. An in-progress snapshot does not carry reasoning completion
//! state: keep its trailing reasoning provisional until live events identify the next item.

use super::*;
use crate::terminal_hyperlinks::FileEnvironment;

/// Local item ID to the last observed ordering of items in its turn.
pub(crate) type FragmentNeighbors = HashMap<String, Arc<HashMap<String, usize>>>;

#[derive(Default)]
pub(crate) struct CloudReplayCorrections {
    pub(crate) steer_receipts: crate::app_server_session::CloudSteerReceipts,
    /// Original saved row, if any, before overlaying a view-only fragment.
    pub(crate) local_fragments: HashMap<String, Option<codex_app_server_protocol::ThreadItem>>,
    /// Reply ID to its turn and the next prompt or answer observed before disconnect.
    pub(crate) discarded_fragments: HashMap<String, (String, Option<String>)>,
    pub(crate) items: std::collections::HashSet<String>,
    /// A newer live start can move the replay boundary past this turn before
    /// its answer has a cell. Recover its items without replaying its lifecycle.
    pub(crate) previously_running: Option<String>,
}

/// The part of a recovered history page whose cells are already on screen.
struct CloudReplayBoundary<'a> {
    copy_position: Option<(usize, usize)>,
    last_prompt: usize,
    legacy_echo: Option<String>,
    last: Option<usize>,
    active_turn: Option<&'a str>,
    seen: &'a std::collections::HashSet<String>,
    corrected: &'a CloudReplayCorrections,
}

impl ChatWidget {
    pub(crate) fn admitted_turn_id(&self) -> Option<&str> {
        self.turn_lifecycle.admitted_turn_id.as_deref()
    }

    pub(crate) fn has_rendered_cloud_text(&self, turn_id: &str, item_id: &str) -> bool {
        self.transcript.has_replayed_cloud_text(turn_id, item_id)
    }

    /// Record replies newest-to-oldest before the loaded response window, without replay effects.
    pub(crate) fn remember_older_cloud_reply(
        &mut self,
        turn_id: &str,
        entry: &codex_app_server_protocol::ThreadItem,
        status: &TurnStatus,
    ) -> Option<((String, String), FileEnvironment)> {
        let key = (turn_id.to_owned(), entry.id().to_owned());
        if self.transcript.has_replayed_cloud_text(turn_id, entry.id()) {
            return None;
        }
        let seen = self.transcript.replayed_cloud_text.as_mut()?;
        self.transcript.older_response_order -= 1;
        let position = self.transcript.older_response_order;
        let finished = entry.completed_at_ms.is_some()
            || (entry.started_at_ms.is_none() && *status != TurnStatus::InProgress);
        seen.entry(turn_id.to_owned()).or_default().insert(
            entry.id().to_owned(),
            ((!finished).then(String::new), position),
        );
        let binding = if finished {
            self.transcript.file_environments.remove(&key)
        } else {
            Some(self.transcript.file_environment(key.clone()))
        };
        if let Some(slot) = &binding
            && let ThreadItemPayload::AgentMessage {
                file_environment: Some(environment),
                ..
            } = &entry.payload
        {
            slot.get_or_init(|| environment.clone());
        }
        if finished {
            if self.transcript.last_agent_source.is_none()
                && let ThreadItemPayload::AgentMessage { text, .. } = &entry.payload
            {
                let parsed = parse_assistant_markdown(text, self.config.cwd.as_path());
                if !parsed.visible_markdown.trim().is_empty() {
                    let committed = self.transcript.committed_turn_response.take();
                    self.transcript
                        .record_agent_markdown(parsed.visible_markdown, text.clone());
                    self.transcript.historical_copy_order = Some(position);
                    self.transcript.last_agent_copy_item = Some(key);
                    if self.last_turn_id() != Some(turn_id) {
                        self.transcript.committed_turn_response = committed;
                    } else if let Some((order, _)) = &mut self.transcript.committed_turn_response {
                        *order = position;
                    }
                }
            }
            return None;
        }
        binding.map(|slot| (key, slot))
    }

    /// Restores the active typed reasoning item after a thread switch or session refresh.
    /// Its completion carries the full summary if the bounded event buffer lost earlier deltas.
    pub(crate) fn restore_active_reasoning_item(
        &mut self,
        started: codex_app_server_protocol::ItemStartedNotification,
        parts: Option<(Vec<String>, Vec<String>)>,
    ) {
        let turn_id = started.turn_id;
        let ThreadItemPayload::Reasoning {
            id,
            summary,
            content,
        } = started.item.payload
        else {
            return;
        };
        self.remember_typed_reasoning_item(turn_id, &id);
        self.on_reasoning_item_started(id);
        self.replace_reasoning_parts(summary, content);
        if let Some((summary, content)) = parts {
            self.replace_reasoning_parts(summary, content);
        }
    }

    /// The first reasoning update after resume can arrive without an item/started event.
    /// Returns false for unrelated reasoning while waiting for the resumed turn's first update.
    pub(super) fn recover_resumed_reasoning(&mut self, notification: &ServerNotification) -> bool {
        let Some(resumed_turn_id) = self.status_state.reasoning_resume_turn_id.clone() else {
            return true;
        };
        let (turn_id, item_id) = match notification {
            ServerNotification::ReasoningSummaryTextDelta(delta) => {
                (&delta.turn_id, &delta.item_id)
            }
            ServerNotification::ReasoningTextDelta(delta) => (&delta.turn_id, &delta.item_id),
            ServerNotification::ReasoningSummaryPartAdded(part) => (&part.turn_id, &part.item_id),
            ServerNotification::ItemCompleted(
                codex_app_server_protocol::ItemCompletedNotification {
                    turn_id,
                    item:
                        codex_app_server_protocol::ThreadItem {
                            payload: ThreadItemPayload::Reasoning { id, .. },
                            ..
                        },
                    ..
                },
            ) => (turn_id, id),
            ServerNotification::ItemStarted(item)
                if resumed_turn_id == item.turn_id
                    && !matches!(item.item.payload, ThreadItemPayload::UserMessage { .. })
                    && self.status_state.reasoning_item_id.as_deref() != Some(item.item.id()) =>
            {
                // A new item closes a trailing snapshot that was already complete at resume.
                self.on_agent_reasoning_final();
                return true;
            }
            _ => return true,
        };
        if resumed_turn_id != *turn_id
            || self.is_realtime_delegated_reasoning_item(turn_id, item_id)
        {
            return false;
        }
        self.restore_active_reasoning_item(
            codex_app_server_protocol::ItemStartedNotification::new(
                self.thread_id.map(|id| id.to_string()).unwrap_or_default(),
                turn_id.clone(),
                ThreadItemPayload::Reasoning {
                    id: item_id.clone(),
                    summary: Vec::new(),
                    content: Vec::new(),
                },
                /*started_at_ms*/ 0,
            ),
            /*parts*/ None,
        );
        true
    }

    /// Flush prior activity before live or replayed assistant text.
    pub(super) fn prepare_assistant_message(&mut self) {
        self.flush_unified_exec_wait_streak();
        self.flush_active_cell();
    }

    pub(crate) fn interrupted_cloud_order(&self) -> &FragmentNeighbors {
        &self.transcript.interrupted_cloud_order
    }

    pub(crate) fn flushed_cloud_replies(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        self.transcript
            .replayed_cloud_text
            .iter()
            .flatten()
            .flat_map(|(turn, items)| {
                items.iter().filter_map(move |(id, (partial, rank))| {
                    let text = partial.as_deref().filter(|s| *rank >= 0 && !s.is_empty())?;
                    Some((turn.as_str(), id.as_str(), text))
                })
            })
    }

    pub(crate) fn replay_cloud_recovery(
        &mut self,
        turns: Vec<Turn>,
        latest: Option<&str>,
        seen: &std::collections::HashSet<String>,
        corrected: &CloudReplayCorrections,
        active_turn: Option<&str>,
    ) {
        let saved_questions = self.prepare_question_replay(&turns);
        self.seed_question_owner(saved_questions.as_ref());
        self.restore_interrupted_cloud_queue(&turns);
        for turn_id in &corrected.steer_receipts.ambiguous_turns {
            self.hold_cloud_steer_retry(turn_id, /*receipt*/ None);
        }
        if self.needs_cloud_receipt_scan() {
            for turn in &turns {
                if turn.item_payloads().any(|item| {
                    matches!(
                        item,
                        ThreadItemPayload::UserMessage {
                            client_id: None,
                            ..
                        }
                    )
                }) {
                    self.hold_cloud_steer_retry(&turn.id, /*receipt*/ None);
                }
            }
        }
        for message in &mut self.input_queue.queued_user_messages {
            if let MessageDelivery::RetrySteer { turn_id, ready, .. } = &mut message.delivery {
                *ready = corrected.steer_receipts.checked_turns.contains(turn_id)
                    && turns
                        .iter()
                        .any(|turn| turn.id == *turn_id && turn.status == TurnStatus::Interrupted);
            }
        }
        if let Some((id, _)) = self.intercepted_cloud_completion.take()
            && let Some(turn) = turns
                .last()
                .filter(|turn| turn.id == id && turn.status == TurnStatus::Completed)
        {
            let response =
                final_agent_message(turn, self.is_realtime_delegated_reasoning_turn(&id))
                    .map(|(_, text)| {
                        parse_assistant_markdown(text, self.config.cwd.as_path()).visible_markdown
                    })
                    .unwrap_or_default();
            self.intercepted_cloud_completion = Some((id, Some(response)));
        }
        // Drop a superseded stream before finalization can print its uncommitted tail.
        for (id, (turn, before_item)) in &corrected.discarded_fragments {
            let key = (turn.clone(), id.clone());
            let emitted_cells =
                if self.transcript.active_streamed_agent_message.as_ref() == Some(&key) {
                    self.transcript.active_streamed_agent_message = None;
                    self.stream_controller.take().map(|controller| {
                        self.clear_active_stream_tail();
                        self.note_stream_consolidation_queued();
                        controller.emitted_cells()
                    })
                } else {
                    None
                };
            // Empty partials have an order but no prefix to send into the next recovery.
            if let Some(seen) = &mut self.transcript.replayed_cloud_text {
                self.transcript.response_order += 1;
                let items = seen.entry(turn.clone()).or_default();
                let position = before_item
                    .as_ref()
                    .and_then(|next| items.get(next))
                    .filter(|(_, rank)| *rank > 0)
                    .map_or(self.transcript.response_order, |(_, rank)| rank - 1);
                let (partial, _) = items.entry(id.clone()).or_insert((None, position));
                *partial = Some(String::new());
            }
            if self.transcript.last_flushed_agent_message.as_ref() == Some(&key) {
                self.transcript.last_flushed_agent_message = None;
            }
            // Keep this protection across reconnects until the completion or a full replay.
            self.transcript.recovered_cloud_partials.insert(key.clone());
            self.app_event_tx.send(AppEvent::DiscardCloudFragment {
                item: key,
                before_item: before_item.clone(),
                emitted_cells,
            });
            if emitted_cells.is_some() {
                self.finish_answer_stream();
            }
        }
        self.flush_answer_stream_with_separator();
        self.transcript.interrupted_cloud_order.clear();
        // Keep the neighbors of a view-only reply for the next disconnect.
        if !corrected.local_fragments.is_empty() {
            for turn in &turns {
                let mut neighbors = None;
                for row in &turn.items {
                    if corrected.local_fragments.contains_key(row.id()) {
                        let ranks = neighbors.get_or_insert_with(|| {
                            Arc::new(
                                turn.items
                                    .iter()
                                    .enumerate()
                                    .map(|(i, item)| (item.id().to_owned(), i))
                                    .collect(),
                            )
                        });
                        self.transcript
                            .interrupted_cloud_order
                            .insert(row.id().to_owned(), Arc::clone(ranks));
                    }
                }
            }
        }
        let last = turns
            .iter()
            .position(|turn| Some(turn.id.as_str()) == latest);
        let mut boundary = CloudReplayBoundary {
            last,
            active_turn,
            seen,
            corrected,
            copy_position: None,
            last_prompt: 0,
            legacy_echo: None,
        };
        // A steer can already be visible before its turn reaches the store.
        let admitted = turns
            .iter()
            .position(|t| Some(t.id.as_str()) == self.admitted_turn_id());
        let optimistic = self
            .last_rendered_user_message_client_id
            .as_ref()
            .filter(|id| self.transcript.optimistic_cloud_prompts.contains(*id));
        let through = if optimistic.is_some() {
            turns.len().checked_sub(1)
        } else {
            last.max(admitted)
        };
        if let Some(through) = through {
            let mut order = crate::thread_transcript::RecoveryOrder::default();
            for (turn_index, turn) in turns[..=through].iter().enumerate() {
                let visible = self
                    .transcript
                    .replayed_cloud_text
                    .as_ref()
                    .and_then(|items| items.get(&turn.id));
                for (i, item) in turn.item_payloads().enumerate() {
                    let known = visible.is_some_and(|items| items.contains_key(item.id()));
                    order.last_end += 1;
                    match item {
                        ThreadItemPayload::UserMessage {
                            id,
                            client_id,
                            content,
                        } => {
                            let prompt = client_id.as_ref().unwrap_or(id);
                            order.prompts.insert(prompt.clone(), order.last_end);
                            if Some(turn_index) == last
                                && (known
                                    || seen.contains(id)
                                    || self.transcript.optimistic_cloud_prompts.contains(prompt))
                            {
                                boundary.last_prompt = i;
                                boundary.legacy_echo = None;
                            } else if optimistic.is_some()
                                && client_id.is_none()
                                && admitted.is_none_or(|i| i == turn_index)
                                && Some(turn_index) >= last
                                && !known
                                && !seen.contains(id)
                                && boundary.legacy_echo.is_none()
                                && self.last_rendered_user_message_display.as_ref()
                                    == Some(&Self::user_message_display_from_inputs(content))
                            {
                                boundary.legacy_echo = Some(id.clone());
                            }
                        }
                        ThreadItemPayload::AgentMessage { id, .. } => {
                            order.replies.insert(id.clone(), order.last_end);
                            if self
                                .transcript
                                .last_agent_copy_item
                                .as_ref()
                                .is_some_and(|(t, reply)| t == &turn.id && reply == id)
                            {
                                boundary.copy_position = Some((turn_index, i));
                            }
                        }
                        _ => {}
                    }
                }
                order.last_end += 1;
                order.ends.insert(turn.id.clone(), order.last_end);
            }
            // Prefer identified receipts anywhere in the page. For an ID-less echo,
            // rank the optimistic cell by the saved item without confirming delivery.
            if let Some(local) = optimistic {
                if order.prompts.contains_key(local) {
                    boundary.legacy_echo = None;
                } else if let Some(saved) = &boundary.legacy_echo {
                    self.transcript
                        .legacy_prompt_ids
                        .insert(local.clone(), saved.clone());
                }
            }
            for (local, saved) in &self.transcript.legacy_prompt_ids {
                if let Some(&rank) = order.prompts.get(saved) {
                    order.prompts.entry(local.clone()).or_insert(rank);
                }
            }
            self.transcript.recovery_order = Some(Arc::new(order));
        }
        self.replay_turns(turns, ReplayKind::ThreadSnapshot, Some(boundary));
        self.restore_replayed_questions(saved_questions);
        self.transcript.recovery_order = None;
    }

    pub(crate) fn replay_backend_thread_turns(
        &mut self,
        turns: Vec<Turn>,
        replay_kind: ReplayKind,
        target: &crate::AppServerTarget,
    ) {
        self.transcript.interrupted_cloud_order.clear();
        self.transcript.recovered_cloud_partials.clear();
        self.transcript.optimistic_cloud_prompts.clear();
        self.transcript.legacy_prompt_ids.clear();
        self.transcript.replayed_cloud_text =
            matches!(target, crate::AppServerTarget::Cloud).then(std::collections::HashMap::new);
        self.replay_thread_turns(turns, replay_kind);
    }

    /// Replay a subset of initial events into the UI to seed the transcript when
    /// resuming an existing session. This approximates the live event flow and
    /// is intentionally conservative: only safe-to-replay items are rendered to
    /// avoid triggering side effects. Event ids are passed as `None` to
    /// distinguish replayed events from live ones.
    pub(crate) fn replay_thread_turns(&mut self, turns: Vec<Turn>, replay_kind: ReplayKind) {
        self.replay_turns(turns, replay_kind, /*recovery*/ None);
    }

    fn replay_turns(
        &mut self,
        turns: Vec<Turn>,
        replay_kind: ReplayKind,
        recovery: Option<CloudReplayBoundary<'_>>,
    ) {
        if let Some(turn) = turns.last() {
            self.turn_lifecycle.has_turn_history = true;
            // A partial page of older, finished turns need not include the current editor.
            if turn.status == TurnStatus::InProgress
                || turns
                    .iter()
                    .any(|t| self.turn_lifecycle.question_status(&t.id).is_some())
            {
                self.turn_lifecycle.record_question_turn(turn);
            } else {
                self.turn_lifecycle.record_question_completion(turn);
            }
        }
        if !turns.is_empty() || matches!(replay_kind, ReplayKind::ThreadSnapshot) {
            self.bottom_pane.dismiss_composer_sparkle();
        }
        if matches!(replay_kind, ReplayKind::ThreadSnapshot) && !turns.is_empty() {
            self.warning_display_state.startup_complete = true;
        }
        let latest_turn_id = turns.last().map(|turn| turn.id.clone());
        let hidden_nested_review_turns = std::iter::once(/*value*/ false)
            .chain(turns.windows(/*size*/ 2).map(|turns| {
                crate::app_backtrack::is_hidden_nested_review_turn(&turns[0], &turns[1])
            }))
            .collect::<Vec<_>>();
        let mut inside_rendered_page = false;
        // Leave room below existing copy targets for newly discovered replies.
        let mut historical_order = self
            .transcript
            .recovery_order
            .as_ref()
            .map(|order| self.transcript.older_response_order - order.last_end as i64);
        for (index, (turn, hidden_nested_review_turn)) in turns
            .into_iter()
            .zip(hidden_nested_review_turns)
            .enumerate()
        {
            let prior = recovery
                .as_ref()
                .filter(|r| r.last.is_some_and(|last| index <= last));
            let admitted = recovery.is_some() && self.admitted_turn_id() == Some(turn.id.as_str());
            let was_active =
                prior.is_some_and(|r| r.active_turn == Some(turn.id.as_str())) || admitted;
            if prior.is_none() {
                self.restore_realtime_transcripts_before_turn(&turn.id);
            }
            let restore_running =
                turn.status == TurnStatus::InProgress && (prior.is_none() || was_active);
            // A Cloud receipt can precede TurnStarted. Once replay takes over
            // the turn, its lifecycle governs when the queue can resume.
            if admitted {
                self.turn_lifecycle.admitted_turn_id = None;
                self.update_task_running_state();
            }
            // Defer terminal transcript rows until their page loads. Active
            // turns must restore their lifecycle even before any items are available.
            if (matches!(turn.status, TurnStatus::Completed | TurnStatus::Interrupted)
                || (turn.status == TurnStatus::Failed && self.cloud_connection_pending()))
                && turn.items_view == codex_app_server_protocol::TurnItemsView::NotLoaded
                && turn.items.is_empty()
                && !was_active
            {
                self.turn_lifecycle.defer_completion(&turn);
                continue;
            }
            let Turn {
                id: turn_id,
                client_turn_id,
                root_turn_id,
                items,
                status,
                mut error,
                started_at,
                completed_at,
                duration_ms,
                ..
            } = turn;
            let delegated = items.iter().any(|item| {
                matches!(&item.payload, ThreadItemPayload::UserMessage { content, .. }
                    if realtime::realtime_delegation_input(content).is_some())
            });
            if restore_running {
                if delegated {
                    self.remember_realtime_delegated_reasoning_turn(&turn_id);
                }
                self.warning_display_state.startup_complete = true;
                self.turn_lifecycle.last_turn_id = Some(turn_id.clone());
                self.last_non_retry_error = None;
                if !was_active || !self.is_agent_turn_running() {
                    self.on_replayed_task_started(started_at);
                }
                self.turn_lifecycle.running_from_history = true;
            }
            let trailing_reasoning_id = (status == TurnStatus::InProgress)
                .then(|| items.last())
                .flatten()
                .and_then(|item| match &item.payload {
                    ThreadItemPayload::Reasoning { id, .. } => Some(id.clone()),
                    _ => None,
                });
            let mut replaying_delegation = false;
            for (item_index, entry) in items.into_iter().enumerate() {
                let item = entry.payload;
                if matches!(&item, ThreadItemPayload::UserMessage { content, .. }
                    if realtime::realtime_delegation_input(content).is_some())
                {
                    replaying_delegation = true;
                }
                // Voice can steer a typed turn already in progress. Its earlier
                // commentary and reasoning still belong to the typed request.
                if replaying_delegation && realtime::is_private_realtime_agent_item(&item) {
                    continue;
                }
                if hidden_nested_review_turn
                    && matches!(item, ThreadItemPayload::UserMessage { .. })
                {
                    continue;
                }
                let finished = entry.completed_at_ms.is_some()
                    || (entry.started_at_ms.is_none()
                        && status != TurnStatus::InProgress
                        && !recovery
                            .as_ref()
                            .is_some_and(|r| r.corrected.local_fragments.contains_key(item.id())));
                if restore_running && let ThreadItemPayload::Sleep(sleep) = &item {
                    if entry.started_at_ms.is_some() && !finished {
                        self.turn_lifecycle.sleep_item_id = Some(sleep.id.clone());
                    } else if self.turn_lifecycle.sleep_item_id.as_ref() == Some(&sleep.id) {
                        self.turn_lifecycle.sleep_item_id = None;
                    }
                }
                let reply = matches!(&item, ThreadItemPayload::AgentMessage { .. });
                let rendered = recovery.is_some()
                    && self.transcript.has_replayed_cloud_text(&turn_id, item.id());
                if recovery.is_some() && reply && !finished && !rendered {
                    self.transcript
                        .recovered_cloud_partials
                        .insert((turn_id.clone(), item.id().to_owned()));
                }
                if (self.thread_stream_disconnected || self.cloud_connection_pending())
                    && (entry.completed_at_ms.is_some() || entry.started_at_ms.is_none())
                    && status == TurnStatus::InProgress
                    && let ThreadItemPayload::AgentMessage {
                        id,
                        questions: Some(questions),
                        ..
                    } = &item
                {
                    self.bottom_pane.push_async_questions(id, questions);
                }
                if let Some(prior) = prior {
                    let previous = self
                        .transcript
                        .replayed_cloud_text
                        .as_mut()
                        .and_then(|turns| turns.get_mut(&turn_id))
                        .and_then(|items| items.get_mut(item.id()));
                    let partial = if let Some((Some(_), order)) = previous {
                        // A recovered reply inserted before this unfinished row may have
                        // just received a newer observation order. Keep the page order.
                        if reply
                            && prior
                                .copy_position
                                .is_none_or(|copy| (index, item_index) > copy)
                        {
                            self.transcript.response_order += 1;
                            *order = self.transcript.response_order;
                        }
                        true
                    } else {
                        false
                    };
                    let previous = prior.corrected.previously_running.as_ref() == Some(&turn_id);
                    let update_reply =
                        reply && (((was_active || previous) && !rendered) || (finished && partial));
                    let known = rendered || partial || prior.seen.contains(item.id());
                    let earlier = prior.last != Some(index);
                    let prompt = matches!(&item, ThreadItemPayload::UserMessage { .. });
                    let in_page = inside_rendered_page || (previous && prompt);
                    let gap = earlier && !known && in_page && (reply || prompt);
                    inside_rendered_page |= known;
                    // The cloud cursor can include the start of a call whose result we missed.
                    if !update_reply
                        && !prior.corrected.local_fragments.contains_key(item.id())
                        && !prior.corrected.items.contains(item.id())
                        && !gap
                        && (earlier || known)
                        && !self.completes_pending_mcp_call(&item, &turn_id)
                    {
                        continue;
                    }
                    if reply
                        && !rendered
                        && !partial
                        && prior
                            .copy_position
                            .map_or(gap, |latest| (index, item_index) < latest)
                        && let Some(position) = &mut historical_order
                    {
                        self.transcript.recording_historical_order = Some(*position);
                        self.transcript.older_response_order =
                            self.transcript.older_response_order.min(*position);
                        *position += 1;
                    }
                } else if rendered && matches!(item, ThreadItemPayload::UserMessage { .. }) {
                    // A live prompt receipt can arrive before its turn's start event.
                    continue;
                }
                if trailing_reasoning_id.as_deref() == Some(item.id())
                    && let ThreadItemPayload::Reasoning {
                        id,
                        summary,
                        content,
                    } = item
                {
                    self.restore_active_reasoning_item(
                        codex_app_server_protocol::ItemStartedNotification::new(
                            self.thread_id.map(|id| id.to_string()).unwrap_or_default(),
                            turn_id.clone(),
                            ThreadItemPayload::Reasoning {
                                id,
                                summary: Vec::new(),
                                content: Vec::new(),
                            },
                            /*started_at_ms*/ 0,
                        ),
                        Some((summary, content)),
                    );
                } else {
                    // Item and turn pages can reflect different points in time.
                    self.transcript.recording_finished_cloud_text = finished;
                    if let Some(boundary) = &recovery
                        && let ThreadItemPayload::UserMessage { id, content, .. } = &item
                    {
                        let earlier = prior
                            .is_some_and(|r| r.last != Some(index) || item_index < r.last_prompt);
                        let optimistic_echo = boundary.legacy_echo.as_ref() == Some(id);
                        if optimistic_echo {
                            // Keep the submission ID in optimistic_cloud_prompts for a later receipt.
                            self.last_rendered_user_message_client_id = None;
                            self.last_rendered_user_message_display =
                                Some(Self::user_message_display_from_inputs(content));
                        }
                        let current = (!optimistic_echo).then(|| {
                            (
                                self.last_rendered_user_message_display.take(),
                                self.last_rendered_user_message_client_id.clone(),
                            )
                        });
                        self.transcript.recovering_cloud_prompt = !earlier;
                        self.handle_thread_item(
                            item,
                            turn_id.clone(),
                            ThreadItemRenderSource::Live,
                        );
                        self.transcript.recovering_cloud_prompt = false;
                        if let Some((display, id)) = current
                            && (earlier
                                || id.as_ref().is_some_and(|id| {
                                    self.transcript.optimistic_cloud_prompts.contains(id)
                                })
                                || self.last_rendered_user_message_display.is_none())
                        {
                            self.last_rendered_user_message_display = display;
                            self.last_rendered_user_message_client_id = id;
                        }
                    } else {
                        self.replay_thread_item(item, turn_id.clone(), replay_kind);
                    }
                    self.transcript.recording_finished_cloud_text = false;
                    self.transcript.recording_historical_order = None;
                }
            }
            // Previously terminal rows stay in place. Only the prior live turn can need settlement.
            if prior.is_some() && !was_active {
                continue;
            }
            let status = if hidden_nested_review_turn {
                TurnStatus::Completed
            } else {
                status
            };
            // A crash can leave a review start in history without the corresponding exit.
            if status == TurnStatus::Interrupted {
                self.reset_review_mode();
            }
            if status == TurnStatus::InProgress {
                self.status_state.reasoning_resume_turn_id = Some(turn_id.clone());
            }
            // A resolved historical precaution must not clear the restored draft or input queue.
            if Some(&turn_id) != latest_turn_id.as_ref()
                && error.as_ref().is_some_and(|error| {
                    error.codex_error_info
                        == Some(AppServerCodexErrorInfo::MisalignmentPolicyViolation)
                })
            {
                error = None;
            }
            if hidden_nested_review_turn {
                self.turn_lifecycle
                    .rendered_completion_turn_ids
                    .insert(turn_id.clone(), history_cell::CompletionBoundary::Timed);
            }
            if matches!(
                status,
                TurnStatus::Completed | TurnStatus::Interrupted | TurnStatus::Failed
            ) {
                self.handle_turn_completed_notification(
                    TurnCompletedNotification {
                        thread_id: self.thread_id.map(|id| id.to_string()).unwrap_or_default(),
                        turn: Turn {
                            id: turn_id,
                            client_turn_id,
                            root_turn_id,
                            items_view: codex_app_server_protocol::TurnItemsView::NotLoaded,
                            items: Vec::new(),
                            status,
                            error,
                            started_at,
                            completed_at,
                            duration_ms,
                        },
                    },
                    Some(replay_kind),
                );
            }
        }
        if let Some(turn_id) = latest_turn_id
            && let Some(editor) = &mut self.bottom_pane.questions
        {
            editor.expire_before_turn(&turn_id);
        }
    }

    pub(crate) fn replay_thread_item(
        &mut self,
        item: ThreadItemPayload,
        turn_id: String,
        replay_kind: ReplayKind,
    ) {
        match item {
            // Snapshots contain the completed item, without the live start that renders its diff.
            ThreadItemPayload::FileChange {
                changes,
                status: codex_app_server_protocol::PatchApplyStatus::Completed,
                ..
            } => {
                if !changes.is_empty() {
                    self.on_patch_apply_begin(changes);
                }
            }
            item => {
                self.handle_thread_item(item, turn_id, ThreadItemRenderSource::Replay(replay_kind));
            }
        }
    }

    pub(super) fn handle_thread_item(
        &mut self,
        item: ThreadItemPayload,
        turn_id: String,
        render_source: ThreadItemRenderSource,
    ) {
        let from_replay = render_source.is_replay();
        let replay_kind = render_source.replay_kind();
        match item {
            ThreadItemPayload::UserMessage {
                id,
                content,
                client_id,
            } => {
                if !from_replay {
                    self.hold_cloud_steer_retry(&turn_id, client_id.as_deref());
                }
                if !from_replay && let Some(seen) = &mut self.transcript.replayed_cloud_text {
                    seen.entry(turn_id.clone())
                        .or_default()
                        .insert(id.clone(), (None, 0));
                }
                let held = !from_replay && self.input_queue.recovered_answers;
                if let Some(replies) = crate::async_question_reply::parse_input(&content) {
                    let ids = replies
                        .into_iter()
                        .map(|reply| reply.question_item_id)
                        .collect::<Vec<_>>();
                    let displayed_answer_changed =
                        self.bottom_pane.question_editor().resolve_answers(&ids);
                    self.prune_recovered_answers();
                    if displayed_answer_changed && !self.bottom_pane.has_active_view() {
                        self.bottom_pane.key_chord_reset_requested = true;
                    }
                    self.refresh_pending_input_preview();
                    self.request_redraw();
                }
                self.transcript.cloud_prompt_id = Some(client_id.clone().unwrap_or(id));
                self.on_committed_user_message(
                    &content,
                    client_id.as_deref(),
                    from_replay,
                    &turn_id,
                );
                self.transcript.cloud_prompt_id = None;
                if held && !self.input_queue.recovered_answers {
                    self.maybe_send_next_queued_input();
                }
            }
            ThreadItemPayload::AgentMessage {
                file_environment,
                id,
                text,
                phase,
                memory_citation,
                delivery,
                questions,
                ..
            } => {
                if self.complete_realtime_delegated_agent_item(
                    &turn_id,
                    &ThreadItemPayload::AgentMessage {
                        file_environment: file_environment.clone(),
                        moderation: None,
                        id: id.clone(),
                        text: text.clone(),
                        phase: phase.clone(),
                        memory_citation: memory_citation.clone(),
                        delivery,
                        questions: questions.clone(),
                        intelligent_ui: None,
                    },
                    from_replay,
                ) {
                    return;
                }
                self.on_agent_message_item_completed(
                    AgentMessageItem {
                        file_environment,
                        moderation: None,
                        id,
                        content: vec![AgentMessageContent::Text { text }],
                        phase,
                        memory_citation: memory_citation.map(|citation| {
                            codex_protocol::memory_citation::MemoryCitation {
                                entries: citation
                                    .entries
                                    .into_iter()
                                    .map(|entry| {
                                        codex_protocol::memory_citation::MemoryCitationEntry {
                                            path: entry.path,
                                            line_start: entry.line_start,
                                            line_end: entry.line_end,
                                            note: entry.note,
                                        }
                                    })
                                    .collect(),
                                rollout_ids: citation.thread_ids,
                            }
                        }),
                        delivery,
                        questions,
                        content_format: None,
                        rendering: None,
                    },
                    &turn_id,
                    from_replay,
                );
            }
            ThreadItemPayload::Plan { text, .. } => self.on_plan_item_completed(text),
            ThreadItemPayload::Reasoning {
                id,
                summary,
                content,
            } => {
                if from_replay {
                    self.on_reasoning_item_started(id);
                }
                self.replace_reasoning_parts(summary, content);
                self.on_agent_reasoning_final();
            }
            item @ ThreadItemPayload::CommandExecution {
                status: codex_app_server_protocol::CommandExecutionStatus::InProgress,
                ..
            } => self.on_command_execution_started(item, render_source),
            item @ ThreadItemPayload::CommandExecution {
                source: ExecCommandSource::Agent | ExecCommandSource::UnifiedExecStartup,
                status:
                    codex_app_server_protocol::CommandExecutionStatus::Completed
                    | codex_app_server_protocol::CommandExecutionStatus::Failed,
                ..
            } if from_replay => self.handle_command_execution_completed_now(item),
            item @ ThreadItemPayload::CommandExecution { .. } => {
                self.on_command_execution_completed(item)
            }
            ThreadItemPayload::FileChange {
                status: codex_app_server_protocol::PatchApplyStatus::InProgress,
                ..
            } => {}
            item @ ThreadItemPayload::FileChange { .. } => self.on_file_change_completed(item),
            item @ ThreadItemPayload::McpToolCall {
                status: codex_app_server_protocol::McpToolCallStatus::InProgress,
                ..
            } => self.on_mcp_tool_call_started(item, turn_id.clone()),
            item @ ThreadItemPayload::McpToolCall { .. } => {
                if self
                    .transcript
                    .mcp_calls
                    .get(item.id())
                    .is_none_or(|pending| pending.turn_id == turn_id)
                {
                    self.on_mcp_tool_call_completed(item);
                }
            }
            ThreadItemPayload::WebSearch(item) => {
                self.on_web_search_begin(item.id.clone());
                self.on_web_search_end(
                    item.id,
                    item.query,
                    item.action
                        .unwrap_or(codex_app_server_protocol::WebSearchAction::Other),
                );
            }
            ThreadItemPayload::ImageView { id, path, path_uri } => {
                self.on_view_image_tool_call(id, path, path_uri.as_ref());
            }
            ThreadItemPayload::ImageGeneration(item) => {
                self.on_image_generation_end(&turn_id, item);
            }
            ThreadItemPayload::EnteredReviewMode { review, .. } => {
                if from_replay {
                    self.enter_review_mode_with_hint(review, /*from_replay*/ true);
                }
            }
            ThreadItemPayload::ExitedReviewMode { .. } => {
                self.exit_review_mode_after_item();
            }
            ThreadItemPayload::ContextCompaction { id } => {
                self.on_context_compaction_completed(&id, from_replay);
            }
            ThreadItemPayload::FunctionCallOutput { .. } => {
                if let Some(cell) = history_cell::DeliveredPromptCell::from_tool_output(&item) {
                    self.add_to_history(cell);
                }
            }
            ThreadItemPayload::HookPrompt { .. } => {
                // A Stop hook continued the turn after the final answer hid the status row.
                if self.turn_lifecycle.agent_turn_running
                    && self.last_turn_id() == Some(turn_id.as_str())
                {
                    self.bottom_pane.ensure_status_indicator();
                }
            }
            ThreadItemPayload::CollabAgentToolCall {
                id,
                tool,
                status,
                sender_thread_id,
                receiver_thread_ids,
                prompt,
                model,
                reasoning_effort,
                agents_states,
            } => self.on_collab_agent_tool_call(ThreadItemPayload::CollabAgentToolCall {
                id,
                tool,
                status,
                sender_thread_id,
                receiver_thread_ids,
                prompt,
                model,
                reasoning_effort,
                agents_states,
            }),
            item @ ThreadItemPayload::SubAgentActivity { .. } => self.on_sub_agent_activity(item),
            item @ ThreadItemPayload::DynamicToolCall { .. } => self.on_dynamic_tool_item(item),
            ThreadItemPayload::Sleep(_) => {}
        }

        if matches!(replay_kind, Some(ReplayKind::ThreadSnapshot)) && turn_id.is_empty() {
            self.request_redraw();
        }
    }
}
