//! Focus the real editor immediately. Enable sending only after Cloud confirms ownership.

use super::*;
use crate::app::thread_views::ThreadView;
use crate::app_event::CloudTaskFocus;
use std::sync::PoisonError;

type Reply = futures::future::BoxFuture<'static, Result<bool, TypedRequestError>>;

/// The backend can grant write access while the reply receiver is alive.
pub(super) struct Admission(Arc<std::sync::Mutex<Option<Reply>>>);

impl Drop for Admission {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

pub(super) fn start(handle: CloudRequestHandle, id: ThreadId) -> (Admission, Reply) {
    let request = async move { handle.select_visible_thread(id.to_string()).await };
    let admission = Admission(Arc::new(std::sync::Mutex::new(Some(Box::pin(request)))));
    let reply = Arc::clone(&admission.0);
    // One poll of the local command and reply channels. Never hold the lock across a wait.
    let response = std::future::poll_fn(move |cx| {
        let mut guard = reply.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .as_mut()
            .map_or(Poll::Ready(Ok(false)), |rpc| rpc.as_mut().poll(cx))
    });
    (admission, Box::pin(response))
}

impl App {
    pub(super) fn prompt_cloud_retry(&mut self, key: ThreadKey) {
        use crate::bottom_pane::SelectionItem;
        use crate::bottom_pane::SelectionViewParams;
        let subtitle = if self.chat_widget.cloud_submission_pending() {
            "Your message will send when you reconnect. Press Esc twice to cancel."
        } else {
            self.chat_widget.fail_cloud_connection();
            "Your draft is still here."
        };
        self.chat_widget.show_selection_view(SelectionViewParams {
            title: Some("Couldn’t connect to Cloud".into()),
            subtitle: Some(subtitle.into()),
            allow_input_when_disconnected: true,
            items: vec![SelectionItem {
                name: "Try again".into(),
                actions: vec![Box::new(move |tx| tx.send(AppEvent::RetryCloudTask(key)))],
                dismiss_on_select: true,
                ..Default::default()
            }],
            ..SelectionViewParams::picker()
        });
    }

    pub(in crate::app) fn retry_cloud_task(&mut self, key: ThreadKey) {
        let selected = self.thread_views.current_key() == Some(key)
            && self.chat_widget.cloud_connection_pending();
        if selected && self.check_cloud_access(key.backend_id).is_ok() {
            self.accept_cloud_row(key);
        }
    }

    fn accept_cloud_row(&mut self, key: ThreadKey) {
        let rows = &mut self.agents_overview.cloud_rows;
        rows.manual.remove(&key);
        if let Some(row) = rows.rows.get_mut(&key) {
            row.retry_at = None;
        }
        self.finish_selected_search(key.thread_id);
    }

    pub(in crate::app) async fn focus_cloud(
        &mut self,
        tui: &mut tui::Tui,
        backends: &mut BackendSessions,
        focus: &CloudTaskFocus,
        verify: impl AsyncFnOnce(&CloudRequestHandle) -> bool,
    ) -> Result<(), AppRunControl> {
        let target = &focus.target;
        let key = target.backend_id.thread(target.thread_id);
        let close_dock_id = focus.close_dock_id.filter(|_| {
            self.workspace_center_owns_input() && self.thread_views.current_key() != Some(key)
        });
        self.focus_cloud_editor(tui, backends, target, verify)
            .await?;
        // A blocked switch also returns Ok. Check the displayed key because
        // the editor accepts input while its Cloud subscription is still pending.
        if let Some(id) = close_dock_id
            && self.agents_overview.workspace.dock_id() == Some(id)
            && self.thread_views.current_key() == Some(key)
            && let Some(server) = backends.session(key.backend_id)
        {
            self.close_command_center(tui, server).await;
            tui.frame_requester().schedule_frame();
        }
        Ok(())
    }

