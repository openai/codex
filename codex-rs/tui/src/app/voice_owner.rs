//! Keeps the single voice owner's live widget and subscription across navigation.
//! Parked widgets process their own events; only voice and account updates leave their sender.

use super::*;

use crate::app_event::VoiceControl;
use std::future::Future;

use super::thread_views::ThreadView;
use crate::backend_id::ThreadKey;
use std::ops::Deref;
use std::ops::DerefMut;

/// The single voice owner remains addressable if it is also a visible peer.
pub(super) struct BackgroundVoice(pub(super) Box<ThreadView>);

impl Deref for BackgroundVoice {
    type Target = ChatWidget;

    fn deref(&self) -> &ChatWidget {
        &self.0.chat_widget
    }
}

impl DerefMut for BackgroundVoice {
    fn deref_mut(&mut self) -> &mut ChatWidget {
        &mut self.0.chat_widget
    }
}

impl From<ChatWidget> for BackgroundVoice {
    fn from(widget: ChatWidget) -> Self {
        Self(Box::new(ThreadView::new(widget)))
    }
}

impl ThreadViews {
    pub(super) fn iter_including_voice_mut<'a>(
        &'a mut self,
        voice: &'a mut Option<BackgroundVoice>,
    ) -> impl Iterator<Item = (Option<ThreadKey>, &'a mut ThreadView)> {
        let voice = voice.as_mut().and_then(|voice| {
            let key = voice.view_id().parked_key()?;
            self.get(key)
                .is_none()
                .then_some((Some(key), voice.0.as_mut()))
        });
        self.iter_mut().chain(voice)
    }

    pub(super) fn get_including_voice<'a>(
        &'a self,
        key: ThreadKey,
        voice: &'a Option<BackgroundVoice>,
    ) -> Option<&'a ThreadView> {
        self.get(key).or_else(|| {
            voice
                .as_ref()
                .filter(|v| v.view_id().parked_key() == Some(key))
                .map(|v| v.0.as_ref())
        })
    }

    pub(super) fn get_including_voice_mut<'a>(
        &'a mut self,
        key: ThreadKey,
        voice: &'a mut Option<BackgroundVoice>,
    ) -> Option<&'a mut ThreadView> {
        self.get_mut(key).or_else(|| {
            voice
                .as_mut()
                .filter(|v| v.view_id().parked_key() == Some(key))
                .map(|v| v.0.as_mut())
        })
    }
}

impl App {
    pub(super) async fn dispatch_cloud_voice_request(
        &self,
        request: impl Future<Output = Option<AppEvent>> + Send + 'static,
    ) {
        let events = self.app_event_tx.clone();
        let mut send_result = Box::pin(async move {
            if let Some(event) = request.await {
                events.send(event);
            }
        });
        // Enter the Cloud request queue before another UI event can submit a request.
        // If the queue is full, its sender reserves capacity in FIFO order.
        if futures::poll!(tokio::task::unconstrained(send_result.as_mut())).is_pending() {
            tokio::spawn(send_result);
        }
    }

    pub(super) fn recover_voice_transport_error(
        &mut self,
        thread: ThreadId,
        error: &color_eyre::Report,
    ) -> bool {
        self.backend_registry.owner(thread) == Some(self.selected_backend_id())
            && self.recover_transport_error(error)
    }

    pub(super) fn handle_realtime_start_result(&mut self, thread_id: ThreadId, result: Result<()>) {
        if let Err(error) = result
            && !self.recover_voice_transport_error(thread_id, &error)
            && let Some(owner) = self.voice_widget_for_thread(thread_id)
        {
            owner.on_realtime_error(
                format!("Voice conversation failed: {error:#}"),
                crate::chatwidget::RealtimeFailureCause::AppServerRequest,
            );
        }
    }

    /// Voice commands can outlive the displayed widget, even across a Local/Cloud switch.
    pub(super) fn voice_backend_for_event(
        &self,
        event: &AppEvent,
    ) -> Option<crate::backend_id::BackendId> {
        let thread = match event {
            AppEvent::CodexOp(
                AppCommand::RealtimeConversationStart { thread_id, .. }
                | AppCommand::RealtimeConversationStop { thread_id }
                | AppCommand::RealtimeConversationSpeech { thread_id, .. },
            )
            | AppEvent::StopRealtimeConversation { thread_id }
            | AppEvent::RealtimeCallCreated { thread_id, .. } => *thread_id,
            _ => return None,
        };
        self.backend_registry.owner(thread)
    }

    pub(super) fn voice_owner_thread_id(&self) -> Option<ThreadId> {
        self.background_voice
            .as_deref()
            .filter(|owner| owner.realtime_conversation_is_running())
            .or_else(|| {
                self.chat_widget
                    .realtime_conversation_is_running()
                    .then_some(&self.chat_widget)
            })
            .and_then(ChatWidget::thread_id)
    }

    pub(super) async fn stop_voice_for_removed_thread(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) -> Result<()> {
        if let Some(owner) = self.voice_owner_thread_id()
            && self
                .backend_registry
                .owner(owner)
                .is_none_or(|backend| backend == app_server.backend_id())
            && (owner == thread_id
                || app_server
                    .thread_read(owner, /*include_turns*/ false)
                    .await?
                    .session_id
                    == thread_id.to_string())
        {
            self.stop_realtime_conversation(app_server).await;
        }
        Ok(())
    }

    pub(super) fn voice_widget_for_thread(
        &mut self,
        thread_id: ThreadId,
    ) -> Option<&mut ChatWidget> {
        let widget = self.submission_widget(Some(thread_id));
        (widget.thread_id() == Some(thread_id)).then_some(widget)
    }

