//! Project the current reply thread in a temporary reader, preserving the room view.
use super::reply_history::ReplyThreadHistory;
use super::*;
use crate::dot::MessageAction;
use crate::dot::ReplyFocus;
use crate::dot::transport::Attachment;
use crate::dot::transport::ReplyTo;
use crate::dot::transport::automation::Id;
use crate::pager_overlay::TranscriptHistoryState;
use crate::transcript_view::TranscriptView;
use std::collections::HashSet;

pub(super) struct DraftSource {
    pub(super) message: Arc<Message>,
    // The selected chip proves prior access. Keep only its ID across label reloads.
    pub(super) task: Option<Id>,
}

pub(super) fn root_id<'a>(
    message: &'a Message,
    by_id: &HashMap<&str, &'a Arc<Message>>,
) -> Option<&'a str> {
    let mut current = message;
    // A missing parent can be on an older page. Bound the walk in case parents form a cycle.
    for _ in 0..=by_id.len() {
        if let Some(root) = &current.reply_root_message_id {
            return Some(root);
        }
        let Some(parent) = &current.reply_to else {
            return Some(&current.id);
        };
        let Some(next) = by_id.get(parent.message_id.as_str()) else {
            return Some(&parent.message_id);
        };
        current = next;
    }
    None
}

impl Room {
    fn loaded_messages(&self) -> impl Iterator<Item = &Arc<Message>> {
        self.messages
            .iter()
            .chain(self.reply_histories.iter().flat_map(|h| h.replies.values()))
    }

    pub(super) fn message_index(&self) -> HashMap<&str, &Arc<Message>> {
        self.loaded_messages().map(|m| (m.id.as_str(), m)).collect()
    }

    fn reply_preview(&self, message: &Message) -> Option<crate::dot::transport::ReplyPreview> {
        let mut preview = message.reply_preview(&self.viewer, &self.member)?;
        if let Some(content) = &mut preview.content
            && self.has_automation(message)
        {
            self.decorate_automations(content);
        }
        Some(preview)
    }

    pub(super) fn project_message(
        &self,
        message: &Arc<Message>,
        by_id: &HashMap<&str, &Arc<Message>>,
    ) -> Arc<Message> {
        let mut cell = self.previews.decorate(Arc::clone(message));
        if self.has_automation(message) {
            self.decorate_automations(&mut Arc::make_mut(&mut cell).content);
        }
        if let Some(reply) = &message.reply_to {
            let id = reply.message_id.as_str();
            let preview = if let Some(parent) = by_id.get(id) {
                self.reply_preview(parent)
            } else if self.reply_histories.iter().any(|h| h.verifying(id)) {
                None
            } else if self.embedded_task(reply).is_some() {
                let mut embedded = reply.message.clone();
                if let Some(content) = embedded.as_mut().and_then(|m| m.content.as_mut()) {
                    self.decorate_automations(content);
                }
                embedded
            } else {
                return cell;
            };
            if preview != reply.message
                && let Some(reply) = Arc::make_mut(&mut cell).reply_to.as_mut()
            {
                reply.message = preview;
            }
        }
        cell
    }

    pub(super) fn find_message(&self, id: &str) -> Option<&Message> {
        self.messages
            .iter()
            .find(|m| m.id == id)
            .or_else(|| self.reply_histories.iter().find_map(|h| h.replies.get(id)))
            .map(Arc::as_ref)
    }