    async fn focus_cloud_editor(
        &mut self,
        tui: &mut tui::Tui,
        backends: &mut BackendSessions,
        target: &SessionTarget,
        verify: impl AsyncFnOnce(&CloudRequestHandle) -> bool,
    ) -> Result<(), AppRunControl> {
        let (owner, id) = (target.backend_id, target.thread_id);
        let key = owner.thread(id);
        let same_backend = self.selected_backend_id() == owner;
        if self.windows_sandbox_blocks_thread_switch()
            || self.reject_pending_permission_root_switch()
            || self.chat_widget.fork_in_progress
        {
            return Ok(());
        }
        if self.voice_owner_thread_id().is_some() {
            self.add_session_picker_error("End the voice call before switching.".into());
            return Ok(());
        }
        let managed = self.agents_overview.cloud_rows.manages(owner);
        let slot = backends.listening_slot(owner).filter(|_| managed);
        let cloud = slot.zip(self.cloud_settings(backends, owner));
        let Some((slot, mut settings)) = cloud.filter(|_| self.eligible_cloud_row(key)) else {
            self.add_session_picker_error("The Cloud task is no longer available.".into());
            return Ok(());
        };
        if let Err(reason) = self.check_cloud_access(owner) {
            self.add_session_picker_error(reason.into());
            return Ok(());
        }
        let current = self.thread_views.current_key() == Some(key);
        let _guard = self.chat_widget.pause_input_for_resume_handoff();
        let server = backends.session_at_mut(slot);
        let mut resident = None;
        if !current {
            // Only borrow a preview started by the list. A warm selection needs no preview RPC.
            if self.agents_overview.cloud_rows.needs_preview(key) && tui.is_owned_screen() {
                let reader = self.cloud_reader(tui, target.clone(), String::new());
                let rows = &mut self.agents_overview.cloud_rows;
                rows.rows.entry(key).or_default().preview = Some(reader);
            }
            self.cancel_cloud_selection();
            self.cancel_cloud_inventory_refresh(server).await;
            let root = self.prepare_loaded_root(tui, server, key, &settings, /*picker*/ true);
            resident = root.await?;
            if resident.is_none() {
                // Apply /resume's directory trust and settings without reading history.
                let source = crate::app::resume_preparation::ResumeSource::Backend(&settings);
                let config = self.resume_config_for_target(tui, server, target, source);
                (settings.config, settings.local_settings) = config.await?;
            }
            self.drain_outgoing_thread_events(/*reattached*/ None).await;
        }
        let saved = self.thread_views.get(key).is_some()
            || self.threads.input_states.contains_key(&key)
            || self.threads.thread_event_channels.contains_key(&id);
        let rows = &mut self.agents_overview.cloud_rows;
        if saved && !matches!(&rows.handle, Some(h) if Box::pin(verify(h)).await) {
            rows.login_revoked.cancel();
            rows.reset();
            self.cloud_account_access_lost(owner);
            self.add_session_picker_error("Check your Cloud sign-in and reopen Codex.".into());
            return Ok(());
        }
        let login = Arc::downgrade(&rows.login);
        if let Some(view) = self.thread_views.get_mut(key) {
            if !view.chat_widget.cloud_task_login.ptr_eq(&login) {
                view.chat_widget.cancel_startup_submission();
            }
            view.chat_widget.cloud_task_login = login.clone();
        }
        let listed = self.threads.overview.listed(id).map(|row| row.name.clone());
        let name = listed.unwrap_or_else(|| self.thread_views.get(key)?.chat_widget.thread_name());
        self.accept_cloud_row(key);
        if current {
            if (self.thread_unavailable(id) || self.chat_widget.cloud_connection_pending())
                && !self.chat_widget.is_external_writer_view()
            {
                self.chat_widget.begin_cloud_connection(id, name);
                self.restore_thread_rename();
            }
            if !self.agents_overview.workspace.is_open() {
                self.agents_overview.view().completion =
                    Some(crate::bottom_pane::ViewCompletion::Accepted);
                self.chat_widget.pre_draw_tick();
            }
            self.focus_workspace_composer(tui);
            return Ok(());
        }
        if same_backend {
            self.saved_openings.abandon();
            self.capture_root_for_navigation().await;
            self.capture_session_inputs().await;
            self.save_active_thread_state().await;
            // The Cloud worker releases idle subscriptions outside Command Center on promotion.
            self.retain_thread_subscriptions();
            server.task_search.cancel();
            self.reconnect.cloud_resume = None;
        } else {
            let switching = Arc::new(());
            self.agents_overview.cloud_rows.switching = Arc::downgrade(&switching);
            let next = settings.clone();
            self.switch_backend_context(tui, backends, slot, id, next, /*bootstrap*/ None)
                .await;
        }
        let server = backends.session_at_mut(slot);
        if let Some(root) = resident {
            if let Some(view) = self.thread_views.get_mut(key) {
                view.chat_widget.begin_cloud_connection(id, name);
            }
            self.activate_loaded_root(tui, server, key, root).await;
            if !same_backend {
                self.bind_backend_workspace(server, self.config.cwd.to_path_buf());
            }
            return Ok(());
        }
        self.forget_parked_root(key);
        let keep_source = self.reset_thread_event_state_for(Some(key)).await;
        self.local_settings = settings.local_settings;
        let notify = &self.local_settings.tui.notification_settings;
        tui.set_notification_settings(notify.method, notify.condition);
        self.config = settings.config;
        self.overlay = None;
        self.cancel_pending_key_chord();
        let retained = self.thread_views.get_mut(key);
        if let Some(view) = retained.filter(|v| v.chat_widget.cloud_connection_pending()) {
            view.chat_widget.display_thread_name(id, name);
        } else {
            let mut init = self.chatwidget_init_for_forked_or_resumed_thread(
                tui,
                self.config.clone(),
                /*initial_user_message*/ None,
            );
            if !same_backend || init.model_catalog.backend != Some(owner) {
                // Never present the previous host's account or execute its workspace commands.
                init.status_account_display = None;
                init.initial_plan_type = None;
                init.has_chatgpt_account = false;
                init.has_codex_backend_auth = false;
                let models = ModelCatalog::new(Vec::new(), /*provider*/ None);
                init.model_catalog = Arc::new(models.for_backend(owner, &mut self.provider_writes));
                let runner = AppServerWorkspaceCommandRunner::new(server.request_handle());
                init.workspace_command_runner = Some(Arc::new(runner));
                init.model = None;
            }
            let mut widget = ChatWidget::new_with_app_event(init);
            widget.cloud_task_login = login;
            widget.begin_cloud_connection(id, name);
            if let Some(mut input) = self.threads.input_states.remove(&key) {
                // Hold interrupted submissions until history supplies their receipts.
                input.reconnect_pending = true;
                widget.restore_reconnected_input(Some(input), &[]);
            }
            let mut view = ThreadView::new(widget);
            view.task_root = Some(key);
            self.thread_views.insert(key, view);
        }
        self.switch_resident_view(tui, key, keep_source);
        self.restore_thread_rename();
        self.bind_backend_workspace(server, self.config.cwd.to_path_buf());
        self.chat_widget
            .note_rendered_width(tui.terminal.last_known_screen_size.width);
        self.refresh_status_line();
        tui.clear_pending_history_lines();
        if self.agents_overview.workspace.is_open() {
            self.focus_workspace_composer(tui);
            self.repaint_agents_overview();
        }
        self.statusline_metrics.begin_visit();
        tui.frame_requester().schedule_frame();
        Ok(())
    }

