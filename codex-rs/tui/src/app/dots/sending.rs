//! Send in submission order within a room, retaining its account and unconfirmed request IDs.
use super::*;
use crate::dot::transport::ReplyTo;

/// Order authentication and delivery together, without blocking another room or the UI.
pub(super) struct SendQueue {
    /// Reopening may replace the history workers while the send queue stays live.
    pub(super) generation: Uuid,
    tail: Option<tokio::sync::oneshot::Receiver<()>>,
    workers: tokio::task::JoinSet<()>,
}

impl Default for SendQueue {
    fn default() -> Self {
        Self {
            generation: Uuid::new_v4(),
            tail: None,
            workers: tokio::task::JoinSet::new(),
        }
    }
}

impl SendQueue {
    pub(super) fn push(&mut self, send: impl Future<Output = ()> + Send + 'static) {
        let (done, next) = tokio::sync::oneshot::channel();
        let previous = self.tail.replace(next);
        while self.workers.try_join_next().is_some() {}
        self.workers.spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            send.await;
            // Dropping this sender also releases the next send if this task fails.
            let _ = done.send(());
        });
    }
}

pub(super) struct PendingSend {
    pub(super) attempt: Uuid,
    pub(super) retry: Retry,
    pub(super) message: Arc<Message>,
    /// None until the send reaches the front of the queue.
    pub(super) completed: Option<usize>,
}

#[derive(Clone)]
pub(super) struct Retry {
    reply_to: Option<ReplyTo>,
    pub(super) draft: crate::chatwidget::UserMessage,
    pub(super) images: Vec<crate::dot::transport::UploadedImage>,
    pub(super) unverified_images: bool,
    pub(super) request: Uuid,
    restore_draft: bool,
}

impl App {
    pub(super) fn reconcile_dot_retry_draft(&mut self) {
        let Some(room) = self.threads.dots.room.as_ref().filter(|room| {
            self.chat_widget.dot_room.as_ref() == Some(&room.profile.messaging_room_id)
        }) else {
            return;
        };
        let Some(confirmed) = self
            .thread_views
            .current_mut()
            .chat_widget
            .dot_retry_draft
            .take_if(|draft| {
                // Recheck local files on submit. A confirmed image can have been replaced on disk.
                draft.local_images.is_empty()
                    && room.messages.iter().any(|message| {
                        message.account_user_id.as_deref() == Some(&room.viewer)
                            && message
                                .request_id
                                .as_deref()
                                .and_then(|id| Uuid::parse_str(id).ok())
                                == Some(draft.request)
                    })
            })
        else {
            return;
        };
        let draft = self.chat_widget.composer_draft_snapshot();
        if confirmed.composer_revision == Some(self.chat_widget.composer_text_revision())
            && self.chat_widget.dot_reply.as_ref().map(|r| &r.message_id)
                == confirmed.reply_id.as_ref()
            && draft.text == confirmed.text
            && draft.text_elements.is_empty()
            && draft.local_images.is_empty()
            && draft.remote_image_urls.is_empty()
            && draft.pending_pastes.is_empty()
        {
            self.chat_widget.dot_reply = None;
            self.chat_widget.apply_external_edit(String::new());
            self.restore_next_dot_send();
        }
    }

    pub(super) fn restore_next_dot_send(&mut self) -> bool {
        let thread_view = self.thread_views.current_mut();
        let Some(room) = self.threads.dots.room.as_mut().filter(|room| {
            thread_view.chat_widget.dot_room.as_ref() == Some(&room.profile.messaging_room_id)
                && thread_view.chat_widget.composer_is_empty()
                && thread_view.chat_widget.dot_reply.is_none()
        }) else {
            return false;
        };
        let Some(retry) = room.retries.iter_mut().find(|retry| retry.restore_draft) else {
            return false;
        };
        retry.restore_draft = false;
        thread_view
            .chat_widget
            .restore_user_message_to_composer(retry.draft.clone());
        thread_view.chat_widget.dot_reply = retry.reply_to.clone();
        thread_view.chat_widget.dot_retry_draft = Some(crate::dot::RetryDraft {
            reply_id: retry.reply_to.as_ref().map(|r| r.message_id.clone()),
            request: retry.request,
            text: retry.draft.text.clone(),
            local_images: retry.draft.local_images.clone(),
            uploads: retry.images.clone(),
            composer_revision: Some(thread_view.chat_widget.composer_text_revision()),
        });
        room.refresh_reply_draft(&mut thread_view.chat_widget.dot_reply);
        true
    }
}

