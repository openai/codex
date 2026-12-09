//! Merge room pages into chronological transcript cells, retaining unchanged cell identities for scrolling.
use super::*;
use crate::dot::transport::ReplyPreview;
use chrono::DateTime;
use chrono::Utc;
use std::borrow::Cow;

#[cfg(test)]
#[path = "history_tests.rs"]
mod tests;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Window {
    Room,
    OlderRoom,
    Replies(usize),
}

/// Only the most recent outgoing message gets a receipt.
fn messages_with_receipt<'a>(
    history: impl IntoIterator<Item = &'a Arc<Message>>,
    pending: &'a [sending::PendingSend],
    viewer: &str,
    read: Option<&crate::dot::transport::Receipt>,
) -> Vec<(&'a Arc<Message>, Option<String>)> {
    let mut messages: Vec<_> = history
        .into_iter()
        .map(|m| (m, None))
        .chain(pending.iter().map(|p| (&p.message, p.uploading())))
        .collect();
    if !pending.is_empty() {
        messages.sort_by_key(|(m, _)| m.created_at);
    }
    if let Some((m, label)) = messages
        .iter_mut()
        .rev()
        .find(|(m, _)| m.account_user_id.as_deref() == Some(viewer))
    {
        *label = Some(if pending.iter().any(|p| p.message.id == m.id) {
            label.take().unwrap_or_else(|| "Sending…".into())
        } else {
            receipt(m, read)
        });
    }
    messages
}

/// Compare a full row and a hydrated quote on the same service clock. Deletion wins a tie.
fn version(
    updated: Option<DateTime<Utc>>,
    deleted: Option<DateTime<Utc>>,
) -> (Option<DateTime<Utc>>, bool) {
    (updated.max(deleted), deleted.is_some())
}

impl Room {
    // Keep unsupported messages in the index for paging, live reconciliation and reply ancestry.
    pub(super) fn is_visible(&self, message: &Message) -> bool {
        message.is_confirmed_participant_message(&self.viewer, &self.member)
            && message.is_displayable(&self.viewer, &self.links.automations.labels)
    }

    /// Reconcile each ID by service version. Hydrated parents carry their own timestamps.
    fn latest_messages(
        &self,
        incoming: &[Arc<Message>],
        window: Window,
    ) -> HashMap<String, Arc<Message>> {
        // On a tie, backfill keeps the loaded room row and a live read takes the incoming row.
        let room = self.messages.as_slice();
        let (first, last) = match window {
            Window::OlderRoom => (incoming, room),
            Window::Room | Window::Replies(_) => (room, incoming),
        };
        // An embedded preview can report a deletion even when the draft's parent is
        // outside both windows. Reconcile its version without inserting a history row.
        let messages = self
            .reply_draft_source
            .iter()
            .map(|source| &source.message)
            .chain(self.reply_histories.iter().flat_map(|h| h.replies.values()))
            .chain(first)
            .chain(last);
        let row_version = |m: &Message| version(m.updated_at, m.deleted_at);
        let quote_version = |m: &ReplyPreview| version(m.updated_at, m.deleted_at);
        let mut rows: HashMap<String, Arc<Message>> = HashMap::new();
        let mut quoted: HashMap<&str, Cow<'_, ReplyPreview>> = HashMap::new();
        for row in messages {
            let incoming = row_version(row);
            if rows
                .get(&row.id)
                .is_none_or(|old| incoming >= row_version(old))
            {
                rows.insert(row.id.clone(), Arc::clone(row));
            }
            if let Some(reply) = &row.reply_to
                && let Some(preview) = &reply.message
                && quoted
                    .get(reply.message_id.as_str())
                    .is_none_or(|old| quote_version(preview) > quote_version(old))
            {
                quoted.insert(&reply.message_id, Cow::Borrowed(preview));
            }
        }
        for (id, preview) in &mut quoted {
            let Some(row) = rows.get_mut(*id) else {
                continue;
            };
            match row_version(row).cmp(&quote_version(preview)) {
                std::cmp::Ordering::Less => {
                    let m = Arc::make_mut(row);
                    m.updated_at = preview.updated_at;
                    m.deleted_at = preview.deleted_at;
                    m.content = preview.content.clone().unwrap_or_default();
                    m.account_user_id.clone_from(&preview.account_user_id);
                }
                std::cmp::Ordering::Greater => {
                    if let Some(newer) = row.reply_preview(&self.viewer, &self.member) {
                        *preview = Cow::Owned(newer);
                    }
                }
                std::cmp::Ordering::Equal => {}
            }
        }
        // Keep the confirmed version in children when the parent's window is later evicted.
        for row in rows.values_mut() {
            if let Some(reply) = &row.reply_to
                && let Some(old) = &reply.message
                && let Some(preview) = quoted.get(reply.message_id.as_str())
                && quote_version(preview) > quote_version(old)
                && let Some(reply) = Arc::make_mut(row).reply_to.as_mut()
            {
                reply.message = Some(preview.as_ref().clone());
            }
        }
        rows
    }