    pub(in crate::app) fn archived_cloud_selection(&self) -> Option<ThreadKey> {
        let key = self.thread_views.current_key()?;
        let overview = &self.threads.overview;
        (self.chat_widget.cloud_connection_pending()
            && overview.archived_threads.contains(&key.thread_id)
            && self.agents_overview.cloud_rows.contains(key))
        .then_some(key)
    }

    pub(in crate::app) async fn open_archived(
        &mut self,
        tui: &mut tui::Tui,
        backends: &mut BackendSessions,
        key: ThreadKey,
        verify: impl AsyncFn(&CloudRequestHandle) -> bool,
    ) {
        let id = key.thread_id;
        let mut view = ThreadOpenState::read_only(crate::chatwidget::ReadOnlyThread::Archived);
        let server = backends.session_at_mut(backends.registered_slot(key.backend_id));
        let mut history = None;
        let load = async {
            let Some(handle) = &self.agents_overview.cloud_rows.handle else {
                return false;
            };
            let valid = verify(handle).await;
            if !valid || self.root_session().await.is_some() {
                return valid;
            }
            let read = view.read_history(server, &self.config, &self.local_settings, id);
            history = Some(read.await);
            verify(handle).await
        };
        if let Ok(true) = tokio::time::timeout(Duration::from_secs(15), load).await {
            view.prepare_widget(&mut self.chat_widget);
            if let Some(history) = history {
                let install = async {
                    let thread = history?;
                    self.scrollback_has_older_history = server.has_older_history(id);
                    self.enqueue_primary_thread_session(thread.session, thread.turns)
                        .await
                };
                if let Err(err) = Box::pin(install).await {
                    self.add_session_picker_error(err.to_string());
                }
            }
            self.chat_widget.archive_cloud_connection();
            view.apply(self, id);
        } else {
            self.cloud_account_access_lost(key.backend_id);
            // Don't offer unarchive against an unverified account.
            self.chat_widget.cloud_task_login = std::sync::Weak::new();
            self.chat_widget.fail_cloud_connection();
            self.add_session_picker_error("Check your Cloud sign-in and reopen Codex.".into());
        }
        self.finish_thread_input_drain(tui, ThreadTransition::DiscardTypeahead);
    }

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
