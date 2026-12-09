//! Serialize room history reads. Socket checkpoints and unfinished reads survive parking together.
use super::*;
use crate::dot::live::Batch;
use crate::dot::live::Offsets;
use crate::dot::live::Update;
use crate::dot::transport::MESSAGE_PAGE_SIZE;
use crate::dot::transport::Page;
use crate::dot::transport::Receipt;
use chrono::DateTime;
use chrono::Utc;
use std::collections::HashSet;
use std::time::Duration;
use std::time::Instant;
use tokio_util::task::AbortOnDropHandle;

const CONNECTED_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const ANNOUNCEMENT_TTL: Duration = Duration::from_secs(180);

enum Read {
    Snapshot {
        targets: HashSet<String>,
    },
    After(String),
    Before {
        anchor: Option<String>,
        targets: HashSet<String>,
    },
}

#[derive(Default)]
pub(super) struct RoomSync {
    pub(super) poll: Option<AbortOnDropHandle<()>>,
    pub(super) activity: Option<crate::dot::live::Activity>,
    pub(super) read: Option<Receipt>,
    pub(super) offsets: Offsets,
    pub(super) viewer_read: Option<DateTime<Utc>>,
    pub(super) observed: Option<String>,
    observed_reviews: Vec<String>,
    pub(super) read_task: Option<AbortOnDropHandle<()>>,
    subscribed: bool,
    snapshot: bool,
    tail: bool,
    live_since_read: bool,
    pub(super) after: Option<String>,
    pub(super) announced: HashMap<String, (DateTime<Utc>, Instant)>,
    pub(super) refresh_older_page: bool,
    // Writes acknowledged since the active history request started, including removals.
    pub(super) acknowledged_reactions: HashMap<String, Option<String>>,
    last_snapshot: Option<Instant>,
    targets: HashSet<String>,
    deferred: HashSet<String>,
    before: HashMap<String, String>,
    visible_target: Option<String>,
    targeted_reads: u8,
    pending: Option<(Read, AbortOnDropHandle<()>)>,
    retry: bool,
    pub(super) typing: crate::dot::typing::State,
    heartbeat: Option<AbortOnDropHandle<()>>,
    last_edit: Option<Instant>,
    last_ack: Option<Instant>,
}

impl RoomSync {
    pub(super) fn reply_counts_known(&self) -> bool {
        (self.poll.is_none() || self.subscribed)
            && self.announced.is_empty()
            && !self.snapshot
            && !self.tail
            && self.pending.is_none()
            && self.targets.is_empty()
            && self.deferred.is_empty()
    }

    pub(super) fn request_snapshot(&mut self) {
        self.snapshot = true;
    }

    pub(super) fn refresh_message(&mut self, id: String) {
        self.targeted_reads = 0;
        self.targets.insert(id);
    }

    pub(super) fn retry(&mut self) {
        self.retry = false;
        self.targeted_reads = 0;
        self.targets.extend(self.deferred.drain());
        self.announced
            .retain(|_, (_, received)| received.elapsed() < ANNOUNCEMENT_TTL);
        // Both the incremental read and its fallback snapshot can lag a push.
        self.snapshot |= !self.subscribed
            || !self.announced.is_empty()
            || self
                .last_snapshot
                .is_some_and(|last| last.elapsed() >= CONNECTED_REFRESH_INTERVAL);
        // A complete push can follow a missed one. Catch up once per burst from
        // the last history cursor, without delaying display or reading per push.
        self.tail |= self.live_since_read && !self.snapshot;
    }

    pub(super) fn restart(&mut self) {
        if let Some((Read::Before { targets, .. } | Read::Snapshot { targets }, _)) =
            self.pending.take()
        {
            self.targets.extend(targets);
        }
        self.poll = None;
        self.refresh_older_page = false;
        self.activity = None;
        self.subscribed = false;
        // A new subscription requests its snapshot after the socket handshake.
        self.snapshot = false;
        self.tail = false;
        self.live_since_read = false;
        self.retry = false;
        self.read_task = None;
        self.typing = Default::default();
        self.blur();
    }

    pub(super) fn refresh_after_paging(&mut self) {
        self.targeted_reads = 0;
        self.targets.extend(self.deferred.drain());
    }