impl Room {
    pub(super) fn confirm_send(&mut self, message: &Message) {
        if message.account_user_id.as_deref() == Some(&self.viewer)
            && let Some(request_id) = &message.request_id
        {
            self.pending_sends
                .retain(|pending| pending.message.request_id.as_ref() != Some(request_id));
            if let Ok(request) = Uuid::parse_str(request_id) {
                self.retries
                    .retain(|retry| retry.unverified_images || retry.request != request);
            }
        }
    }

    pub(super) fn retain_unconfirmed_sends(&mut self) {
        // Workers can lose a POST response on close or reconnect. Retry with
        // the original request ID so a delivery the server accepted is deduplicated.
        self.previews.pause();
        self.sends = SendQueue::default();
        self.retries
            .extend(self.pending_sends.drain(..).map(|pending| pending.retry));
    }
}

impl App {
    pub(in crate::app) fn retain_unconfirmed_dot_sends(&mut self) {
        for room in self.threads.dots.rooms_mut() {
            room.retain_unconfirmed_sends();
            room.paging = None;
            room.links.cancel_refresh();
            room.generation = Uuid::new_v4();
        }
    }

    pub(super) fn send_dot_message(
        &mut self,
        tui: &mut tui::Tui,
        server: &AppServerSession,
        key: String,
        draft: crate::chatwidget::UserMessage,
        reply_to: Option<ReplyTo>,
        retry: Option<crate::dot::RetryDraft>,
    ) {
        let text = images::caption(&draft);
        let has_images = !draft.local_images.is_empty();
        let decoder = (has_images && self.preview_image_protocol(tui).is_some())
            .then(|| self.threads.dots.decoder.clone());
        let reply_id = reply_to.as_ref().map(|r| r.message_id.clone());
        if let Some(room) = self.threads.dots.room_for_key(&key) {
            let client = room.client.clone();
            let tx = self.app_event_tx.clone();
            // History may confirm the request between composer submission and dispatch.
            let restored = retry.as_ref().map(|draft| draft.request);
            if !has_images
                && let Some(retry) = restored
                && room.messages.iter().any(|message| {
                    message.account_user_id.as_deref() == Some(&room.viewer)
                        && message
                            .request_id
                            .as_deref()
                            .and_then(|id| Uuid::parse_str(id).ok())
                            == Some(retry)
                })
            {
                self.restore_next_dot_send();
                return;
            }
            let closed = room.viewer.is_empty() || !self.config.features.enabled(Feature::TuiDots);
            let previous = room
                .retries
                .iter()
                .position(|candidate| {
                    restored.map_or(
                        !closed
                            && candidate.draft == draft
                            && candidate.reply_to.as_ref().map(|r| &r.message_id)
                                == reply_id.as_ref(),
                        |id| candidate.request == id,
                    )
                })
                .and_then(|index| room.retries.remove(index));
            let request = previous
                .as_ref()
                .map(|p| p.request)
                .or(restored)
                .unwrap_or_else(Uuid::new_v4);
            let mut retry = Retry {
                images: previous
                    .map(|p| p.images)
                    .or_else(|| retry.map(|draft| draft.uploads))
                    .unwrap_or_default(),
                draft,
                reply_to,
                request,
                restore_draft: true,
                unverified_images: has_images,
            };
            // Enter and close can be handled before the queued Send reaches the app.
            let parent = reply_id.as_deref().and_then(|id| room.reply_parent(id));
            let root = parent.map(|m| m.reply_root_message_id.as_ref().unwrap_or(&m.id).clone());
            let missing = reply_id.is_some()
                && parent.is_none_or(|m| {
                    !m.is_confirmed_participant_message(&room.viewer, &room.member)
                });
            if closed || missing {
                room.retries.push_back(retry);
                if self.chat_widget.dot_room.as_ref() == Some(&key) && missing {
                    self.restore_next_dot_send();
                    self.chat_widget.add_error_message("Reply target unavailable. Choose another message or press Esc to clear the reply.".into());
                }
                return;
            }
            let generation = room.sends.generation;
            let attempt = if has_images { Uuid::new_v4() } else { request };
            let message = Arc::new(Message {
                id: format!("local:{attempt}"),
                request_id: Some(attempt.to_string()),
                created_at: chrono::Utc::now(),
                updated_at: None,
                account_user_id: Some(room.viewer.clone()),
                role: "user".into(),
                deleted_at: None,
                content: crate::dot::transport::Content {
                    text: Some(text.clone()),
                    attachments: images::attachments(&retry.draft, &tx.pasted_images),
                },
                reply_to: retry.reply_to.clone(),
                reply_root_message_id: root,
                reactions: None,
            });
            room.pending_sends.push(PendingSend {
                message,
                attempt,
                retry: retry.clone(),
                completed: None,
            });
            let config = self.config.clone();
            let handle = server.request_handle();
            let visible = self.thread_views.current().chat_widget.dot_room.as_ref() == Some(&key);
            room.sends.push(async move {
                let result = async {
                    let current = Client::connect(&config, &handle)
                        .await
                        .map_err(|_| anyhow::anyhow!("Could not connect to Dot messaging"))?;
                    anyhow::ensure!(current.same_login(&client), "The signed-in account changed");
                    retry
                        .upload_images(&current, &key, &tx, generation, attempt, decoder.as_ref())
                        .await?;
                    current
                        .send(
                            &key,
                            retry.request,
                            &text,
                            &retry.images,
                            reply_id.as_deref(),
                        )
                        .await
                        .map_err(|_| anyhow::anyhow!("Delivery unconfirmed"))
                }
                .await;
                tx.send(AppEvent::Dot(Event::Sent {
                    generation,
                    request: attempt,
                    result: result.map(Box::new),
                }));
            });
            if visible {
                self.paint_dot_messages(tui, /*history_page*/ false);
            }
            self.restore_next_dot_send();
        }
    }
    pub(super) fn finish_dot_send(
        &mut self,
        tui: &mut tui::Tui,
        generation: Uuid,
        attempt: Uuid,
        result: anyhow::Result<Message>,
    ) {
        let Some(room) = self
            .threads
            .dots
            .rooms_mut()
            .find(|room| room.sends.generation == generation)
        else {
            return;
        };
        let visible = self.thread_views.current().chat_widget.dot_room.as_ref()
            == Some(&room.profile.messaging_room_id);
        let Some(index) = room.pending_sends.iter().position(|p| p.attempt == attempt) else {
            // A live history update already confirmed this send, or the room was replaced.
            return;
        };
        let pending = room.pending_sends.remove(index);
        match result {
            Ok(message) => {
                room.append_new_messages([message]);
                self.repaint_agents_overview();
            }
            Err(error) => {
                room.retries.push_back(pending.retry);
                if visible {
                    let notice = if self.restore_next_dot_send() {
                        "Your message is back in the composer."
                    } else {
                        "Your draft is queued behind the current draft."
                    };
                    self.chat_widget
                        .add_error_message(format!("{error}. {notice}"));
                }
            }
        }
        if visible {
            self.paint_dot_messages(tui, /*history_page*/ false);
        }
    }
}

#[cfg(test)]
#[path = "sending_tests.rs"]
mod tests;
