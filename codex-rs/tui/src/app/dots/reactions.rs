//! Serialize reaction writes per message and reconcile both history views through their normal reads.
use super::*;
use tokio_util::task::AbortOnDropHandle;

use crate::dot::irc::ReactionStatus;
use crate::dot::transport::ReactionDelivery;

pub(super) enum Write {
    Pending(Pending),
    Unconfirmed(String),
    Failed,
}

impl Write {
    pub(super) fn status(&self) -> ReactionStatus {
        match self {
            Self::Pending(p) => ReactionStatus::Pending(p.spinner.clone()),
            Self::Unconfirmed(_) => ReactionStatus::Unconfirmed,
            Self::Failed => ReactionStatus::Failed,
        }
    }
}

pub(super) struct Pending {
    attempt: Uuid,
    emoji: Option<String>,
    retry: bool,
    spinner: crate::dot::irc::ReactionSpinner,
    _worker: AbortOnDropHandle<()>,
}

impl Pending {
    pub(super) fn interrupted(&self) -> Write {
        match &self.emoji {
            Some(emoji) if self.retry => Write::Unconfirmed(emoji.clone()),
            _ => Write::Failed,
        }
    }
}

impl App {
    pub(super) fn latest_reaction_target(&self) -> Option<&str> {
        let room = self.threads.dots.room.as_ref()?;
        let cells = match &self.overlay {
            Some(Overlay::Transcript(reader)) if reader.dot_composer_focused() => {
                reader.dot_cells()
            }
            None => &self.transcript_cells,
            _ => return None,
        };
        let latest = cells
            .iter()
            .rev()
            .filter_map(|c| DotMessageCell::from_cell(c.as_ref()))
            .find(|c| c.message.account_user_id.as_deref() == Some(room.member.as_str()))?;
        let id = latest.message.id.as_str();
        (!matches!(room.reactions.get(id), Some(Write::Pending(_)))).then_some(id)
    }

    pub(in crate::app) fn handle_dot_reaction_key(
        &mut self,
        tui: &mut tui::Tui,
        key: KeyEvent,
    ) -> bool {
        if self.chat_widget.dot_room.is_none() || key.kind != KeyEventKind::Press {
            return false;
        }
        if key.code == KeyCode::Esc
            && self
                .chat_widget
                .active_view_is(crate::dot::reactions::PICKER_ID)
            && self
                .threads
                .dots
                .reaction_target
                .upgrade()
                .is_some_and(|target| target.from_composer)
        {
            // Vim can consume the first Esc. Restore the literal '+' only after dismissal.
            self.thread_views
                .current_mut()
                .chat_widget
                .handle_key_event_with_activation_key(key, self.routed_key_activation.take());
            if self.chat_widget.no_modal_or_popup_active() && self.chat_widget.composer_is_empty() {
                self.chat_widget.insert_str("+");
            }
            return true;
        }
        if key.code != KeyCode::Char('+')
            || !crate::key_hint::is_plain_text_key_event(key)
            || !self.chat_widget.no_modal_or_popup_active()
            || !self.chat_widget.composer_is_empty()
        {
            return false;
        }
        let Some(id) = self.latest_reaction_target() else {
            return false;
        };
        self.dot_message_action(
            tui,
            crate::dot::MessageAction::React {
                id: id.to_owned(),
                from_composer: true,
            },
        );
        self.guard_dot_focus_key(key);
        true
    }

    pub(super) fn start_dot_reaction(
        &mut self,
        tui: &mut tui::Tui,
        server: &AppServerSession,
        generation: Uuid,
        id: String,
        emoji: Option<String>,
    ) {
        if !self.dot_is_active() {
            return;
        }
        let Some(room) = self.threads.dots.room.as_mut().filter(|r| {
            r.generation == generation
                && self.thread_views.current().chat_widget.dot_room.as_ref()
                    == Some(&r.profile.messaging_room_id)
        }) else {
            return;
        };
        if matches!(room.reactions.get(&id), Some(Write::Pending(_))) {
            return;
        }
        let target = room.find_message(&id);
        if !target.is_some_and(|m| m.is_confirmed_participant_message(&room.viewer, &room.member)) {
            self.dot_action_notice(&id, "That message is no longer available.");
            return;
        }
        let room_key = room.profile.messaging_room_id.clone();
        let retained = room.client.clone();
        let handle = server.request_handle();
        let config = self.config.clone();
        let tx = self.app_event_tx.clone();
        let attempt = Uuid::new_v4();
        let message = id.clone();
        let requested = emoji.clone();
        let retry = matches!(room.reactions.get(&id), Some(Write::Unconfirmed(saved)) if Some(saved) == emoji.as_ref());
        let worker = tokio::spawn(async move {
            let delivery = async {
                let client = Client::connect(&config, &handle).await?;
                anyhow::ensure!(client.same_login(&retained), LoginChanged);
                client.react(&room_key, &message, emoji.as_deref()).await
            }
            .await;
            tx.send(AppEvent::Dot(Event::ReactionFinished(
                message, attempt, delivery,
            )));
        });
        room.reactions.insert(
            id.clone(),
            Write::Pending(Pending {
                attempt,
                emoji: requested,
                retry,
                spinner: crate::dot::irc::ReactionSpinner {
                    started: std::time::Instant::now(),
                    motion: crate::motion::MotionMode::from_animations_enabled(
                        self.local_settings.tui.animations
                            && self.local_settings.tui.effects.progress,
                    ),
                    frames: tui.frame_requester(),
                },
                _worker: AbortOnDropHandle::new(worker),
            }),
        );
        self.paint_dot_messages(tui, /*history_page*/ false);
        self.update_exchange();
    }

    pub(super) fn finish_dot_reaction(
        &mut self,
        tui: &mut tui::Tui,
        id: String,
        attempt: Uuid,
        delivery: anyhow::Result<ReactionDelivery>,
    ) {
        let Some(room) = self.threads.dots.rooms_mut().find(|room| {
            matches!(room.reactions.get(&id), Some(Write::Pending(p)) if p.attempt == attempt)
        }) else {
            return;
        };
        let visible = self.thread_views.current().chat_widget.dot_room.as_ref()
            == Some(&room.profile.messaging_room_id);

        let Some(Write::Pending(pending)) = room.reactions.remove(&id) else {
            return;
        };
        for history in &mut room.reply_histories {
            history.refresh_message(&id);
        }
        if let Ok(delivery) = delivery {
            // Use the acknowledged write immediately while the normal refresh reconciles history.
            let cached = room
                .reply_histories
                .iter_mut()
                .filter_map(|history| history.replies.get_mut(&id));
            for message in room
                .messages
                .iter_mut()
                .filter(|m| m.id == id)
                .chain(cached)
            {
                Arc::make_mut(message).set_reaction(&room.viewer, pending.emoji.as_deref());
            }
            if delivery == ReactionDelivery::Unconfirmed
                && let Some(emoji) = &pending.emoji
            {
                room.reactions
                    .insert(id.clone(), Write::Unconfirmed(emoji.clone()));
            }
            room.sync
                .acknowledged_reactions
                .insert(id.clone(), pending.emoji);
        } else {
            room.reactions.insert(id.clone(), pending.interrupted());
        }
        if room.messages.iter().any(|m| m.id == id) {
            room.sync.refresh_message(id.clone());
        }
        if visible {
            self.paint_dot_messages(tui, /*history_page*/ false);
            self.update_exchange();
        }
    }
}
