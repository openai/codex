//! Closing a room releases history and workers. Only same-account drafts survive a reopen.
use super::*;

impl State {
    pub(super) async fn check_queued_login(&self, client: &mut Client) -> anyhow::Result<()> {
        for room in self.room.iter().chain(self.parked.values()) {
            client.reuse_viewer(&room.client);
        }
        client.check_login().await
    }

    pub(super) fn close_room(&mut self, id: &str) {
        let Some(room) = self
            .room
            .as_mut()
            .filter(|room| room.profile.id == id)
            .or_else(|| self.parked.get_mut(id))
        else {
            return;
        };
        self.memberships
            .retain(|_, key| key != &room.profile.messaging_room_id);
        room.retain_unconfirmed_sends();
        room.history = HistoryState::NeedsSnapshot;
        room.generation = Uuid::new_v4();
        room.sync = Default::default();
        room.paging = None;
        room.reply_histories.clear();
        room.reply_draft_source = None;
        room.reactions.clear();
        room.messages.clear();
        room.previews = Default::default();
        room.links = Default::default();
        room.viewer.clear();
        room.member.clear();
        room.before = None;
        room.bookmark = None;
    }
}

impl App {
    /// Settings can disable Dots one event before the visible widget is replaced.
    pub(super) fn dot_is_active(&self) -> bool {
        self.chat_widget.dot_room.is_some() && self.config.features.enabled(Feature::TuiDots)
    }

    pub(super) async fn revoke_dot_access(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        id: &str,
    ) -> Result<()> {
        if self.chat_widget.opening_dot.as_ref().is_some_and(|job| {
            job.target
                .as_deref()
                .or(self.threads.dots.primary_id.as_deref())
                == Some(id)
        }) {
            self.chat_widget.opening_dot = None;
        }
        self.threads.dots.directory.remove(id);
        self.repaint_agents_overview();
        if self.threads.dots.primary_id.as_deref() == Some(id) {
            self.threads.dots.primary_id = None;
        }
        if self.chat_widget.dot_room.is_some()
            && self
                .threads
                .dots
                .room
                .as_ref()
                .is_some_and(|room| room.profile.id == id)
        {
            self.leave_dot(tui, server, /*close*/ true).await?;
            self.chat_widget
                .add_error_message("This Dot is unavailable.".into());
        } else {
            self.threads.dots.close_room(id);
            self.sync_side_thread_ui();
        }
        Ok(())
    }

    /// Reconcile a live settings reload as well as a widget replacement.
    pub(in crate::app) fn sync_dot_availability(&mut self) {
        let enabled = self.config.features.enabled(Feature::TuiDots);
        if enabled
            != self
                .chat_widget
                .config_ref()
                .features
                .enabled(Feature::TuiDots)
        {
            if enabled {
                // A directory may already be loading when we replace the widget.
                if self.overview_selected_index().is_some() {
                    self.app_event_tx.send(AppEvent::Dot(Event::Discover));
                }
            } else {
                self.threads.dots.directory = Default::default();
                self.chat_widget.opening_dot = None;
                // Loaded has installed a widget, but it doesn't own the parked draft or
                // history yet. Don't let a resumed worker paint that history into it.
                if let Some(room) = &self.threads.dots.room
                    && room.history == HistoryState::AwaitingPresentation
                {
                    let id = room.profile.id.clone();
                    self.threads.dots.close_room(&id);
                }
            }
            self.restart_dot_subscription();
            if !enabled
                && let Some(room) = &self.threads.dots.room
                && self.chat_widget.dot_room.as_ref() == Some(&room.profile.messaging_room_id)
            {
                self.app_event_tx
                    .send(AppEvent::Dot(Event::OptOut(room.generation)));
            }
            self.sync_side_thread_ui();
            self.repaint_agents_overview();
        }
    }

    pub(in crate::app) fn restart_dot_subscription(&mut self) {
        let enabled = self.config.features.enabled(Feature::TuiDots);
        for room in self.threads.dots.rooms_mut() {
            // A closed room has no viewer. A paused room still has one and
            // should resume when the user returns to an opted-in workspace.
            if room.sync.poll.is_none() && room.viewer.is_empty() {
                continue;
            }
            for write in room.reactions.values_mut() {
                if let reactions::Write::Pending(pending) = write {
                    *write = pending.interrupted();
                }
            }
            room.sync.restart();
            room.links.cancel_refresh();
            if !enabled {
                // Invalidate queued reads while keeping the unsent draft for a later opt-in.
                room.generation = Uuid::new_v4();
                room.history = HistoryState::NeedsSnapshot;
                room.paging = None;
                room.previews.pause();
                for history in &mut room.reply_histories {
                    history.observe(&crate::dot::live::Update::Subscribed { gap: true });
                }
                room.retain_unconfirmed_sends();
                continue;
            }
            let subscription = crate::dot::live::Subscription::start(
                room.client.clone(),
                room.profile.messaging_room_id.clone(),
                room.sync.offsets.clone(),
            );
            room.sync.poll = Some(AbortOnDropHandle::new(tokio::spawn(
                subscription.forward(room.generation, self.app_event_tx.clone()),
            )));
        }
    }
    pub(in crate::app) fn recheck_dot_login(&mut self, server: &AppServerSession) {
        self.threads.dots.directory = Default::default();
        self.repaint_agents_overview();
        if self.overview_selected_index().is_some() {
            self.discover_dot_for_agents(server);
        }
        if self.chat_widget.opening_dot.take().is_some() {
            self.chat_widget.request_redraw();
        }
        if let Some(room) = &self.threads.dots.room {
            let client = room.client.clone();
            let generation = room.generation;
            let tx = self.app_event_tx.clone();
            let handle = server.request_handle();
            let config = self.config.clone();
            tokio::spawn(async move {
                if client.recheck_login(&config, &handle).await.is_err() {
                    tx.send(AppEvent::Dot(Event::IdentityChanged(generation)));
                }
            });
        }
    }
    pub(super) async fn forget_dot_login(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        id: Uuid,
    ) -> Result<()> {
        if self.threads.dots.room_for_generation(id).is_none() {
            return Ok(());
        }
        self.chat_widget.opening_dot = None;
        if self.chat_widget.dot_room.is_some() {
            self.leave_dot(tui, server, /*close*/ true).await?;
            self.chat_widget.add_info_message(
                "Your Dot connection closed. Use /dot to reconnect with the current account."
                    .into(),
                /*hint*/ None,
            );
        }
        self.threads.dots = State::default();
        self.sync_side_thread_ui();
        self.repaint_agents_overview();
        // Installation may already have a replacement catalog. Recheck after this event.
        if self.overview_selected_index().is_some() {
            self.app_event_tx.send(AppEvent::Dot(Event::Discover));
        }
        Ok(())
    }
}
