//! In-app session picker transitions, preserving per-thread input and the view on cancellation.

use super::*;
use futures::FutureExt;

impl App {
    pub(super) async fn capture_session_inputs(&mut self) {
        let owner = self.selected_backend_id();
        for (id, channel) in &self.threads.thread_event_channels {
            if channel.backend_id.is_none_or(|backend| backend == owner)
                && let Some(input_state) = channel.store.lock().await.input_state.clone()
            {
                self.threads
                    .input_states
                    .insert(owner.thread(*id), input_state);
            }
        }
        if let Some(key) = self.thread_views.current_key()
            && let Some(input_state) = self.chat_widget.capture_thread_input_state()
        {
            self.threads.input_states.insert(key, input_state);
        }
    }

    pub(super) async fn reconcile_saved_session_input(
        &self,
        thread_id: ThreadId,
        input: &mut ThreadInputState,
    ) -> Vec<String> {
        if let Some(channel) = self.threads.thread_event_channels.get(&thread_id) {
            let store = channel.store.lock().await;
            let live = store.buffer.iter().filter_map(ThreadBufferedEvent::turn);
            input.reconcile_reopened_queue(store.turns.iter().chain(live));
            if input.reconnect_pending
                || !input.pending_steers.is_empty()
                || input.has_unconfirmed_messages()
            {
                let confirmed = super::thread_events::confirmed_user_message_ids(
                    &store.turns,
                    store.buffer.iter(),
                );
                input.reconcile_confirmed_messages(&confirmed);
                return confirmed;
            }
        }
        Vec::new()
    }

    pub(super) fn resume_picker_ready(&self) -> bool {
        // Local subtrees and the displayed attachment still need UI reconciliation.
        self.threads.overview.pending_archives.keys().all(|key| {
            key.backend_id != self.selected_backend_id()
                && self.backend_registry.is_cloud(key.backend_id)
        })
    }

    pub(super) async fn open_resume_picker_for_backends(
        &mut self,
        tui: &mut tui::Tui,
        backends: &mut super::backend_sessions::BackendSessions,
    ) -> Result<AppRunControl> {
        let displayed_owner = self.selected_backend_id();
        let displayed_session = backends.registered_slot(displayed_owner);
        let sessions = backends.picker_views();
        let Some(first) = sessions.first() else {
            self.add_session_picker_error("No session backends are available.".into());
            self.chat_widget.maybe_send_next_queued_input();
            return Ok(AppRunControl::Continue);
        };
        let (picker_owner, current_thread_id) = if backends.is_listening(displayed_owner) {
            (
                displayed_owner,
                self.root_thread_id().or(self.current_displayed_thread_id()),
            )
        } else {
            // The disconnected thread does not belong to the fallback backend.
            (first.backend_id(), None)
        };
        self.cancel_cloud_selection();
        // Remove queued refreshes before aborting the active one, so cancellation
        // cannot start another Cloud page ahead of the picker's list requests.
        let active_owner = self.agents_overview.active_refresh.map(|(_, owner)| owner);
        for session in &sessions {
            if Some(session.backend_id()) != active_owner {
                self.cancel_cloud_inventory_refresh(session).await;
            }
        }
        if let Some(session) = active_owner.and_then(|owner| backends.session(owner)) {
            self.cancel_cloud_inventory_refresh(session).await;
        }
        let mut sources = crate::resume_picker::ResumePickerAppServers::new(sessions, picker_owner);
        for (key, archive) in &self.threads.overview.pending_archives {
            sources
                .pending_archives
                .entry(key.backend_id)
                .or_default()
                .push(archive.outcome.clone().map(drop).boxed());
        }
        let config = self.config.clone();
        let settings = self.local_settings.clone();
        let host_cwd = self.backend_preference_context.local_cwd.clone();
        let resume_picker =
            crate::resume_picker::run_resume_picker_from_existing_session_with_app_servers(
                self.environment_manager
                    .default_environment()
                    .is_some_and(|environment| environment.is_remote()),
                tui,
                &config,
                &settings,
                host_cwd.as_deref(),
                sources,
                current_thread_id,
            );
        let selection = {
            tokio::pin!(resume_picker);
            loop {
                tokio::select! {
                    result = &mut resume_picker => break result,
                    Some(AppEvent::ResetRemovedVoice(key, id, revoked, ready)) =
                        self.saved_openings.voice_rx.recv() => self.reset_removed_voice(key, id, revoked, ready),
                }
            }
        };
        match selection {
            Ok(selection) => {
                self.apply_resume_picker_selection(
                    tui,
                    backends.session_at_mut(displayed_session),
                    selection,
                )
                .await
            }
            Err(err) => {
                self.add_session_picker_error(format!("Failed to open session picker: {err}"));
                self.chat_widget.maybe_send_next_queued_input();
                Ok(AppRunControl::Continue)
            }
        }
    }

    pub(super) async fn apply_resume_picker_selection(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        selection: SessionSelection,
    ) -> Result<AppRunControl> {
        match selection {
            SessionSelection::Resume(target_session) => {
                if target_session.backend_id != app_server.backend_id() {
                    // A retry or immediate restore must wait for ArchiveFinished to clear the row.
                    let key = target_session.backend_id.thread(target_session.thread_id);
                    if let Some(job) = self.threads.overview.pending_archives.get_mut(&key)
                        && matches!(job.outcome.peek(), Some(Ok(_)))
                    {
                        job.resume = Some(target_session);
                        return Ok(AppRunControl::Continue);
                    }
                    self.app_event_tx
                        .send(AppEvent::ResumeBackendSession(target_session));
                    return Ok(AppRunControl::Continue);
                }
                let thread_id = target_session.thread_id;
                if let AppRunControl::Exit(reason) = self
                    .resume_target_session(tui, app_server, target_session)
                    .await?
                {
                    return Ok(AppRunControl::Exit(reason));
                }
                if !self.agents_overview.workspace.is_open()
                    && self.active_thread_id() == Some(thread_id)
                    && !self.threads.overview.blocks_open(&thread_id)
                    && self.overview_selected_index().is_some()
                {
                    if let Ok(mut state) = self.agents_overview.view_state.lock() {
                        state.completion = Some(crate::bottom_pane::ViewCompletion::Accepted);
                    }
                    self.chat_widget.pre_draw_tick();
                }
            }
            SessionSelection::Exit
            | SessionSelection::StartFresh
            | SessionSelection::AgentsOverview => match self.load_local_settings().await {
                Ok((settings, show_raw_agent_reasoning)) => {
                    self.config.show_raw_agent_reasoning = show_raw_agent_reasoning;
                    self.local_settings = self.local_settings.preserve_live_settings(settings);
                    self.refresh_live_preferences();
                }
                Err(err) => {
                    tracing::warn!(%err, "failed to reload preferences after closing the session picker")
                }
            },
            SessionSelection::Fork(_) => {}
        }

        self.chat_widget.maybe_send_next_queued_input();
        // Leaving alt-screen may blank the inline viewport; force a redraw either way.
        tui.frame_requester().schedule_frame();
        Ok(AppRunControl::Continue)
    }

    pub(super) fn add_session_picker_error(&mut self, message: String) {
        if self.overview_selected_index().is_some() {
            self.chat_widget.show_selection_view(SelectionViewParams {
                title: Some("Unable to resume session".to_string()),
                subtitle: Some(message.clone()),
                items: vec![SelectionItem {
                    name: "Return to command center".to_string(),
                    dismiss_on_select: true,
                    ..Default::default()
                }],
                ..SelectionViewParams::picker()
            });
        }
        self.chat_widget.add_error_message(message);
    }
}