    /// Each window owns its membership and cursor. All windows share the same body per ID.
    pub(super) fn store_messages(
        &mut self,
        messages: impl IntoIterator<Item = Message>,
        window: Window,
    ) {
        let incoming: Vec<_> = messages.into_iter().map(Arc::new).collect();
        if incoming.is_empty() {
            return;
        }
        let current = self.latest_messages(&incoming, window);
        if let Some(source) = &mut self.reply_draft_source
            && let Some(fresh) = current.get(&source.message.id)
        {
            source.message.clone_from(fresh);
        }
        for row in self.messages.iter_mut().chain(
            self.reply_histories
                .iter_mut()
                .flat_map(|h| h.replies.values_mut()),
        ) {
            row.clone_from(&current[&row.id]);
        }
        for message in incoming {
            let fresh = &current[&message.id];
            if let Some(reactions::Write::Unconfirmed(saved)) = self.reactions.get(&message.id)
                && fresh.reactions.as_ref().and_then(|r| r.get(&self.viewer)) != Some(saved)
            {
                self.reactions.remove(&message.id);
            }
            match window {
                Window::Replies(index) => {
                    self.reply_histories[index]
                        .replies
                        .insert(message.id.clone(), Arc::clone(fresh));
                }
                Window::Room | Window::OlderRoom => {
                    self.sync.typing.recover_user(fresh, &self.viewer);
                    self.confirm_send(&message);
                    if window == Window::Room {
                        self.sync.announced.remove(&message.id);
                    }
                    if !self.messages.iter().any(|m| m.id == message.id) {
                        self.messages.push(Arc::clone(fresh));
                    }
                }
            }
        }
    }

    pub(super) fn start_older_read(&mut self, tx: &AppEventSender) {
        if self.paging.is_some() {
            return;
        }
        let Some(before) = self.before.clone() else {
            return;
        };
        let client = self.client.clone();
        let key = self.profile.messaging_room_id.clone();
        let id = self.generation;
        let tx = tx.clone();
        self.paging = Some(AbortOnDropHandle::new(tokio::spawn(async move {
            let page = client.page(&key, Some(&before)).await;
            tx.send(AppEvent::Dot(Event::Older(id, page)));
        })));
    }
}

impl App {
    pub(crate) fn request_older_dot_messages(&mut self) {
        if !self.dot_is_active() {
            return;
        }
        if let Some(room) = self.threads.dots.room.as_mut().filter(|room| {
            self.thread_views.current().chat_widget.dot_room.as_ref()
                == Some(&room.profile.messaging_room_id)
        }) {
            if matches!(&self.overlay, Some(Overlay::Transcript(reader)) if reader.is_dot_exchange())
                && let Some(exchange) = room.reply_histories.first_mut()
            {
                exchange.request_older();
                self.update_exchange();
            } else {
                room.start_older_read(&self.app_event_tx);
            }
        }
    }