    fn action_target(&self, id: &str) -> Option<std::borrow::Cow<'_, Message>> {
        let message = self.find_message(id).filter(|m| self.is_visible(m))?;
        let mut target = std::borrow::Cow::Borrowed(message);
        if self.has_automation(message) {
            self.decorate_automations(&mut target.to_mut().content);
        }
        Some(target)
    }

    pub(super) fn linked_messages(&self) -> impl Iterator<Item = &Message> {
        let mut seen = HashSet::new();
        self.loaded_messages()
            .map(Arc::as_ref)
            .filter(move |m| self.reply_histories.is_empty() || seen.insert(m.id.as_str()))
            .filter(|m| m.is_confirmed_participant_message(&self.viewer, &self.member))
    }

    pub(super) fn reply_parent(&self, id: &str) -> Option<&Message> {
        if self.reply_histories.iter().any(|h| h.verifying(id)) {
            return self.messages.iter().find(|m| m.id == id).map(Arc::as_ref);
        }
        self.find_message(id).or_else(|| {
            self.reply_draft_source
                .as_ref()
                .map(|s| s.message.as_ref())
                .filter(|m| m.id == id)
        })
    }

    pub(super) fn can_send_reply(&self, parent: &Message) -> bool {
        parent.is_confirmed_participant_message(&self.viewer, &self.member)
            && parent.reply_blocked(&self.viewer).is_none()
            && (self.is_visible(parent)
                || self.reply_draft_source.as_ref().is_some_and(|source| {
                    source.message.id == parent.id
                        && source.task.as_ref().is_some_and(|id| {
                            parent.content.automation_ids().any(|task| task == id)
                        })
                }))
    }

    pub(super) fn refresh_reply_draft(&self, draft: &mut Option<ReplyTo>) {
        if let Some(reply) = draft {
            reply.message = self
                .reply_parent(&reply.message_id)
                .and_then(|parent| self.reply_preview(parent));
        }
    }
}

impl App {
    pub(crate) fn dot_composer_focused(&self) -> bool {
        matches!(&self.overlay, Some(Overlay::Transcript(reader)) if reader.dot_composer_focused())
    }

    pub(in crate::app) fn dot_overlay_has_input_view(&self) -> bool {
        self.dot_composer_focused()
            || (self.overlay.is_some()
                && self
                    .chat_widget
                    .active_view_is(crate::dot::reactions::PICKER_ID))
    }

    pub(in crate::app) fn close_dot_exchange(&mut self, tui: &mut tui::Tui) {
        if matches!(&self.overlay, Some(Overlay::Transcript(reader)) if reader.is_dot_exchange()) {
            while self.overlay.is_some() {
                self.close_transcript_overlay(tui);
            }
        }
    }

    pub(crate) fn guard_dot_focus_key(&mut self, key: KeyEvent) {
        use crate::activation_key_guard::ActivationKeySuppression;
        // A held Tab can otherwise switch focus and immediately send the draft.
        let suppression = if self.keymap.composer.queue.is_pressed(key)
            || self.keymap.composer.submit.is_pressed(key)
        {
            ActivationKeySuppression::PressOnlyFallback
        } else {
            ActivationKeySuppression::ReportedRepeats
        };
        self.chat_widget.suppress_current_view_key_until_release(
            KeyBinding::from_event(key),
            Instant::now(),
            suppression,
        );
    }

    /// Esc returns to the selected reply after the editor has dismissed any nested input.
    pub(crate) fn leave_dot_composer(&mut self, key: KeyEvent) -> bool {
        if !self.dot_composer_focused()
            || !crate::key_hint::plain(KeyCode::Esc).is_press(key)
            || !self.chat_widget.no_modal_or_popup_active()
            || self.chat_widget.shortcut_overlay_visible()
            || self.chat_widget.should_handle_vim_insert_escape(key)
        {
            return false;
        }
        self.chat_widget.flush_pending_composer_input();
        self.dot_action_view().reply_focus = Some(ReplyFocus::Messages);
        self.guard_dot_focus_key(key);
        true
    }

    pub(crate) fn restore_dot_exchange_opener(&mut self) -> bool {
        if !matches!(&self.overlay, Some(Overlay::Transcript(o)) if o.is_dot_exchange()) {
            return false;
        }
        let Some(opener) = self.threads.dots.exchange_opener.take() else {
            return false;
        };
        self.overlay = Some(*opener);
        if let Some(Overlay::Transcript(overlay)) = self.overlay.as_mut() {
            let thread_view = self.thread_views.current();
            if !overlay.has_same_cells(&thread_view.transcript_cells) {
                overlay.replace_cells(thread_view.transcript_cells.clone());
            }
            overlay.set_history_state(thread_view.transcript_view.history);
        }
        true
    }

    pub(crate) fn dot_action_view(&mut self) -> &mut TranscriptView {
        if let Some(Overlay::Transcript(overlay)) = &mut self.overlay {
            overlay.dot_view()
        } else {
            &mut self.thread_views.current_mut().transcript_view
        }
    }

    pub(super) fn dot_action_notice(&mut self, id: &str, notice: &'static str) {
        self.dot_action_view().dot_notice(id, notice);
    }