    pub(super) fn blur(&mut self) {
        self.observed = None;
        self.observed_reviews.clear();
        self.heartbeat = None;
    }
}

impl Room {
    // A review at the end of the opened page may not have a label yet. Only reviews
    // already present at this interaction can become read when the lookup finishes.
    pub(super) fn observe_tail(&mut self) {
        self.sync.observed = None;
        self.sync.observed_reviews.clear();
        for m in self.messages.iter().rev() {
            if self.is_visible(m) {
                self.sync.observed = Some(m.id.clone());
                break;
            }
            if m.account_user_id.as_deref() == Some(&self.member)
                && m.content.automation_ids().next().is_some()
            {
                self.sync.observed_reviews.push(m.id.clone());
            }
        }
    }

    pub(super) fn last_visible_message(&self) -> Option<&Message> {
        self.messages
            .iter()
            .rev()
            .find(|m| self.is_visible(m))
            .map(Arc::as_ref)
    }

    pub(super) fn apply_receipt(&mut self, receipt: Receipt) -> bool {
        if receipt.account_user_id == self.member
            && self.sync.read.as_ref().is_none_or(|old| {
                (receipt.last_read_at, receipt.read_cursor_updated_at)
                    > (old.last_read_at, old.read_cursor_updated_at)
            })
        {
            self.sync.read = Some(receipt);
            return true;
        }
        false
    }

    pub(super) fn start_read(&mut self, tx: &AppEventSender) {
        if self.sync.pending.is_some() || self.sync.retry {
            return;
        }
        let job = if std::mem::take(&mut self.sync.snapshot) {
            Read::Snapshot {
                targets: std::mem::take(&mut self.sync.targets),
            }
        } else if std::mem::take(&mut self.sync.tail) {
            // Send acknowledgements can overtake incoming hints; only history establishes a cursor.
            match self.sync.after.clone() {
                Some(after) => Read::After(after),
                None => Read::Snapshot {
                    targets: std::mem::take(&mut self.sync.targets),
                },
            }
        } else if self.sync.targeted_reads >= 5 {
            return;
        } else if let Some(index) = self
            .sync
            .visible_target
            .take()
            .filter(|id| self.sync.targets.contains(id))
            .and_then(|id| self.messages.iter().position(|m| m.id == id))
            .or_else(|| {
                self.messages
                    .iter()
                    .rposition(|m| self.sync.targets.contains(&m.id))
            })
        {
            let (anchor, start) = match self.sync.before.remove(&self.messages[index].id) {
                Some(cursor) => (Some(cursor), index),
                None => (
                    // Cached pages need not preserve the server's ordering of timestamp ties.
                    self.messages[index + 1..]
                        .iter()
                        .find(|m| m.created_at > self.messages[index].created_at)
                        .map(|m| m.id.clone()),
                    index.saturating_sub(MESSAGE_PAGE_SIZE - 1),
                ),
            };
            let targets = self.messages[start..=index]
                .iter()
                .filter_map(|m| self.sync.targets.take(&m.id))
                .collect();
            Read::Before { anchor, targets }
        } else {
            return;
        };
        let client = self.client.clone();
        let room = self.profile.messaging_room_id.clone();
        let generation = self.generation;
        let tx = tx.clone();
        let handle = match &job {
            Read::Snapshot { .. } => {
                let profile = self.profile.clone();
                let since = self
                    .sync
                    .after
                    .as_ref()
                    .and_then(|id| self.messages.iter().find(|m| &m.id == id))
                    .map(|m| m.created_at)
                    .or_else(|| {
                        if self.before.is_some() {
                            self.messages.first().map(|m| m.created_at)
                        } else {
                            // An initially empty history has no checkpoint, even after a local send.
                            Some(chrono::DateTime::<chrono::Utc>::MIN_UTC)
                        }
                    })
                    .into_iter()
                    .chain(
                        self.sync
                            .announced
                            .values()
                            .map(|(created_at, _)| *created_at),
                    )
                    .min();
                tokio::spawn(async move {
                    tx.send(AppEvent::Dot(Event::Refreshed(
                        generation,
                        client.snapshot(&profile, since).await,
                    )));
                })
            }
            Read::After(after) => {
                let after = after.clone();
                tokio::spawn(async move {
                    tx.send(AppEvent::Dot(Event::PageUpdated(
                        generation,
                        client.after(&room, &after).await,
                    )));
                })
            }
            Read::Before { anchor, .. } => {
                self.sync.targeted_reads += 1;
                let before = anchor.clone();
                tokio::spawn(async move {
                    tx.send(AppEvent::Dot(Event::PageUpdated(
                        generation,
                        client.page(&room, before.as_deref()).await,
                    )));
                })
            }
        };
        if matches!(job, Read::Snapshot { .. } | Read::After(_)) {
            self.sync.live_since_read = false;
        }
        self.sync.acknowledged_reactions.clear();
        self.sync.pending = Some((job, AbortOnDropHandle::new(handle)));
    }
}