    pub(super) fn update_dot_history(&mut self, tui: &mut tui::Tui, id: Uuid, snapshot: Snapshot) {
        let Some(room) = self.threads.dots.room_for_generation(id) else {
            return;
        };
        room.sync.after = snapshot
            .page
            .items
            .iter()
            .max_by_key(|m| m.created_at)
            .map(|m| m.id.clone());
        if room.messages.is_empty() {
            room.before = snapshot.page.older();
        }
        if self.thread_views.current().chat_widget.dot_room.as_ref()
            == Some(&room.profile.messaging_room_id)
        {
            let thread_view = self.thread_views.current_mut();
            thread_view.scrollback_has_older_history = room.before.is_some();
            if thread_view.scrollback_has_older_history && room.paging.is_none() {
                thread_view.transcript_view.history =
                    crate::pager_overlay::TranscriptHistoryState::Partial;
            }
        }
        room.viewer = snapshot.viewer;
        room.member = snapshot.dot_member;
        room.sync.viewer_read = room.sync.viewer_read.max(snapshot.viewer_read);
        if let Some(receipt) = snapshot.receipt {
            room.apply_receipt(receipt);
        }
        self.merge_dot_messages(tui, id, snapshot.page.items);
    }

    pub(super) fn merge_dot_messages(
        &mut self,
        tui: &mut tui::Tui,
        id: Uuid,
        mut messages: Vec<Message>,
    ) {
        let Some(room) = self.threads.dots.room_for_generation(id) else {
            return;
        };
        let visible = self.thread_views.current().chat_widget.dot_room.as_ref()
            == Some(&room.profile.messaging_room_id);
        for message in &mut messages {
            if let Some(emoji) = room.sync.acknowledged_reactions.get(&message.id) {
                message.set_reaction(&room.viewer, emoji.as_deref());
            }
        }
        room.store_messages(messages, Window::Room);
        room.messages.sort_by_key(|m| m.created_at);
        if visible {
            self.reconcile_dot_retry_draft();
            self.paint_dot_messages(tui, /*history_page*/ false);
        }
        self.repaint_agents_overview();
    }