    pub(crate) fn dot_message_action(&mut self, tui: &mut tui::Tui, action: MessageAction) {
        if !self.dot_is_active() {
            return;
        }
        let Some(room) =
            self.threads.dots.room.as_ref().filter(|r| {
                self.chat_widget.dot_room.as_ref() == Some(&r.profile.messaging_room_id)
            })
        else {
            return;
        };
        let id = match &action {
            MessageAction::React { id, .. }
            | MessageAction::Reply(id)
            | MessageAction::Exchange(id) => id,
        };
        let Some(message) = room.action_target(id) else {
            self.dot_action_notice(id, "That message is no longer available.");
            return;
        };
        match action {
            MessageAction::React { from_composer, .. } => {
                if matches!(room.reactions.get(id), Some(reactions::Write::Pending(_))) {
                    return;
                }
                let (picker, target) = crate::dot::reactions::picker(
                    room.generation,
                    &message,
                    &room.viewer,
                    matches!(
                        room.reactions.get(id),
                        Some(reactions::Write::Unconfirmed(_))
                    ),
                    &self.keymap,
                    self.chat_widget.composer_is_vim_enabled(),
                    from_composer,
                );
                self.threads.dots.reaction_target = target;
                self.chat_widget.show_selection_view(picker);
            }
            MessageAction::Reply(_) => {
                if let Some(notice) = message.reply_blocked(&room.viewer) {
                    self.dot_action_notice(id, notice);
                    return;
                }
                let task = message.content.attachments.iter().find_map(|a| match a {
                    Attachment::Automation { id, label: Some(_) } => Some(id.clone()),
                    _ => None,
                });
                let source = room.reply_parent(id).cloned().map(Arc::new);
                let target = ReplyTo {
                    composer_root: room.reply_histories.first()
                        .filter(|_| matches!(&self.overlay, Some(Overlay::Transcript(o)) if o.is_dot_exchange()))
                        .map(|e| e.root.clone()),
                    composer_author: Some(room.profile.display_name.clone()),
                    message_id: message.id.clone(),
                    message: source.as_ref().and_then(|m| room.reply_preview(m)),
                };
                if let Some(Overlay::Transcript(reader)) = &mut self.overlay
                    && reader.is_dot_exchange()
                {
                    let view = reader.dot_view();
                    view.end_select_mode();
                    view.reply_focus = Some(ReplyFocus::Composer);
                } else {
                    if self.overlay.is_some() {
                        self.close_transcript_overlay(tui);
                    }
                    self.transcript_view.jump_to_latest();
                }
                self.chat_widget.dot_reply = Some(target);
                if let Some(room) = &mut self.threads.dots.room {
                    room.reply_draft_source = source.map(|message| DraftSource { message, task });
                }
            }
            MessageAction::Exchange(_) => {
                if matches!(&self.overlay, Some(Overlay::Transcript(o)) if o.is_dot_exchange()) {
                    return;
                }
                let by_id = room.message_index();
                let Some(root) = root_id(&message, &by_id).map(str::to_owned) else {
                    return;
                };
                let around = (message.id != root).then(|| message.id.clone());
                if self.overlay.is_none()
                    && !tui.is_owned_screen()
                    && let Err(err) = tui.enter_alt_screen()
                {
                    self.chat_widget.add_error_message(err.to_string());
                    return;
                }
                self.threads.dots.exchange_opener = self.overlay.take().map(Box::new);
                self.backtrack.select_exit_key = None;
                let mut overlay = self.new_transcript_reader(tui, Vec::new());
                if let Overlay::Transcript(reader) = &mut overlay {
                    reader.set_keymap_bindings(&self.keymap);
                    reader.dot_view().reply_focus = Some(ReplyFocus::Messages);
                }
                self.overlay = Some(overlay);
                if let Some(room) = self.threads.dots.room.as_mut() {
                    let draft = self
                        .thread_views
                        .current()
                        .chat_widget
                        .dot_reply
                        .as_ref()
                        .and_then(|r| r.composer_root.as_ref());
                    let mut e = room
                        .reply_histories
                        .iter()
                        .position(|e| e.root == root)
                        .map(|i| room.reply_histories.remove(i))
                        .unwrap_or_else(|| ReplyThreadHistory::new(root));
                    room.reply_histories.retain(|e| Some(&e.root) == draft);
                    e.open(around);
                    room.reply_histories.insert(0, e);
                }
                self.update_exchange();
            }
        }
        tui.frame_requester().schedule_frame();
    }