    /// A background voice call submits its own commands without changing the selection.
    pub(super) fn submission_widget(&mut self, voice_thread: Option<ThreadId>) -> &mut ChatWidget {
        if let Some(owner) = self.background_voice.as_deref_mut()
            && voice_thread.is_some()
            && owner.thread_id() == voice_thread
        {
            return owner;
        }
        &mut self.thread_views.current_mut().chat_widget
    }

    pub(super) async fn control_voice(&mut self, control: VoiceControl) {
        if let Some(thread_id) = self.voice_owner_thread_id()
            && let Some(owner) = self.voice_widget_for_thread(thread_id)
        {
            match control {
                VoiceControl::Toggle => owner.toggle_realtime_conversation(),
                VoiceControl::Stop => owner.stop_realtime_conversation(),
                VoiceControl::Mute => owner.toggle_realtime_microphone(),
            }
        } else if matches!(control, VoiceControl::Toggle)
            && !self.reconnect.offline
            && !self.archive_blocks_chat()
            && self.ensure_voice_account().await
        {
            // Preserve the ended owner's transcript before allowing another call.
            self.retire_background_voice();
            self.chat_widget.toggle_realtime_conversation();
        } else if matches!(control, VoiceControl::Mute) {
            self.chat_widget.toggle_realtime_microphone();
        }
        self.repaint_agents_overview();
    }

    pub(super) fn retire_background_voice(&mut self) {
        if let Some(mut owner) = self.background_voice.take() {
            let peer = owner.view_id().parked_key().filter(|key| {
                self.side_pair_key(key.thread_id).is_some() && self.thread_views.get(*key).is_none()
            });
            self.threads
                .retain_realtime_replay_state(&mut owner, peer.is_some());
            if let Some(key) = peer {
                self.thread_views.insert(key, *owner.0);
            }
        }
    }

    pub(super) fn restore_voice_owner_after_replay(&mut self) {
        let thread_view = self.thread_views.current_mut();
        if let Some(mut owner) = self
            .background_voice
            .take_if(|owner| owner.thread_id() == thread_view.chat_widget.thread_id())
        {
            thread_view.chat_widget.resume_background_voice(&mut owner);
        }
        if let Some((_, message)) = self
            .threads
            .background_voice_error
            .take_if(|(thread_id, _)| Some(*thread_id) == thread_view.chat_widget.thread_id())
        {
            thread_view.chat_widget.add_error_message(message);
        }
    }

    pub(super) fn deliver_background_voice_notification(
        &mut self,
        thread_id: ThreadId,
        notification: &ServerNotification,
    ) {
        if matches!(
            notification,
            ServerNotification::ThreadClosed(_)
                | ServerNotification::ThreadArchived(_)
                | ServerNotification::ThreadDeleted(_)
        ) && self.voice_owner_thread_id() == Some(thread_id)
            && let Some(owner) = self.voice_widget_for_thread(thread_id)
        {
            // The owning session is gone; no close acknowledgment can be required.
            owner.reset_realtime_conversation();
            owner.finish_closed_turn();
        }
        // Capture ordering before foreground delivery is queued or a parked owner runs.
        if matches!(
            notification,
            ServerNotification::ThreadRealtimeError(_)
                | ServerNotification::ThreadRealtimeClosed(_)
        ) && self.voice_owner_thread_id() == Some(thread_id)
            && let Some(owner) = self.voice_widget_for_thread(thread_id)
        {
            owner.observe_realtime_terminal(notification);
        }
        if let Some(owner) = self.background_voice.as_mut()
            && owner.thread_id() == Some(thread_id)
        {
            owner.handle_server_notification(notification.clone(), /*replay_kind*/ None);
        }
        if self
            .background_voice
            .as_ref()
            .is_some_and(|owner| !owner.realtime_conversation_is_running())
        {
            self.retire_background_voice();
        }
    }

    pub(super) async fn detach_current_thread_for_navigation(
        &mut self,
        app_server: &mut AppServerSession,
        destination: Option<crate::backend_id::ThreadKey>,
    ) {
        app_server.task_search.cancel();
        let owner = app_server.backend_id();
        if self.reconnect.cloud_resume.as_ref().is_some_and(|resume| {
            resume.backend_id == owner && Some(owner.thread(resume.thread_id)) != destination
        }) {
            self.reconnect.cloud_resume = None;
        }
        let thread_ids: Vec<_> = self
            .threads
            .thread_event_channels
            .iter()
            .filter(|(_, channel)| {
                channel
                    .backend_id
                    .is_none_or(|owner| owner == app_server.backend_id())
            })
            .map(|(id, _)| *id)
            .collect();
        for thread_id in thread_ids {
            if self.voice_owner_thread_id() == Some(thread_id)
                || destination == Some(owner.thread(thread_id))
                || self.threads.side_threads.contains_key(&thread_id)
                || self
                    .threads
                    .overview
                    .dispatched_requests
                    .contains_key(&thread_id)
                || self
                    .threads
                    .overview
                    .blank_sessions
                    .contains_key(&thread_id)
            {
                continue;
            }
            self.cancel_cloud_inventory_refresh(app_server).await;
            let detached = if destination.is_some() {
                self.unsubscribe_idle_thread(app_server, thread_id).await
            } else {
                app_server
                    .thread_unsubscribe(thread_id)
                    .await
                    .map(|()| true)
            };
            match detached {
                Ok(false) => continue,
                Ok(true) => {}
                Err(err) => tracing::warn!("failed to unsubscribe thread {thread_id}: {err}"),
            }
            self.forget_parked_root(owner.thread(thread_id));
            self.abort_thread_event_listener(thread_id);
            self.threads.pending_server_profiles.remove(&thread_id);
        }
    }
}