impl App {
    pub(in crate::app) fn observe_dot_input(&mut self, tui: &tui::Tui, event: &TuiEvent) {
        if !self.dot_is_active()
            || !matches!(self.overlay, None | Some(Overlay::Transcript(_)))
            || !tui.is_terminal_focused()
        {
            return;
        }
        let interaction = match event {
            TuiEvent::FocusGained | TuiEvent::Paste(_) => true,
            TuiEvent::Key(key) => key.kind != KeyEventKind::Release,
            TuiEvent::Mouse(mouse) => mouse.kind != crossterm::event::MouseEventKind::Moved,
            _ => false,
        };
        if interaction && let Some(room) = self.threads.dots.room.as_mut() {
            room.observe_tail();
            if matches!(event, TuiEvent::FocusGained) && room.history == HistoryState::Presented {
                room.sync.request_snapshot();
                room.start_read(&self.app_event_tx);
            }
        }
    }

    pub(in crate::app) fn dot_draft_edited(&mut self, previous: &str, tui: &tui::Tui) {
        if !self.dot_is_active() || !tui.is_terminal_focused() {
            return;
        }
        let draft = self.chat_widget.composer_text_with_pending();
        if draft.trim().is_empty() || previous == draft {
            return;
        }
        let Some(room) = self.threads.dots.room.as_mut() else {
            return;
        };
        if room
            .sync
            .last_edit
            .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
            || room
                .sync
                .heartbeat
                .as_ref()
                .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        room.sync.last_edit = Some(Instant::now());
        let client = room.client.clone();
        let key = room.profile.messaging_room_id.clone();
        room.sync.heartbeat = Some(AbortOnDropHandle::new(tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(5), client.typing(&key)).await;
        })));
    }

    pub(in crate::app) fn acknowledge_visible_dot(&mut self, tui: &tui::Tui) {
        if !self.dot_is_active()
            || !tui.is_terminal_focused()
            || !self.chat_widget.no_modal_or_popup_active()
        {
            return;
        }
        let Some(room) = self.threads.dots.room.as_mut() else {
            return;
        };
        let thread_view = self.thread_views.current_mut();
        let Some(tail) = room.last_visible_message() else {
            return;
        };
        if room.sync.live_since_read
            || room.sync.tail
            || room.sync.snapshot
            || matches!(
                &room.sync.pending,
                Some((Read::Snapshot { .. } | Read::After(_), _))
            )
            || (room.sync.observed.as_ref() != Some(&tail.id)
                && !room.sync.observed_reviews.contains(&tail.id))
            || room
                .sync
                .viewer_read
                .is_some_and(|at| at >= tail.created_at)
            || room.sync.read_task.is_some()
            || room
                .sync
                .last_ack
                .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
            || !thread_view
                .transcript_cells
                .last()
                .and_then(|c| DotMessageCell::from_cell(c.as_ref()))
                .is_some_and(|b| b.message.id == tail.id)
            || !match &mut self.overlay {
                Some(Overlay::Transcript(reader)) if !reader.dot_panel.room.is_empty() => {
                    thread_view
                        .transcript_view
                        .dot_tail_is_visible(&thread_view.transcript_cells)
                }
                Some(Overlay::Transcript(overlay)) => overlay.dot_tail_is_visible(),
                None if tui.is_owned_screen() => thread_view
                    .transcript_view
                    .dot_tail_is_visible(&thread_view.transcript_cells),
                _ => false,
            }
        {
            return;
        }
        let client = room.client.clone();
        let key = room.profile.messaging_room_id.clone();
        let id = room.generation;
        let at = tail.created_at;
        let tx = self.app_event_tx.clone();
        room.sync.last_ack = Some(Instant::now());
        room.sync.read_task = Some(AbortOnDropHandle::new(tokio::spawn(async move {
            let ok = tokio::time::timeout(Duration::from_secs(8), client.mark_read(&key, at))
                .await
                .is_ok_and(|r| r.is_ok());
            tx.send(AppEvent::Dot(Event::ReadFinished(id, at, ok)));
        })));
    }

    pub(super) fn dot_live_batch(&mut self, tui: &mut tui::Tui, id: Uuid, batch: Batch) {
        let Some(room) = self.threads.dots.room_for_generation(id) else {
            return;
        };
        room.sync.offsets = batch.offsets;
        let thread_view = self.thread_views.current_mut();
        let visible =
            thread_view.chat_widget.dot_room.as_ref() == Some(&room.profile.messaging_room_id);
        let old_activity = room.sync.activity;
        let counts_known = room.sync.reply_counts_known();
        let mut receipt_changed = false;
        let mut messages: Vec<Message> = Vec::new();
        for update in batch.updates {
            for exchange in &mut room.reply_histories {
                exchange.observe(&update);
            }
            match update {
                Update::Subscribed { gap } => {
                    room.sync.subscribed = true;
                    room.sync.snapshot = true;
                    if gap {
                        room.reply_draft_source = None;
                        room.sync.refresh_older_page |= room.paging.is_some();
                        room.sync.visible_target = visible
                            .then(|| {
                                thread_view
                                    .transcript_view
                                    .visible_dot_message(&thread_view.transcript_cells)
                            })
                            .flatten();

                        room.sync
                            .targets
                            .extend(room.messages.iter().map(|m| m.id.clone()));
                    }
                }
                Update::Disconnected => {
                    room.sync.subscribed = false;
                    room.sync.activity = None;
                    room.sync.typing = Default::default();
                }
                Update::Refresh => room.sync.request_snapshot(),
                Update::Changed(message) => {
                    if room
                        .reply_draft_source
                        .as_ref()
                        .is_some_and(|s| s.message.id == message)
                    {
                        room.reply_draft_source = None;
                    }
                    let cached = room.messages.iter().any(|m| m.id == message)
                        || messages.iter().any(|m| m.id == message);
                    room.sync.snapshot |= !cached;
                    // A concurrent older-page load may contain the target.
                    if cached || room.paging.is_some() {
                        room.sync.targets.insert(message);
                    }
                }
                Update::Added(message) => {
                    if let Some(message) = message {
                        // History and send acknowledgements can both precede the live notice.
                        room.sync
                            .typing
                            .message(&message, &room.viewer, &room.member);
                        let existing = room.messages.iter().find(|old| old.id == message.id);
                        if room.history == HistoryState::Presented
                            && let Some(body) = message.body
                            && body.is_participant_message(&room.viewer, &room.member)
                        {
                            // Even an already acknowledged echo can follow a missed message.
                            room.sync.live_since_read = true;
                            // A replayed add must not undo a reaction or edit with the same version.
                            if existing.is_none_or(|old| old.updated_at < body.updated_at) {
                                messages.push(*body);
                            }
                            continue;
                        }
                        if existing.is_none() {
                            room.sync
                                .announced
                                .entry(message.id)
                                .or_insert((message.created_at, Instant::now()));
                        }
                    }
                    room.sync.tail = true;
                }
                Update::Receipt(receipt) => receipt_changed |= room.apply_receipt(receipt),
                Update::ViewerRead(at) => {
                    room.sync.viewer_read = room.sync.viewer_read.max(Some(at))
                }
                Update::Activity(activity) => room.sync.activity = activity,
                Update::Typing(heartbeat) => {
                    if heartbeat.member == room.member {
                        room.sync.typing.receive(heartbeat, id, &self.app_event_tx);
                    }
                }
            }
        }
        let counts_changed = counts_known != room.sync.reply_counts_known();
        let activity_changed = room.sync.activity != old_activity;
        // Merging the batch below already paints its latest receipt.
        let receipt_changed = receipt_changed && messages.is_empty();
        if visible && messages.is_empty() {
            thread_view
                .chat_widget
                .set_dot_typing(room.sync.typing.label());
        }
        if visible
            && activity_changed
            && let Some(header) = self
                .thread_views
                .current_mut()
                .transcript_cells
                .iter_mut()
                .find(|c| c.as_any().is::<crate::dot::cell::Header>())
        {
            *header = Arc::new(crate::dot::cell::Header::new(
                &room.profile.display_name,
                room.sync.activity,
            ));
            if let Some(Overlay::Transcript(overlay)) = self.overlay.as_mut() {
                overlay.replace_cells(self.thread_views.current().transcript_cells.clone());
            }
            if !tui.is_owned_screen() {
                self.schedule_immediate_resize_reflow(tui);
            }
        }
        if visible && (receipt_changed || counts_changed) {
            self.paint_dot_messages(tui, /*history_page*/ false);
        }
        if activity_changed {
            if visible {
                self.sync_dot_footer();
            }
            self.repaint_agents_overview();
        }
        if !messages.is_empty() {
            self.merge_dot_messages(tui, id, messages);
        }
    }

    pub(super) fn finish_dot_snapshot(
        &mut self,
        tui: &mut tui::Tui,
        id: Uuid,
        result: anyhow::Result<Snapshot>,
    ) {
        let Some(room) = self.threads.dots.room_for_generation(id) else {
            return;
        };
        let mut targets = match room.sync.pending.take() {
            Some((Read::Snapshot { targets }, _task)) => targets,
            _ => HashSet::new(),
        };
        match result {
            Ok(snapshot) => {
                room.sync.last_snapshot = Some(Instant::now());
                for message in &snapshot.page.items {
                    targets.remove(&message.id);
                }
                room.sync.targets.extend(targets);
                self.update_dot_history(tui, id, snapshot);
            }
            Err(_) => {
                room.sync.targets.extend(targets);
                room.sync.snapshot = true;
                room.sync.retry = true;
            }
        }
    }

    pub(super) fn dot_page_updated(
        &mut self,
        tui: &mut tui::Tui,
        id: Uuid,
        result: anyhow::Result<Page>,
    ) {
        let Some(room) = self.threads.dots.room_for_generation(id) else {
            return;
        };
        let Some((job, _task)) = room.sync.pending.take() else {
            return;
        };
        match job {
            Read::Snapshot { .. } => return,
            Read::After(anchor) => match &result {
                Ok(page) => {
                    let last = page.items.last().map(|m| &m.id);
                    let next = page
                        .next_cursor
                        .as_ref()
                        .or_else(|| last.filter(|_| page.items.len() == MESSAGE_PAGE_SIZE))
                        .filter(|cursor| **cursor != anchor);
                    room.sync.tail |= next.is_some();
                    if next.is_none() && !room.sync.announced.is_empty() {
                        room.sync.snapshot |= room
                            .sync
                            .announced
                            .keys()
                            .any(|id| !page.items.iter().any(|message| &message.id == id));
                    }
                    if let Some(cursor) = next.or(last) {
                        room.sync.after = Some(cursor.clone());
                    }
                }
                Err(_) => {
                    room.sync.snapshot = true;
                    room.sync.retry = true;
                }
            },
            Read::Before { targets, anchor } => {
                for target in targets {
                    let Ok(page) = &result else {
                        room.sync.deferred.insert(target);
                        continue;
                    };
                    if page.items.iter().any(|m| m.id == target) {
                        continue;
                    }
                    let Some(index) = room.messages.iter().position(|m| m.id == target) else {
                        continue;
                    };
                    if let Some(next) = page.older()
                        && page
                            .items
                            .iter()
                            .all(|m| m.created_at >= room.messages[index].created_at)
                    {
                        if Some(&next) != anchor.as_ref() {
                            room.sync.before.insert(target.clone(), next);
                        }
                        room.sync.deferred.insert(target);
                    } else {
                        // A complete read past this timestamp also reconciles rows removed by retention.
                        room.messages.remove(index);
                        for exchange in &mut room.reply_histories {
                            exchange.observe(&Update::Changed(target.clone()));
                        }
                        room.reply_draft_source
                            .take_if(|source| source.message.id == target);
                        if room.sync.after.as_ref() == Some(&target) {
                            room.sync.after = None;
                        }
                    }
                }
            }
        }
        if let Ok(page) = result {
            self.merge_dot_messages(tui, id, page.items);
        }
    }
}