    pub(super) fn update_exchange(&mut self) {
        if !self.dot_is_active() {
            return;
        }
        let thread_view = self.thread_views.current_mut();
        let Some(room) = self.threads.dots.room.as_mut().filter(|r| {
            thread_view.chat_widget.dot_room.as_ref() == Some(&r.profile.messaging_room_id)
        }) else {
            return;
        };
        if let Some(target) = self.threads.dots.reaction_target.upgrade() {
            target.update(room.action_target(&target.id).as_deref());
        }
        room.refresh_reply_draft(&mut thread_view.chat_widget.dot_reply);
        let draft = thread_view
            .chat_widget
            .dot_reply
            .as_ref()
            .and_then(|r| r.composer_root.as_ref());
        let reader = match &mut self.overlay {
            Some(Overlay::Transcript(reader)) if reader.is_dot_exchange() => Some(reader),
            _ => None,
        };
        let jumping = reader.as_ref().is_some_and(|reader| {
            reader.history_state() == TranscriptHistoryState::LoadingBeginning
        });
        for (i, e) in room.reply_histories.iter_mut().enumerate() {
            let displayed = i == 0 && reader.is_some();
            if !displayed && Some(&e.root) != draft {
                continue;
            }
            if displayed && jumping && e.state() != TranscriptHistoryState::Failed {
                e.request_older();
            }
            e.start_read(
                &room.client,
                &room.profile.messaging_room_id,
                &self.app_event_tx,
            );
        }
        let Some(reader) = reader else {
            return;
        };
        let Some(e) = room.reply_histories.first() else {
            return;
        };
        let by_id = room.message_index();
        let mut group = by_id
            .values()
            .copied()
            .filter(|m| {
                room.is_visible(m)
                    && (m.id == e.root
                        || root_id(m, &by_id) == Some(e.root.as_str())
                        || e.replies.contains_key(&m.id))
            })
            .collect::<Vec<_>>();
        group.sort_by_key(|m| (m.id != e.root, m.created_at, &m.id));
        let focus = e
            .around
            .as_ref()
            .and_then(|id| group.iter().position(|m| m.id == *id));
        let missing_root = by_id
            .get(e.root.as_str())
            .is_none_or(|m| m.deleted_at.is_some());
        let mut cells: Vec<Arc<dyn HistoryCell>> = group
            .iter()
            .map(|m| {
                Arc::new(DotMessageCell {
                    reaction_status: room.reactions.get(&m.id).map(reactions::Write::status),
                    message: room.project_message(m, &by_id),
                    quote: m
                        .reply_to
                        .as_ref()
                        .filter(|reply| reply.message_id != e.root)
                        .map(|_| QuoteStyle::Plain),
                    reply_label: None,
                    links: m
                        .content
                        .thread_ids()
                        .filter_map(|id| room.links.resolved.get(&id).cloned())
                        .collect(),
                    viewer: room.viewer.clone(),
                    show_time: false,
                    receipt: None,
                }) as Arc<dyn HistoryCell>
            })
            .collect();
        if missing_root {
            let preview = if by_id.contains_key(e.root.as_str()) {
                "Original message deleted".into()
            } else if e.verifying(&e.root) {
                "Original message unavailable".into()
            } else {
                cells
                    .iter()
                    .rev()
                    .filter_map(|cell| DotMessageCell::from_cell(cell.as_ref()))
                    .filter_map(|cell| cell.message.reply_to.as_ref())
                    .find(|reply| reply.message_id == e.root)
                    .map_or_else(
                        || "Original message unavailable".into(),
                        ReplyTo::preview_text,
                    )
            };
            let e = &mut room.reply_histories[0];
            e.placeholder.take_if(|(old, _)| old != &preview);
            let (_, cell) = e.placeholder.get_or_insert_with(|| {
                let cell = crate::history_cell::new_info_event(preview.clone(), /*hint*/ None);
                (preview, Arc::new(cell))
            });
            cells.insert(0, Arc::clone(cell));
        }
        let e = &mut room.reply_histories[0];
        let state = if jumping && e.state() == TranscriptHistoryState::LoadingOlder {
            TranscriptHistoryState::LoadingBeginning
        } else {
            e.state()
        };
        if focus.is_some() {
            e.around = None;
        }
        reader.replace_dot_exchange(cells, state, focus.map(|i| i + usize::from(missing_root)));
    }
}
