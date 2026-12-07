//! Keeps the single voice owner's live widget and subscription across navigation.
//! Parked widgets process their own events; only voice and account updates leave their sender.

use super::*;

use crate::app_event::VoiceControl;

impl App {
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
            std::mem::swap(&mut self.chat_widget, &mut owner);
            self.retain_realtime_replay_state_before_replace();
            std::mem::swap(&mut self.chat_widget, &mut owner);
            self.thread_views.keep_pending_voice_capture(owner);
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
        }
        if let Some(owner) = self.background_voice.as_mut()
            && owner.thread_id() == Some(thread_id)
        {
            owner.handle_server_notification(notification.clone(), /*replay_kind*/ None);
        }
        if self
            .background_voice
            .as_ref()
            .is_some_and(|owner| !owner.may_receive_realtime_transcripts())
        {
            self.retire_background_voice();
        }
    }

    pub(super) async fn detach_current_thread_for_navigation(
        &mut self,
        app_server: &mut AppServerSession,
        destination: Option<ThreadId>,
    ) {
        app_server.task_search.cancel();
        if self.reconnect.cloud_resume.as_ref().is_some_and(|resume| {
            resume.backend_id == app_server.backend_id() && Some(resume.thread_id) != destination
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
                || destination == Some(thread_id)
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
            self.abort_thread_event_listener(thread_id);
            self.threads.pending_server_profiles.remove(&thread_id);
        }
    }
}
