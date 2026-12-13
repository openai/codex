//! Focus the real editor immediately. Enable sending only after Cloud confirms ownership.

use super::*;

impl App {
    pub(super) async fn install_cloud_row(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        key: ThreadKey,
        cache: Cached,
    ) {
        let id = key.thread_id;
        if let Some(bootstrap) = self.agents_overview.cloud_rows.bootstrap.get().cloned() {
            self.bind_account(server, bootstrap);
            let catalog = Arc::clone(&self.model_catalog);
            self.chat_widget.refresh_retained_model_catalog(catalog);
        }
        if self.root_channel().is_some() || !self.transcript_cells.is_empty() {
            // Keep the reading anchor. Pagination belongs to the new snapshot.
            let mut reading = self.thread_views.current_mut().take_reading_for_replay();
            reading.history = crate::pager_overlay::TranscriptHistoryState::Idle;
            self.reset_transcript_state_after_clear();
            self.before_replay = Some(reading);
            self.thread_views.detach();
            tui.defer_thread_switch_clear();
        }
        server.install_attachment_metadata(id, cache.metadata, /*observed_receipt*/ true);
        let snapshot = cache.store.snapshot();
        if let Some(session) = &snapshot.session {
            Self::sync_session_permissions(&mut self.config, session);
        }
        let overview = &mut self.threads.overview;
        overview.dispatched_requests.entry(id).or_default();
        if cache.store.latest_turn_id.is_some() {
            overview.blank_sessions.remove(&id);
            overview.draft_cloud_environments.remove(&id);
        }
        self.threads.input_states.remove(&key);
        self.upsert_agent_picker_thread(
            id, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
        );
        self.sync_agent_picker_thread(id);
        let mut channel = ThreadEventChannel::with_store(Arc::new(Mutex::new(cache.store)));
        channel.backend_id = Some(key.backend_id);
        self.threads.thread_event_channels.insert(id, channel);
        self.activate_thread_channel(id).await;
        if cache.blocks_direct_input {
            self.mark_primary_thread_parent_owned(id);
        }
        self.scrollback_has_older_history = server.has_older_history(id);
        self.recap.seed_from_turns(&snapshot.turns, Instant::now());
        self.clear_runtime_permission_overrides();
        self.replay_thread_snapshot(snapshot, /*resume_restored_queue*/ false);
        self.queue_thread_replay_finished(id);
        self.adopt_attached_permissions(id);
        self.reconcile_local_permissions().await;
        self.refresh_status_line();
        self.repaint_agents_overview();
    }
}