    pub(super) fn paint_dot_messages(&mut self, tui: &mut tui::Tui, history_page: bool) {
        let Some(room) = self.threads.dots.room.as_mut() else {
            return;
        };
        let thread_view = self.thread_views.current_mut();
        if thread_view.chat_widget.dot_room.as_ref() != Some(&room.profile.messaging_room_id) {
            return;
        }
        thread_view
            .chat_widget
            .set_dot_typing(room.sync.typing.label());
        room.prune_preview_names();
        room.refresh_reply_draft(&mut thread_view.chat_widget.dot_reply);
        let messages = messages_with_receipt(
            room.messages.iter().filter(|m| room.is_visible(m)),
            &room.pending_sends,
            &room.viewer,
            room.sync.read.as_ref(),
        );
        let by_id = room.message_index();
        let mut descendants = HashMap::new();
        let mut quotes = Vec::with_capacity(messages.len());
        let mut previous_root = None;
        let mut run_start = 0;
        for (i, (message, _)) in messages.iter().enumerate() {
            let root = replies::root_id(message, &by_id).unwrap_or(&message.id);
            // Pending sends follow the chain visually but aren't in the exchange yet.
            let confirmed = message.is_confirmed_participant_message(&room.viewer, &room.member);
            let continues = previous_root == Some(root);
            quotes.push(match (confirmed, continues) {
                (true, true) => Some(QuoteStyle::Gutter),
                (true, false) => Some(QuoteStyle::Link),
                (false, true) => None,
                (false, false) => Some(QuoteStyle::Plain),
            });
            if !continues {
                run_start = i;
                previous_root = Some(root);
            }
            // Pending replies extend the same run without increasing its confirmed count.
            if confirmed && message.id != root {
                let (count, last_run) = descendants.entry(root).or_default();
                *count += 1;
                *last_run = run_start;
            }
        }
        let complete = room.sync.reply_counts_known();
        let visible = messages
            .iter()
            .enumerate()
            .map(|(i, (message, receipt))| DotMessageCell {
                message: room.project_message(message, &by_id),
                quote: quotes[i],
                reply_label: descendants
                    .get(message.id.as_str())
                    .map(|&(count, last_run)| {
                        if !complete {
                            ReplyLabel::Unknown
                        } else if last_run == i {
                            ReplyLabel::Inline
                        } else {
                            ReplyLabel::Count(count)
                        }
                    }),
                reaction_status: room
                    .reactions
                    .get(&message.id)
                    .map(reactions::Write::status),
                viewer: room.viewer.clone(),
                show_time: i == 0
                    || (message.created_at - messages[i - 1].0.created_at).num_minutes() >= 15,
                receipt: receipt.clone(),
                links: message
                    .content
                    .thread_ids()
                    .filter_map(|id| room.links.resolved.get(&id).cloned())
                    .collect(),
            })
            .collect::<Vec<_>>();
        let prior_len = thread_view.transcript_cells.len();
        let upload = thread_view
            .transcript_view
            .pending_dot_anchor(&thread_view.transcript_cells);
        // The room's ordered IDs break timestamp ties, including cards resolved later.
        let order: HashMap<_, _> = visible
            .iter()
            .enumerate()
            .map(|(index, cell)| (cell.message.id.clone(), index))
            .collect();
        thread_view.transcript_cells.retain(|existing| {
            DotMessageCell::from_cell(existing.as_ref())
                .is_none_or(|b| order.contains_key(&b.message.id))
        });
        let mut reflow = thread_view.transcript_cells.len() != prior_len;
        let mut refresh_overlay = reflow;
        if history_page
            && refresh_overlay
            && let Some(Overlay::Transcript(overlay)) = self.overlay.as_mut()
        {
            overlay.replace_cells(thread_view.transcript_cells.clone());
            refresh_overlay = false;
        }
        let mut indices: HashMap<_, _> = self
            .transcript_cells
            .iter()
            .enumerate()
            .filter_map(|(index, cell)| {
                let cell = DotMessageCell::from_cell(cell.as_ref())?;
                Some((cell.message.id.clone(), index))
            })
            .collect();
        for (position, cell) in visible.into_iter().enumerate() {
            if let Some(&index) = indices.get(&cell.message.id) {
                if DotMessageCell::from_cell(self.transcript_cells[index].as_ref()) != Some(&cell) {
                    let replacement: Arc<dyn HistoryCell> = Arc::new(cell);
                    let thread_view = self.thread_views.current_mut();
                    thread_view.transcript_view.replace_range(
                        &thread_view.transcript_cells,
                        index..index + 1,
                        &replacement,
                    );
                    // Native scrollback has no image placements. A pixel-only update
                    // still refreshes the reader, but must not replay terminal history.
                    if !tui.is_owned_screen() && !reflow {
                        let width = self
                            .chat_widget
                            .history_wrap_width(tui.terminal.last_known_screen_size.width);
                        let mode = self.chat_widget.history_render_mode();
                        reflow = self.transcript_cells[index].scrollback_lines(width, mode)
                            != replacement.scrollback_lines(width, mode);
                    }
                    self.transcript_cells[index] = replacement;
                    refresh_overlay = true;
                }
            } else if let Some(index) = self
                .transcript_cells
                .iter()
                .position(|c| {
                    DotMessageCell::from_cell(c.as_ref())
                        .is_some_and(|b| order[&b.message.id] > position)
                })
                .or_else(|| history_page.then_some(self.transcript_cells.len()))
            {
                for stored in indices.values_mut() {
                    if *stored >= index {
                        *stored += 1;
                    }
                }
                let cell: Arc<dyn HistoryCell> = Arc::new(cell);
                self.transcript_cells.insert(index, Arc::clone(&cell));
                let thread_view = self.thread_views.current_mut();
                thread_view
                    .transcript_view
                    .history_loaded(&thread_view.transcript_cells, index..index + 1);
                if history_page {
                    if let Some(Overlay::Transcript(overlay)) = self.overlay.as_mut() {
                        overlay.insert_history_page(index, vec![cell]);
                    }
                } else {
                    refresh_overlay = true;
                }
                reflow = true;
            } else {
                self.insert_history_cell(tui, Box::new(cell));
            }
        }
        if reflow && !tui.is_owned_screen() {
            self.schedule_immediate_resize_reflow(tui);
        }
        let thread_view = self.thread_views.current_mut();
        if let Some(upload) = upload {
            thread_view
                .transcript_view
                .reanchor_dot_file(&thread_view.transcript_cells, Some(&upload));
        }
        thread_view
            .transcript_view
            .refresh_dot_reading(&thread_view.transcript_cells);
        if refresh_overlay && let Some(Overlay::Transcript(overlay)) = self.overlay.as_mut() {
            overlay.replace_cells(thread_view.transcript_cells.clone());
        }
    }
}
