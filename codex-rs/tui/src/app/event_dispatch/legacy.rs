//! Ordered transitions carried over from the original event loop.
//!
//! Only the explicit cases at the end of the synchronous dispatcher reach this module.
//! Do new asynchronous work on a worker and deliver its result as an app event.

use super::*;
use crate::app::model_defaults::DefaultSave;

impl App {
    #[rustfmt::skip]
    pub(super) async fn run_legacy_event(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        pending: LegacyEvent,
    ) -> Result<AppRunControl> {
        let LegacyEvent { event, from_agents_overview, sparkle_model, verify_daemon } = pending;
        if verify_daemon {
            self.verify_managed_daemon().await;
        }
        match event {
            AppEvent::OpenDaemonMenu => {
                let policy_error = if self.daemon_cli_executable.is_some()
                    && !matches!(self.app_server_target, AppServerTarget::Remote { .. } | AppServerTarget::Cloud)
                {
                    codex_app_server_daemon::ensure_updates_allowed().await.err().map(|error| error.to_string())
                } else {
                    None
                };
                self.open_daemon_menu(policy_error.as_deref());
            }
            AppEvent::ConfirmDaemonUpdate(source) => {
                match codex_app_server_daemon::ensure_updates_allowed().await {
                    Ok(()) => self.confirm_daemon_update(source),
                    Err(error) => self.chat_widget.add_error_message(error.to_string()),
                }
            }
            AppEvent::RunDaemonUpdate(source) => {
                if let Err(error) = codex_app_server_daemon::ensure_updates_allowed().await {
                    self.chat_widget.add_error_message(error.to_string());
                    return Ok(AppRunControl::Continue);
                }
                self.pending_update_action = Some(UpdateAction::Daemon(source));
                return Ok(self.handle_exit_mode(app_server, ExitMode::Immediate).await);
            }
            AppEvent::UserVerificationApproved { prompt_cancelled, thread_id, server_name, request_id } => {
                if !prompt_cancelled.is_cancelled() {
                    Box::pin(self.start_user_verification(app_server, thread_id, server_name, request_id, prompt_cancelled)).await?;
                }
            }
            AppEvent::UserVerificationFinished { prompt_cancelled, backend_id: _, thread_id, server_name, request_id, attempt_id, result } => {
                // Keep this RPC future out of the event loop's stack frame.
                if !prompt_cancelled.is_cancelled() {
                    Box::pin(self.finish_user_verification(app_server, thread_id, server_name, request_id, attempt_id, result)).await?;
                }
            }
            AppEvent::ContinueMisalignment(review) => {
                self.continue_misalignment(app_server, review).await;
            }
            AppEvent::ChooseNewSessionCheckout { name }
            | AppEvent::NewSession { name }
            | AppEvent::NewSessionInCurrentWorktree { name } => {
                crate::boxed_future!(self.start_fresh_session(
                    tui, app_server, FreshSessionStart::NewConversation,
                    /*initial_user_message*/ None, name,
                ))
                .await;
                if self.chat_widget.has_misalignment_policy_violation() {
                    self.chat_widget.show_misalignment_policy_precaution();
                }
            }
            AppEvent::ContinueProviderChat { thread_id } => {
                // A queued shortcut must still refer to the locked chat on screen.
                if self.chat_widget.thread_id() == Some(thread_id)
                    && self.chat_widget.has_provider_error()
                    && let Some(path) = self.chat_widget.rollout_path()
                {
                    let name = self
                        .chat_widget
                        .thread_name()
                        .filter(|name| !name.trim().is_empty())
                        .map_or_else(
                            || "our previous conversation".to_string(),
                            |name| format!("“{name}”"),
                        );
                    let message = format!(
                        "Read {name} and let’s continue where we left off.\n\nSaved conversation: {}",
                        path.display(),
                    );
                    crate::boxed_future!(self.start_fresh_session(
                        tui,
                        app_server,
                        FreshSessionStart::PreserveCurrentView(None),
                        /*initial_user_message*/ None,
                        /*new_thread_name*/ None,
                    ))
                    .await;
                    if self
                        .chat_widget
                        .thread_id()
                        .is_some_and(|new_id| new_id != thread_id)
                    {
                        self.chat_widget
                            .restore_user_message_to_composer(message.into());
                    }
                }
            }
            AppEvent::StartupThreadStarted { result, cloud_environment, .. } => {
                let thread_id = result.as_ref().ok().map(|started| started.session.thread_id);
                self.handle_startup_thread_started(app_server, result).await?;
                if let Some(thread_id) = thread_id
                    && self.thread_views.current_key() == Some(app_server.backend_id().thread(thread_id))
                    && let Some(environment) = cloud_environment
                {
                    self.threads.overview.draft_cloud_environments.insert(thread_id, (app_server.backend_id(), environment));
                }
            }
            AppEvent::ChooseStatuslineProvider { scan, id, key } => self.choose_statusline_provider(scan, id, key, app_server).await,
            AppEvent::CreateCustomStatusline { backend, thread_id, key } => {
                if app_server.thread_params_mode() != crate::ThreadParamsMode::Cloud
                    && self.chat_widget.custom_statusline_enabled()
                    && self.chat_widget.active_view_is(crate::bottom_pane::StatusLineSetupView::VIEW_ID)
                    && self.chat_widget.model_catalog().backend == backend
                    && backend.is_none_or(|id| id == app_server.backend_id())
                    && self.current_displayed_thread_id() == thread_id
                {
                    crate::boxed_future!(self.start_statusline_authoring(tui, app_server)).await;
                    if self.current_displayed_thread_id() != thread_id {
                        self.chat_widget.suppress_current_view_key_until_release(
                            key,
                            Instant::now(),
                            crate::activation_key_guard::ActivationKeySuppression::PressOnlyFallback,
                        );
                    }
                }
            }
            AppEvent::StatuslineRead(event) => {
                self.thread_views.current_mut().chat_widget.handle_statusline_read(event, app_server, &self.statusline_metrics).await;
            }
            AppEvent::OlderThreadHistoryLoaded { key, cursor, result } => {
                if key.backend_id != app_server.backend_id() {
                    return Ok(AppRunControl::Continue);
                }
                let thread_id = key.thread_id;
                if let Err(err) = self
                    .handle_older_history_page(tui, app_server, thread_id, &cursor, result)
                    .await
                {
                    app_server.cancel_older_history_page(thread_id, &cursor);
                    self.fail_older_history_page(tui, thread_id);
                    tracing::warn!(%thread_id, error = %err, "failed to load older transcript history");
                }
            }
            AppEvent::OpenWarnings => self.open_warnings(),
            AppEvent::ExportTranscript { destination, loaded_only } => {
                if let Err(error) = self.export_transcript(tui, app_server, destination, loaded_only).await {
                    self.chat_widget
                        .add_command_feedback(Err(format!("Export failed: {error}")));
                }
                if self.chat_widget.no_modal_or_popup_active() {
                    self.chat_widget
                        .set_queue_autosend_suppressed(/*suppressed*/ false);
                    self.chat_widget.maybe_send_next_queued_input();
                }
            }
            AppEvent::ClearUi { name } => {
                // Fresh session attachment clears the terminal after preserving the source view.
                crate::boxed_future!(self.start_fresh_session(
                    tui,
                    app_server,
                    FreshSessionStart::PreserveCurrentView(Some(ThreadStartSource::Clear)),
                    /*initial_user_message*/ None,
                    name,
                ))
                .await;
            }
            AppEvent::ImplementPlanInFreshSession { plan } => {
                crate::boxed_future!(self.implement_plan_in_fresh_session(tui, app_server, plan)).await?;
            }
            AppEvent::OpenExternalAgentConfigMigration => {
                let cwd = if self.chat_widget.thread_id().is_some()
                    || !app_server.uses_remote_workspace()
                {
                    Some(self.chat_widget.config_ref().cwd.to_path_buf())
                } else {
                    app_server.remote_cwd_override().map(Path::to_path_buf)
                };
                match crate::external_agent_config_migration::flow::handle_external_agent_config_migration_prompt(
                    tui,
                    app_server,
                    cwd.as_deref(),
                )
                .await
                {
                    Ok(ExternalAgentConfigMigrationFlowOutcome::Started(lines)) => {
                        self.chat_widget.add_plain_history_lines(lines);
                    }
                    Ok(ExternalAgentConfigMigrationFlowOutcome::NoItems) => {
                        self.chat_widget.add_info_message(
                            crate::external_agent_config_migration::flow::EXTERNAL_AGENT_CONFIG_MIGRATION_NO_ITEMS_MESSAGE
                                .to_string(),
                            /*hint*/ None,
                        );
                    }
                    Ok(ExternalAgentConfigMigrationFlowOutcome::Cancelled) => {}
                    Ok(ExternalAgentConfigMigrationFlowOutcome::TerminalError(err)) => {
                        return Err(err.into());
                    }
                    Err(error_message) => {
                        self.chat_widget.add_error_message(error_message);
                    }
                }
                tui.frame_requester().schedule_frame();
            }
            AppEvent::ResumeUnarchivedThread(thread_id) => {
                if self.current_displayed_thread_id() == Some(thread_id)
                    && self.chat_widget.is_archived_view()
                    && self.threads.thread_event_channels.get(&thread_id).is_some_and(|channel| !channel.archived)
                {
                    archived_thread::resume_after_unarchive(self, tui, app_server, thread_id).await;
                }
            }
            AppEvent::ResumeSessionByIdOrName(id_or_name) => {
                match crate::lookup_session_target_with_app_server(
                    crate::resume_picker::SessionPickerAction::Resume,
                    app_server,
                    &self.config,
                    &id_or_name,
                )
                .await
                {
                    Ok(Some(target_session)) => {
                        return self
                            .resume_target_session(tui, app_server, target_session)
                            .await;
                    }
                    Ok(None) => {
                        self.chat_widget.add_error_message(format!(
                            "No saved chat found matching '{id_or_name}'."
                        ));
                    }
                    Err(err)
                        if app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud
                            && err
                                .downcast_ref::<TypedRequestError>()
                                .is_some_and(crate::app_server_session::is_detached_cloud_thread_read) =>
                    {
                        self.chat_widget.add_error_message(
                            "Run /resume without an ID and select the Cloud chat from the picker."
                                .to_string(),
                        );
                    }
                    Err(err) => {
                        if !self.recover_transport_error(&err) {
                            self.chat_widget.add_error_message(err.to_string());
                        }
                    }
                }
            }
            AppEvent::ArchiveCurrentThread => {
                return self.archive_current_thread(tui, app_server).await;
            }
            AppEvent::RequestSideArchive(target) => {
                sidebar_close::confirm_archive(self, target).await;
            }
            AppEvent::ArchiveSideThread { thread_id, key } => {
                if self.current_displayed_thread_id() == Some(thread_id) {
                    if let Err(err) = crate::boxed_future!(sidebar_close::execute(self, tui, app_server, thread_id, sidebar_close::Action::Archive)).await
                        && !self.recover_transport_error(&err)
                    {
                        self.chat_widget.add_error_message(err.to_string());
                    }
                    self.chat_widget.suppress_current_view_key_until_release(
                        key,
                        Instant::now(),
                        crate::activation_key_guard::ActivationKeySuppression::PressOnlyFallback,
                    );
                }
            }
            AppEvent::ArchiveFinished { backend_id, thread_id, result, mut overview } => {
                let key = backend_id.thread(thread_id);
                if let Some(mut archive) = self.threads.overview.pending_archives.remove(&key) {
                    if let Some(target) = archive.resume {
                        self.app_event_tx.send(AppEvent::ResumeBackendSession(target));
                    }
                    if result.is_ok() {
                        if let Some(removal) = &overview && removal.removes_subtree {
                            archive.targets.extend(self.known_thread_subtree(thread_id));
                            archive.targets.extend(removal.detached);
                        }
                        self.threads.overview.refresh_thread_ids.extend(archive.targets.intersection(&archive.restored));
                        archive.targets.retain(|id| !archive.restored.contains(id));
                        if let Some(removal) = &mut overview {
                            removal.detached = self.root_thread_id().filter(|id| archive.targets.contains(id));
                            if backend_id == app_server.backend_id() && removal.detached.is_some() && !removal.removes_subtree {
                                self.capture_session_inputs().await;
                                self.retain_thread_subscriptions();
                                self.threads.thread_event_channels.remove(&thread_id);
                            }
                            self.prepare_agents_overview_removal(&archive.targets);
                        }
                        self.threads.dynamic_tool_tasks.retain(|(backend, _), task| {
                            *backend != backend_id || !ThreadId::from_string(&task.source).is_ok_and(|id| archive.targets.contains(&id))
                        });
                        for thread_id in archive.targets {
                            self.cancel_archived_cloud_send(backend_id.thread(thread_id));
                            self.threads.input_states.remove(&backend_id.thread(thread_id));
                            self.threads.overview.dispatched_requests.remove(&thread_id);
                            self.track_agents_overview_notification(&ServerNotification::ThreadArchived(
                                codex_app_server_protocol::ThreadArchivedNotification {
                                    thread_id: thread_id.to_string(),
                                },
                            ));
                            if overview.is_some() {
                                self.forget_parked_root(backend_id.thread(thread_id));
                                self.threads.overview.refresh_notifications.remove(&thread_id);
                            } else {
                                self.discard_thread_local_state(thread_id).await;
                            }
                        }
                    }
                    let input = archive.input_hold.take_if(|(k, _)| result.is_err()
                        && !archive.restored.contains(&k.thread_id)
                        && overview.as_ref().and_then(|r| r.detached) != Some(k.thread_id));
                    self.resume_archive_work(key, input);
                    if let Some(mut removal) = overview {
                        removal.detached = removal.detached.filter(|id| !archive.restored.contains(id));
                        if result.is_err() && removal.removes_subtree && let Some(id) = removal.detached {
                            self.forget_parked_root(backend_id.thread(id));
                        }
                        let result = result.map_err(|error| format!("{thread_id}: {error}"));
                        self.finish_overview_removal(tui, app_server, backend_id, removal, result).await?;
                        return Ok(AppRunControl::Continue);
                    }
                    if let Err(error) = result {
                        self.threads.overview.refresh_thread_ids.insert(thread_id);
                        self.add_agents_overview_error(format!("Failed to archive thread {thread_id}: {error}"));
                    }
                    self.repaint_agents_overview();
                    if !self.reconnect.offline && (backend_id == app_server.backend_id() || archive.restored.contains(&thread_id)) {
                        self.refresh_changed_agents_overview_threads(app_server);
                    }
                }
            }
            AppEvent::DeleteCurrentThread => {
                return self.delete_current_thread(tui, app_server).await;
            }
            AppEvent::ForkCurrentSession { name } => {
                let from_locked_thread = self.chat_widget.is_external_writer_view();
                let source = if from_agents_overview {
                    "agents_overview_shortcut"
                } else if from_locked_thread {
                    "locked_thread_shortcut"
                } else {
                    "slash_command"
                };
                self.session_telemetry.counter(
                    "codex.thread.fork",
                    /*inc*/ 1,
                    &[("source", source)],
                );
                self.chat_widget
                    .add_plain_history_lines(vec!["/fork".magenta().into()]);
                if let Some(thread_id) = self.chat_widget.thread_id() {
                    if self.threads.pending_server_profiles.contains_key(&thread_id) {
                        self.chat_widget.add_error_message(
                            "Wait for permissions to update before forking.".into(),
                        );
                        return Ok(AppRunControl::Continue);
                    }
                    self.chat_widget.fork_in_progress = true;
                    // This handler awaits the fork outside the draw loop. Paint before waiting.
                    let screen_size = tui.prepare_draw_size()?;
                    self.handle_draw_pre_render(tui, screen_size)?;
                    self.chat_widget.pre_draw_tick();
                    self.render_chat_widget_frame(tui, screen_size)?;
                    self.refresh_in_memory_config_from_disk_best_effort("forking the thread")
                        .await;
                    let mut fork_config = self.config.clone();
                    fork_config.daybreak_enabled = self.chat_widget.daybreak_enabled;
                    fork_config.model_provider_id.clone_from(&self.chat_widget.config_ref().model_provider_id);
                    fork_config.model = Some(self.chat_widget.current_model().to_string());
                    fork_config.service_tier = self.chat_widget.configured_service_tier();
                    fork_config.model_reasoning_effort =
                        self.chat_widget.current_reasoning_effort();
                    let selected_profile = self.selected_server_profile(thread_id);
                    let cloud = app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud;
                    let settings = self.local_settings.clone();
                    let permissions = self.chat_widget.fork_parent_permissions().filter(|_| !from_locked_thread);
                    let fork = crate::boxed_future!(app_server.fork_thread_at(
                        &settings,
                        fork_config,
                        permissions.as_ref(),
                        thread_id,
                        /*last_turn_id*/ None,
                        /*before_turn_id*/ None,
                        ForkGoalContinuation::StartIfIdle,
                        selected_profile.as_ref(),
                    ));
                    let Some(fork) = cloud_switch_wait::wait_for_fork(self, tui, fork).await else {
                        self.chat_widget.fork_in_progress = false;
                        return Ok(AppRunControl::Continue);
                    };
                    match self.accept_primary_session(app_server, fork).await {
                        Ok(mut forked) => {
                            let retained_input = from_locked_thread
                                .then(|| self.chat_widget.capture_thread_input_state())
                                .flatten();
                            let name_error = if let Some(name) = name {
                                let rename = app_server.thread_set_name(forked.session.thread_id, name.clone());
                                // A failed rename still opens the child, so settle any pending paste.
                                let handoff = async { Ok::<_, std::convert::Infallible>(rename.await) };
                                let Some(Ok(result)) = cloud_switch_wait::wait_for_fork(self, tui, handoff).await else {
                                    self.chat_widget.fork_in_progress = false;
                                    return Ok(AppRunControl::Continue);
                                };
                                match result {
                                    Ok(()) => {
                                        forked.session.thread_name = Some(name);
                                        None
                                    }
                                    Err(err) => {
                                        Some(format!("Failed to name the forked session: {err}"))
                                    }
                                }
                            } else {
                                None
                            };
                            let draft = cloud.then(|| self.chat_widget.composer_draft_snapshot());
                            self.retain_thread_subscriptions();
                            // Keep input with the original even if its turn finishes during the fork.
                            match self
                                .replace_chat_widget_with_account(
                                    tui,
                                    forked,
                                    ThreadAttachPresentation::SessionLineage,
                                    /*initial_user_message*/ None,
                                    /*account*/ None,
                                    (!from_locked_thread).then_some(thread_id),
                                )
                                .await
                            {
                                Ok(()) => {
                                    if selected_profile.is_some() {
                                        self.adopt_inherited_server_selection();
                                    }
                                    // Keep local input without replacing the fork's running state.
                                    if let Some(draft) = draft {
                                        self.chat_widget.restore_cloud_switch_draft(draft);
                                    } else {
                                        self.chat_widget.restore_reconnected_input(retained_input, &[]);
                                    }
                                    if from_agents_overview && self.agents_overview.workspace.is_open() {
                                        self.focus_workspace_composer(tui);
                                        self.repaint_agents_overview();
                                    }
                                    if let Some(err) = name_error {
                                        self.chat_widget.add_error_message(err);
                                    }
                                    self.chat_widget.add_info_message(
                                        "Fork created. You can continue here.".to_string(),
                                        /*hint*/ None,
                                    );
                                }
                                Err(err) => {
                                    self.chat_widget.add_error_message(format!(
                                        "Failed to attach to forked app-server thread: {err}"
                                    ));
                                }
                            }
                        }
                        Err(err) => {
                            self.chat_widget.add_error_message(format!(
                                "Failed to fork current session through the app server: {err}"
                            ));
                        }
                    }
                    if from_locked_thread || from_agents_overview {
                        // Repeated fork shortcuts must not act on the resulting view.
                        self.finish_thread_input_drain(tui, ThreadTransition::DiscardTypeahead);
                    }
                } else {
                    self.chat_widget.add_error_message(
                        "A thread must contain at least one turn before it can be forked."
                            .to_string(),
                    );
                }

                self.chat_widget.fork_in_progress = false;
                if !from_agents_overview {
                    self.chat_widget.maybe_send_next_queued_input();
                }
                tui.frame_requester().schedule_frame();
            }
            AppEvent::RevertSessionForPromptEdit {
                thread_id,
                selected_cell,
                mut prompt,
            } => {
                if self.chat_widget.thread_id() != Some(thread_id) {
                    return Ok(AppRunControl::Continue);
                }
                if self.app_server_target.uses_remote_workspace()
                    && (!prompt.local_images.is_empty()
                        || prompt.text.trim_start().starts_with(['/', '!']))
                {
                    self.chat_widget.add_error_message(
                        "This remote prompt contains local image paths or command syntax that cannot be restored safely. Write a new message and reattach any images.".into(),
                    );
                    tui.frame_requester().schedule_frame();
                    return Ok(AppRunControl::Continue);
                }
                if self.threads.pending_server_profiles.contains_key(&thread_id) {
                    self.chat_widget.restore_user_message_to_composer(prompt);
                    self.chat_widget.add_error_message(
                        "Wait for permissions to update before editing this prompt.".into(),
                    );
                    self.finish_thread_input_drain(tui, ThreadTransition::DiscardTypeahead);
                    return Ok(AppRunControl::Continue);
                }
                let Some(index) = self.transcript_cells.iter().position(|cell| Arc::ptr_eq(cell, &selected_cell)) else {
                    self.restore_backtrack_prompt_after_revert_error(prompt, "the selected prompt is no longer visible");
                    self.finish_thread_input_drain(tui, ThreadTransition::DiscardTypeahead);
                    return Ok(AppRunControl::Continue);
                };
                let nth_user_message = crate::app_backtrack::user_count(&self.transcript_cells[..index]);
                let selection: Result<(String, Vec<Turn>)> = async {
                    let channel = self.threads.thread_event_channels.get(&thread_id)
                        .ok_or_else(|| color_eyre::eyre::eyre!("the selected thread is no longer available"))?;
                    let (loaded, latest_turn_id) = {
                        let store = channel.store.lock().await;
                        let loaded = crate::app_backtrack::loaded_prompt_boundaries(&store.turns);
                        (loaded, store.latest_turn_id.clone())
                    };
                    let anchor = loaded.iter().find(|(_, item)| item.is_some()).or_else(|| loaded.last());
                    let mut thread = app_server.thread_read(thread_id, /*include_turns*/ false).await?;
                    app_server.hydrate_initial_thread_history(
                        &mut thread,
                        /*turn_cursor*/ None,
                        /*item_cursor*/ None,
                        /*config*/ None,
                        /*local_settings*/ None,
                        anchor.map_or(
                            crate::app_server_session::HistoryHydrationScope::Complete,
                            |(turn_id, _)| crate::app_server_session::HistoryHydrationScope::ThroughTurn(turn_id),
                        ),
                    ).await?;
                    if thread.turns.last().map(|turn| &turn.id) != latest_turn_id.as_ref() {
                        color_eyre::eyre::bail!("thread history changed; reload the session before editing this prompt");
                    }
                    let before_turn_id = crate::app_backtrack::backtrack_revert_before_turn_id(
                        self.chat_widget.mention_projection(),
                        &mut thread.turns,
                        &loaded,
                        nth_user_message,
                        &mut prompt,
                    )?;
                    Ok((before_turn_id, thread.turns))
                }.await;
                let (before_turn_id, mut retained_turns) = match selection {
                    Ok(selection) => selection,
                    Err(err) => {
                        self.restore_backtrack_prompt_after_revert_error(prompt, err);
                        self.finish_thread_input_drain(tui, ThreadTransition::DiscardTypeahead);
                        return Ok(AppRunControl::Continue);
                    }
                };
                let reverted = match app_server.revert_thread(thread_id, before_turn_id).await {
                    Ok(reverted) => reverted,
                    Err(err) => {
                    // Validation and unsupported-method errors leave history unchanged. Other
                    // failures can arrive after the server has already committed the revert.
                    if matches!(&err, codex_app_server_client::TypedRequestError::Server { source, .. }
                        if matches!(source.code, -32602..=-32600)) {
                        self.restore_backtrack_prompt_after_revert_error(prompt, err);
                        self.finish_thread_input_drain(tui, ThreadTransition::DiscardTypeahead);
                        return Ok(AppRunControl::Continue);
                    }
                    self.chat_widget.restore_user_message_to_composer(prompt);
                    return Err(color_eyre::Report::new(err).wrap_err("prompt edit could not be confirmed; resume this session to reload its history"));
                    }
                };
                self.chat_widget.restore_user_message_to_composer(prompt.clone());
                // Stop on any post-mutation failure: accepting input against the old displayed
                // transcript would hide the fact that server history has already changed.
                tokio::time::timeout(Duration::from_secs(/*secs*/ 10), async {
                    while let Some(event) = app_server.next_event().await {
                        let is_reverted = event.backend_id == app_server.backend_id() && matches!(
                            &event.event,
                            AppServerEvent::ServerNotification(notification)
                                if matches!(notification.as_ref(), ServerNotification::ThreadReverted(notification)
                                    if notification.thread_id == thread_id.to_string())
                        );
                        self.handle_backend_event(app_server, event).await;
                        if is_reverted {
                            return Ok(());
                        }
                    }
                    Err(color_eyre::eyre::eyre!("app-server disconnected"))
                }).await
                    .wrap_err("history was reverted, but refreshing the session timed out; resume this session to reload it")??;
                app_server.refresh_reverted_history(thread_id, &reverted, &mut retained_turns).await
                    .wrap_err("history was reverted, but refreshing retained items failed; resume this session to reload it")?;
                // Preserve the widget and unrelated threads; only replace this replay store.
                self.chat_widget.restore_thread_input_state(
                    /*input_state*/ None,
                    crate::chatwidget::ThreadInputStateRestoreMode { preserve_in_flight_turn: false },
                );
                self.chat_widget.restore_user_message_to_composer(prompt);
                self.chat_widget.set_queue_autosend_suppressed(/*suppressed*/ true);
                self.abort_thread_event_listener(thread_id);
                if let Some(channel) = self.threads.thread_event_channels.get_mut(&thread_id) {
                    for event in channel.pending_events.drain(..) {
                        if let ThreadBufferedEvent::Notification(notification) = event {
                            self.thread_views.current_mut().chat_widget.handle_server_notification(*notification, Some(ReplayKind::ThreadSnapshot));
                        }
                    }
                }
                let mut session = self.threads.thread_event_channels.get(&thread_id)
                    .ok_or_else(|| color_eyre::eyre::eyre!("reverted thread is no longer available"))?
                    .store.lock().await.session.clone()
                    .ok_or_else(|| color_eyre::eyre::eyre!("reverted thread has no session"))?;
                session.rollout_path = reverted.thread.path.clone();
                self.threads.thread_event_channels.remove(&thread_id);
                self.thread_views.detach();
                self.recap.reset_for_new_thread(Instant::now());
                self.recap.seed_from_turns(&retained_turns, Instant::now());
                self.threads.retain_realtime_replay_state(
                    &mut self.thread_views.current_mut().chat_widget,
                    /*preserve_display*/ false,
                );
                self.threads.forget_realtime_replay_thread(thread_id);
                if let Some(pane) = self.threads.sidebars.get_mut(&Some(thread_id)) {
                    pane.clear_files();
                }
                self.chat_widget.reset_after_prompt_revert(reverted.thread.path, &retained_turns);
                self.ensure_thread_channel(thread_id).store.lock().await
                    .set_session(session, retained_turns);
                self.activate_thread_channel(thread_id).await;
                // Apply the trim after any transcript inserts produced by shutdown notifications.
                // The existing reset barrier keeps terminal input blocked until then.
                self.pending_thread_switch_resets += 1;
                self.app_event_tx.send(AppEvent::FinishPromptRevert {
                    thread_id, nth_user_message,
                });
            }
            AppEvent::ThreadReplayFinished(id) => {
                self.pending_thread_switch_resets -= 1;
                let finished_current_replay = self.pending_thread_switch_resets == 0
                    && self.current_displayed_thread_id() == Some(id);
                if finished_current_replay {
                    self.resume_visible_history(app_server, id);
                }
                // Keys typed against the old frame must not answer the newly revealed modal.
                self.startup_protected_input_boundary |=
                    finished_current_replay && self.chat_widget.has_active_modal();
                if finished_current_replay && let Some(before_replay) = self.before_replay.take()
                {
                    let replay_may_have_output = match self.threads.thread_event_channels.get(&id) {
                        Some(channel) => channel.store.lock().await.replay_may_have_output,
                        None => true,
                    };
                    self.transcript_view = before_replay;
                    let thread_view = self.thread_views.current_mut();
                    thread_view.transcript_view.restore_after_replay(
                        &thread_view.transcript_cells,
                        replay_may_have_output,
                        thread_view.chat_widget.active_cell_transcript_key(),
                    );
                    self.scrollback_has_older_history = app_server.has_older_history(id);
                    if self.transcript_view.history == TranscriptHistoryState::LoadingOlder
                        && app_server.pending_older_history_cursor(id).is_none()
                    {
                        self.transcript_view.history = if self.scrollback_has_older_history {
                            TranscriptHistoryState::Partial
                        } else {
                            TranscriptHistoryState::Complete
                        };
                    }
                    tui.frame_requester().schedule_frame();
                }
                if finished_current_replay && self.chooser_focus().is_some()
                {
                    self.refresh_sidebar_files(app_server, id).await;
                    tui.frame_requester().schedule_frame();
                }
            }
            AppEvent::FocusParentAfterAgentReplay { parent, agent } => {
                if self.pending_thread_switch_resets == 0 && self.displayed_docked_agent() == Some((parent, agent)) {
                    // Keep sidebar navigation futures out of the dispatcher's stack frame.
                    // The same poll frame also drives stack-sensitive /side transitions.
                    Box::pin(self.select_agent_thread(tui, app_server, parent)).await?;
                }
            }
            AppEvent::Exit(mode)
                if matches!(self.app_server_target, AppServerTarget::Embedded)
                    && (self.threads.overview.threads.iter().any(|(id, thread)| {
                        (mode == ExitMode::Immediate
                            || Some(*id) != self.current_displayed_thread_id()
                            || self.agents_overview_has_focus())
                            && matches!(thread.as_ref().map(|t| &t.status), Some(ThreadStatus::Active { .. }))
                    }) || self.running_side_thread_id().await.is_some()) =>
            {
                self.chat_widget.show_selection_view(SelectionViewParams {
                    title: Some("Quit and stop running sessions?".into()),
                    subtitle: Some("Quitting this TUI will stop its running sessions.".into()),
                    items: vec![
                        SelectionItem {
                            name: "Stay in Codex".into(),
                            dismiss_on_select: true,
                            ..Default::default()
                        },
                        SelectionItem {
                            name: "Stop sessions and quit".into(),
                            actions: vec![Box::new(move |tx| {
                                tx.send(AppEvent::ConfirmedEmbeddedExit(mode))
                            })],
                            dismiss_on_select: true,
                            ..Default::default()
                        },
                    ],
                    ..SelectionViewParams::confirmation()
                });
            }
            AppEvent::Exit(mode) | AppEvent::ConfirmedEmbeddedExit(mode) => {
                if matches!(mode, ExitMode::ShutdownFirst | ExitMode::ShutdownAfterInterrupt) {
                    self.show_shutdown_feedback(tui)?;
                }
                return Ok(self.handle_exit_mode(app_server, mode).await);
            }
            AppEvent::RunningTaskExit { action, thread_id } => match action {
                RunningTaskExitAction::RunInBackground => {
                    return Ok(self.handle_exit_mode(app_server, ExitMode::Immediate).await);
                }
                RunningTaskExitAction::CancelTask => {
                    if self.chat_widget.thread_id() == Some(thread_id)
                        && self.chat_widget.is_agent_turn_running()
                        && self.chat_widget.submit_op(AppCommand::interrupt())
                    {
                        self.chat_widget.pause_active_goal_for_interrupt();
                    } else if self.threads.side_threads.contains_key(&thread_id)
                        && let Err(error) = self
                            .try_submit_active_thread_op_via_app_server(
                                app_server,
                                thread_id,
                                &AppCommand::interrupt(),
                            )
                            .await
                    {
                        self.chat_widget
                            .add_error_message(format!("Failed to interrupt task: {error}"));
                    }
                }
                RunningTaskExitAction::Exit => {
                    if self.chat_widget.thread_id() == Some(thread_id)
                        && self.chat_widget.is_active_goal_turn_running()
                        && let Err(error) = app_server
                            .thread_goal_set(
                                thread_id,
                                /*objective*/ None,
                                Some(codex_app_server_protocol::ThreadGoalStatus::Paused),
                                /*token_budget*/ None,
                            )
                            .await
                    {
                        self.chat_widget
                            .add_error_message(format!("Failed to pause task goal: {error}"));
                        return Ok(AppRunControl::Continue);
                    }
                    let turn_id = self
                        .active_turn_id_for_thread(thread_id)
                        .await
                        .unwrap_or_default();
                    match app_server.turn_interrupt(thread_id, turn_id).await {
                        Ok(()) => {
                            self.app_event_tx
                                .send(AppEvent::Exit(ExitMode::ShutdownAfterInterrupt));
                        }
                        Err(error) => {
                            self.chat_widget
                                .add_error_message(format!("Failed to interrupt task: {error}"));
                        }
                    }
                }
            },
            AppEvent::Logout => match app_server.logout_account().await {
                Ok(()) => {
                    self.show_shutdown_feedback(tui)?;
                    return Ok(self
                        .handle_exit_mode(app_server, ExitMode::ShutdownFirst)
                        .await);
                }
                Err(err) => {
                    tracing::error!("failed to logout: {err}");
                    self.chat_widget
                        .add_error_message(format!("Logout failed: {err}"));
                }
            },
            AppEvent::CodexOp(mut op) => {
                if let AppCommand::OverrideTurnContext {
                    cwd,
                    approval_policy,
                    approvals_reviewer,
                    permission_profile,
                    active_permission_profile,
                    ..
                } = &op
                    && (cwd.is_some()
                        || approval_policy.is_some()
                        || approvals_reviewer.is_some()
                        || permission_profile.is_some()
                        || active_permission_profile.is_some())
                    && self.reject_pending_permission_change()
                {
                    return Ok(AppRunControl::Continue);
                }
                if self.active_thread_id() == self.chat_widget.thread_id() {
                    if matches!(&op, AppCommand::UserTurn { .. })
                        && self.chat_widget.defer_pending_turn_for_luna_reserve()
                    {
                        return Ok(AppRunControl::Continue);
                    }
                    self.chat_widget
                        .apply_reserve_fallback_to_pending_turn(&mut op);
                }
                let is_user_turn = matches!(&op, AppCommand::UserTurn { .. });
                let is_realtime_stop = matches!(&op, AppCommand::RealtimeConversationStop { .. });
                let voice_thread = op.realtime_thread_id();
                let realtime_speech_delivery_id = match &op {
                    AppCommand::RealtimeConversationSpeech { delivery_id, .. } => {
                        Some(*delivery_id)
                    }
                    _ => None,
                };
                if is_user_turn {
                    let screen_size = tui.prepare_draw_size()?;
                    self.handle_draw_pre_render(tui, screen_size)?;
                    if self.transcript_reflow.has_pending_reflow() {
                        self.transcript_reflow.schedule_immediate();
                        self.maybe_run_resize_reflow(tui, screen_size)?;
                    }
                    self.chat_widget.pre_draw_tick();
                    self.render_chat_widget_frame(tui, screen_size)?;
                }
                self.submission_widget(voice_thread).prepare_local_op_submission(&op);
                let result = if is_user_turn
                    && let Some(thread_id) = self.active_thread_id()
                    && let AppServerRequestHandle::Cloud(handle) = app_server.request_handle()
                {
                    let keys = self.keymap.chat.interrupt_turn.clone();
                    let submit_keys = self.keymap.composer.submit.clone();
                    let queue_keys = self.keymap.composer.queue.clone();
                    let thread = thread_id.to_string();
                    let cancel = async {
                        handle.wait_for_skill_download(&thread).await;
                        tui.input_stream().wait_for_cancel(
                            |key| keys.is_pressed(key) && handle.cancel_skill_download(&thread),
                            |key| submit_keys.is_pressed(key) || queue_keys.is_pressed(key),
                        ).await;
                    };
                    let mut submit = Box::pin(self.submit_active_thread_op(app_server, op));
                    tokio::select! {
                        result = &mut submit => result,
                        () = cancel => {
                            // Let the normal rejection handler restore the unsent draft first.
                            let result = submit.await;
                            if self.active_turn_id_for_thread(thread_id).await.is_some() {
                                Box::pin(self.submit_active_thread_op(app_server, AppCommand::Interrupt)).await?;
                            }
                            result
                        }
                    }
                } else {
                    Box::pin(self.submit_active_thread_op(app_server, op)).await
                };
                if let Err(err) = result {
                    let chat_widget = self.submission_widget(voice_thread);
                    if let Some(delivery_id) = realtime_speech_delivery_id {
                        chat_widget.restore_undelivered_realtime_speech(delivery_id);
                    }
                    if is_realtime_stop && chat_widget.thread_id() == voice_thread {
                        chat_widget.record_realtime_failure(
                            crate::chatwidget::RealtimeFailureCause::AppServerRequest,
                        );
                    }
                    if (voice_thread.is_none() || app_server.backend_id() == self.selected_backend_id())
                        && self.recover_transport_error(&err)
                    {
                        return Ok(AppRunControl::Continue);
                    }
                    let chat_widget = self.submission_widget(voice_thread);
                    let unsupported_permissions = err
                        .downcast_ref::<UnsupportedLegacyPermissionProfile>()
                        .is_some();
                    if unsupported_permissions {
                        chat_widget
                            .set_queue_autosend_suppressed(/*suppressed*/ true);
                    }
                    let handled = is_user_turn
                        && (matches!(
                            err.downcast_ref::<TypedRequestError>(),
                            Some(TypedRequestError::Server { method, .. })
                                if method == "turn/start"
                        ) || unsupported_permissions)
                        && chat_widget
                            .handle_turn_start_rejection(format!("Failed to start turn: {err:#}"));
                    if voice_thread.is_some() {
                        let message = format!("Voice conversation failed: {err:#}");
                        if is_realtime_stop {
                            if chat_widget.thread_id() == voice_thread {
                                chat_widget.on_realtime_stop_request_error(message);
                            }
                        } else {
                            chat_widget.on_realtime_error(
                                message,
                                crate::chatwidget::RealtimeFailureCause::AppServerRequest,
                            );
                        }
                        tracing::error!(error = ?err, "realtime conversation request failed");
                    } else if handled {
                        tracing::error!(error = ?err, "failed to start turn through app server");
                    } else {
                        return Err(err);
                    }
                }
            }
            AppEvent::RetrySafetyBufferedTurn {
                thread_id,
                turn_id,
                model,
                turn,
                prompt,
            } => {
                self.retry_safety_buffered_turn(
                    tui,
                    app_server,
                    super::safety_buffering::SafetyBufferedRetry {
                        thread_id,
                        turn_id,
                        model,
                        turn,
                        prompt,
                    },
                )
                .await;
            }
            AppEvent::ContinueSafetyRecourse {
                thread_id,
                turn_id,
                prompt,
            } => {
                super::safety_recourse::continue_with_rewrite(
                    self, tui, app_server, thread_id, turn_id, prompt,
                )
                .await;
            }
            AppEvent::SyncThreadGitBranch {
                thread_id,
                branch,
                cwd: _cwd,
            } => {
                if let Err(err) = app_server
                    .thread_metadata_update_branch(thread_id, branch)
                    .await
                {
                    tracing::warn!("failed to sync thread git branch from directive: {err}");
                }
            }
            AppEvent::SubmitThreadOp { thread_id, op } => {
                self.submit_thread_op(app_server, thread_id, op).await?;
            }
            AppEvent::ThreadHistoryEntryResponse { thread_id, event } => {
                self.enqueue_thread_history_entry_response(thread_id, event)
                    .await?;
            }
            AppEvent::OpenDiff { thread_id, cwd } => {
                if thread_id == self.chat_widget.thread_id() && &cwd == self.chat_widget.session_cwd() {
                    Box::pin(self.open_diff(tui, app_server, thread_id, cwd)).await?;
                }
            }
            AppEvent::SidebarDiffLoaded { request, text } => {
                self.finish_sidebar_diff(tui, app_server.backend_id(), request, text).await;
            }
            AppEvent::PetDisabled => {
                self.handle_pet_disabled(tui).await;
            }
            AppEvent::PetSelectionLoaded {
                request_id,
                pet_id,
                result,
            } => {
                return self
                    .handle_pet_selection_loaded(tui, request_id, pet_id, result)
                    .await;
            }
            AppEvent::McpLoginStarted { request_id, result } => {
                if let Some(pending) = self
                    .pending_mcp_login_start
                    .take_if(|pending| pending.request_id == request_id)
                {
                    match result {
                        Ok(response) => {
                            // Replace this target's old attempt, not another environment's
                            // login to a server with the same name.
                            if let Some(login_id) = response.login_id.as_ref() {
                                let target = (pending.name.clone(), pending.environment_id);
                                self.active_mcp_login_ids.retain(|_, current| current != &target);
                                self.active_mcp_login_ids
                                    .insert(login_id.clone(), target);
                            }
                            let completed = pending.completions.iter().any(|completion| {
                                completion.login_id == response.login_id
                                    && completion.name == pending.name
                            });
                            if !completed {
                                self.open_url_in_browser(response.authorization_url);
                            }
                        }
                        Err(error) => {
                            self.enqueue_thread_notification(
                                pending.thread_id,
                                ServerNotification::McpServerOauthLoginCompleted(
                                    codex_app_server_protocol::McpServerOauthLoginCompletedNotification {
                                        name: pending.name,
                                        thread_id: Some(pending.thread_id.to_string()),
                                        login_id: None,
                                        success: false,
                                        error: Some(error),
                                    },
                                ),
                            ).await?;
                        }
                    }
                    // A rejected start leaves the old attempt current. A successful replacement
                    // has changed its ID, so the old cancellation is discarded here.
                    for completion in pending.completions {
                        if let Some(login_id) = &completion.login_id
                            && self.active_mcp_login_ids.remove(login_id).is_none()
                        {
                            continue;
                        }
                        if let Some(thread_id) = completion.thread_id.as_deref()
                            .and_then(|id| ThreadId::from_string(id).ok())
                        {
                            self.enqueue_thread_notification(
                                thread_id,
                                ServerNotification::McpServerOauthLoginCompleted(completion),
                            ).await?;
                        }
                    }
                }
            }
            AppEvent::StartFileSearch(query) => {
                app_server.task_search.cancel();
                self.file_search.on_user_query(query.clone());
                if let Some(thread_id) = self.active_thread_id()
                    && self.chat_widget.task_mentions_enabled()
                    && self.config.features.enabled(Feature::MentionsV2)
                {
                    let cwd = self
                        .thread_cwd(thread_id)
                        .await
                        .map(|cwd| cwd.to_path_buf())
                        .or_else(|| {
                            app_server
                                .remote_cwd_override()
                                .map(std::path::Path::to_path_buf)
                        })
                        .unwrap_or_else(|| self.config.cwd.to_path_buf());
                    // Only a local TUI can read selected Cloud references. Never offer
                    // local transcripts to hosted agents or to other app servers.
                    let mut sources = vec![app_server.request_handle()];
                    if app_server.thread_params_mode() == crate::ThreadParamsMode::Embedded
                        && self.chat_widget.can_mention_cloud_from_local()
                        && let Some(owner) = self.backend_registry.connected_cloud_owner()
                        && let Some(handle) = self.backend_registry.request_handle(owner)
                    {
                        sources.push(handle);
                    }
                    app_server.task_search.spawn(
                        sources,
                        Arc::downgrade(&self.backend_registry.cloud_task_epoch),
                        query,
                        thread_id,
                        cwd,
                        self.chat_widget.event_sender().clone(),
                    );
                }
            }
            AppEvent::ApplyBackendBannerFallback { thread_id } => {
                if self.active_thread_id() == Some(thread_id)
                    && self.chat_widget.thread_id() == Some(thread_id)
                {
                    self.apply_backend_banner_fallback(app_server).await;
                    if !self.rate_limit_refresh_state.has_pending_recovery() {
                        self.chat_widget.finish_rate_limit_recovery();
                    }
                    self.refresh_rate_limits(app_server, RateLimitRefreshOrigin::Periodic);
                }
            }
            AppEvent::OpenThreadGoalMenu { thread_id } => {
                self.open_thread_goal_menu(app_server, thread_id).await;
            }
            AppEvent::OpenThreadGoalEditor { thread_id } => {
                self.open_thread_goal_editor(app_server, thread_id).await;
            }
            AppEvent::SetThreadGoalDraft {
                thread_id,
                draft,
                mode,
            } => {
                self.set_thread_goal_draft(app_server, thread_id, draft, mode)
                    .await;
            }
            AppEvent::SetThreadGoalStatus { thread_id, status } => {
                self.set_thread_goal_status(app_server, thread_id, status)
                    .await;
            }
            AppEvent::ClearThreadGoal { thread_id } => {
                self.clear_thread_goal(app_server, thread_id).await;
            }
            AppEvent::RateLimitsLoaded {
                request_id,
                origin,
                hard_stop_generation,
                source,
                result,
            } => {
                let target_matches = self.rate_limit_source().as_ref() == Some(&source);
                // An explicit lack of usage support is authoritative, subject to the same
                // ordering and thread checks as a successful spend read.
                let authoritative = matches!(
                    &result,
                    Ok(_) | Err(RateLimitReadError::UsageUnavailable)
                );
                let apply = match self.rate_limit_refresh_state.finish(
                    request_id,
                    hard_stop_generation,
                    self.rate_limit_hard_stop_generation,
                    if target_matches && authoritative {
                        RateLimitReadStatus::Succeeded
                    } else {
                        RateLimitReadStatus::Failed
                    },
                ) {
                    RateLimitRefreshOutcome::Apply => true,
                    RateLimitRefreshOutcome::Ignore => false,
                    RateLimitRefreshOutcome::RefreshRecovery => {
                        // Start in this account's event turn; a queued refresh could cross an account change.
                        self.refresh_rate_limits(app_server, RateLimitRefreshOrigin::Recovery);
                        false
                    }
                };
                let accepted = apply && result.is_ok();
                match result {
                Ok(response) => {
                    let rate_limit_reset_credits = response.rate_limit_reset_credits.clone();
                    let snapshots = match source {
                        RateLimitSource::Provider { .. } if accepted => {
                            self.chat_widget.on_provider_usage_read(&response.rate_limits);
                            Vec::new()
                        }
                        RateLimitSource::Account if accepted => {
                            self.chat_widget.apply_usage_notice_read(request_id);
                            self.chat_widget.update_backend_banner(&response);
                            self.apply_backend_banner_fallback(app_server).await;
                            let snapshots = app_server_rate_limit_snapshots(response);
                            // The account can outlive the popup or chat that requested this read.
                            for snapshot in &snapshots {
                                self.chat_widget.observe_quota_plan(snapshot);
                            }
                            snapshots
                        }
                        RateLimitSource::Account | RateLimitSource::Provider { .. } => Vec::new(),
                    };
                    match origin {
                        RateLimitRefreshOrigin::Recovery | RateLimitRefreshOrigin::Periodic => {
                            for snapshot in snapshots {
                                self.chat_widget.on_rate_limit_snapshot(Some(snapshot));
                            }
                        }
                        RateLimitRefreshOrigin::StartupPrefetch {
                            reset_hint_request_id,
                        } => {
                            if self.chat_widget.finish_rate_limit_reset_hint_refresh(
                                reset_hint_request_id,
                                snapshots,
                                rate_limit_reset_credits.ok_or_else(|| {
                                    "account/rateLimits/read response did not include rateLimitResetCredits"
                                        .to_string()
                                }),
                            ) {
                                self.insert_pending_usage_output_if_ready(tui);
                            }
                            tui.frame_requester().schedule_frame();
                        }
                        RateLimitRefreshOrigin::ResetConsume { request_id } => {
                            self.chat_widget.finish_post_consume_reset_credits_refresh(
                                request_id,
                                snapshots,
                                rate_limit_reset_credits.ok_or_else(|| {
                                    "account/rateLimits/read response did not include rateLimitResetCredits"
                                        .to_string()
                                }),
                            );
                            tui.frame_requester().schedule_frame();
                        }
                        RateLimitRefreshOrigin::StatusCommand { request_id } => {
                            self.chat_widget.finish_status_rate_limit_refresh(request_id, snapshots);
                        }
                        RateLimitRefreshOrigin::UsageMenu { request_id } => {
                            self.chat_widget.finish_usage_menu_rate_limit_refresh(
                                request_id,
                                snapshots,
                                rate_limit_reset_credits.ok_or_else(|| {
                                    "account/rateLimits/read response did not include rateLimitResetCredits"
                                    .to_string()
                                }),
                            );
                        }
                        RateLimitRefreshOrigin::ResetPicker { request_id } => {
                            self.chat_widget.finish_rate_limit_reset_credits_refresh(
                                request_id,
                                snapshots,
                                rate_limit_reset_credits.ok_or_else(|| {
                                    "account/rateLimits/read response did not include rateLimitResetCredits"
                                        .to_string()
                                }),
                            );
                        }
                    }
                }
                Err(RateLimitReadError::UsageUnavailable) => {
                    if apply && let RateLimitSource::Provider { thread_id, .. } = source {
                        self.chat_widget.provider_usage_unavailable_for = Some(thread_id);
                    }
                    if let RateLimitRefreshOrigin::StatusCommand { request_id } = origin {
                        self.chat_widget.finish_status_rate_limit_refresh(request_id, Vec::new());
                    }
                }
                Err(RateLimitReadError::Failed(err)) => {
                    // A failed read is not authoritative recovery. Keep the last valid banner.
                    tracing::warn!("account/rateLimits/read failed during TUI refresh: {err}");
                    match origin {
                        RateLimitRefreshOrigin::Recovery | RateLimitRefreshOrigin::Periodic => {
                            // Re-evaluate snapshot age even when the backend cannot refresh it.
                            // This updates display freshness without authorizing model recovery.
                            self.chat_widget.refresh_status_surfaces();
                        },
                        RateLimitRefreshOrigin::StartupPrefetch {
                            reset_hint_request_id,
                        } => {
                            self.chat_widget.finish_rate_limit_reset_hint_refresh(
                                reset_hint_request_id,
                                Vec::new(),
                                Err(err),
                            );
                        }
                        RateLimitRefreshOrigin::ResetConsume { request_id } => {
                            self.chat_widget.finish_post_consume_reset_credits_refresh(
                                request_id,
                                Vec::new(),
                                Err(err),
                            );
                        }
                        RateLimitRefreshOrigin::StatusCommand { request_id } => {
                            self.chat_widget.finish_status_rate_limit_refresh(request_id, Vec::new());
                        }
                        RateLimitRefreshOrigin::UsageMenu { request_id } => {
                            self.chat_widget.finish_usage_menu_rate_limit_refresh(
                                request_id,
                                Vec::new(),
                                Err(err),
                            );
                        }
                        RateLimitRefreshOrigin::ResetPicker { request_id } => {
                            self.chat_widget.finish_rate_limit_reset_credits_refresh(
                                request_id,
                                Vec::new(),
                                Err(err),
                            );
                        }
                    }
                }
                }
                if (accepted || matches!(
                    origin,
                    RateLimitRefreshOrigin::Recovery | RateLimitRefreshOrigin::ResetConsume { .. }
                )) && !self.rate_limit_refresh_state.has_pending_recovery()
                {
                    self.chat_widget.finish_rate_limit_recovery();
                }
            },
            AppEvent::UpdateReasoningEffort(effort) => {
                self.on_update_reasoning_effort(effort.clone());
                self.sync_active_thread_reasoning_setting(app_server, effort)
                    .await;
            }
            AppEvent::UpdateLunaReserveReasoning { thread_id, effort } => {
                self.update_luna_reserve_reasoning(app_server, thread_id, effort)
                    .await;
            }
            AppEvent::UpdateModel(model) => {
                if self
                    .active_thread_model_setting_update_params(model.clone())
                    .is_some_and(|params| params.permissions.is_some())
                    && self.reject_pending_permission_change()
                {
                    return Ok(AppRunControl::Continue);
                }
                let model_changed = self.chat_widget.current_model() != model
                    || self.chat_widget.current_collaboration_mode().model() != model;
                if model_changed {
                    self.chat_widget.set_model(&model);
                    self.sync_active_thread_model_setting(app_server, model, /*effort*/ None)
                        .await;
                    self.sync_active_thread_service_tier_to_cached_session()
                        .await;
                }
            }
            AppEvent::ApplyModelSelection { model, effort } => {
                if app_server.thread_params_mode().settings_owner()
                    == ThreadSettingsOwner::Server
                {
                    self.select_session_model(
                        app_server,
                        model,
                        effort,
                        /*service_tier*/ None,
                        ModelSelectionScope::CloudDefault,
                    )
                    .await;
                } else {
                    self.apply_default_model_selection(app_server, model, effort)
                        .await;
                }
            }
            AppEvent::VoiceControl { thread_id, control } => {
                if thread_id == self.chat_widget.thread_id() || self.voice_owner_thread_id().is_some() {
                    crate::boxed_future!(self.control_voice(control)).await;
                }
            }
            AppEvent::RealtimeCallCreated { thread_id, attempt_id, result } => {
                if let Some(owner) = self.voice_widget_for_thread(thread_id)
                    && owner.is_starting_realtime_attempt(thread_id, attempt_id)
                {
                    let result = match result {
                        Ok(call)
                            if app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud =>
                        {
                            // ICE must start before Cloud can join the existing media call.
                            owner.accept_realtime_call(
                                call.answer_sdp,
                                /*bootstrap*/ None,
                            );
                            let registration = owner.begin_cloud_realtime_attachment();
                            let mut server = app_server.request_view();
                            self.dispatch_cloud_voice_request(async move {
                                let start = server.thread_realtime_start(
                                    thread_id, call.call_id, call.voice_session_id,
                                    /*is_live_ga*/ false,
                                );
                                let result = futures::future::Abortable::new(start, registration)
                                    .await
                                    .ok()?;
                                Some(AppEvent::CloudRealtimeAttached { thread_id, attempt_id, result })
                            })
                            .await;
                            Ok(())
                        }
                        Ok(call) => {
                            let is_live_ga = call.live_call.is_some();
                            owner.accept_realtime_call(
                                call.answer_sdp,
                                call.live_call.map(|live_call| live_call.bootstrap),
                            );
                            app_server
                                .thread_realtime_start(
                                    thread_id, call.call_id, call.voice_session_id,
                                    is_live_ga,
                                )
                                .await
                        }
                        Err(error) => Err(error),
                    };
                    self.threads.overview.voice_stop.take_if(|id| *id == thread_id);
                    self.handle_realtime_start_result(thread_id, result);
                }
            }
            AppEvent::StopRealtimeConversation { thread_id } => {
                match tokio::time::timeout(
                    SHUTDOWN_FIRST_EXIT_TIMEOUT,
                    app_server.thread_realtime_stop(thread_id),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!(
                        %thread_id,
                        %error,
                        "failed to stop voice conversation after switching threads"
                    ),
                    Err(_) => tracing::warn!(
                        %thread_id,
                        "timed out stopping voice conversation after switching threads"
                    ),
                }
            }
            AppEvent::ModelsLoaded { request_id, result }
            | AppEvent::ApiKeyCompatModelsLoaded { request_id, result } => {
                let result = match app_server.request_handle() {
                    AppServerRequestHandle::Cloud(handle) if !handle.model_catalog_is_current() => {
                        Err("Cloud model catalog account changed.".into())
                    }
                    _ => result,
                };
                self.chat_widget.on_models_loaded(request_id, result);
                if !self.chat_widget.daybreak_refresh_pending
                    && let Some((fork_id, prompt)) = self.chat_widget.pending_safety_rewrite.take()
                    && self.active_thread_id() == Some(fork_id)
                {
                    super::safety_recourse::submit_rewrite(self, app_server, fork_id, prompt).await;
                }
                let catalog = self.chat_widget.model_catalog();
                if !Arc::ptr_eq(&self.model_catalog, &catalog) {
                    self.model_catalog = catalog;
                    self.sync_active_thread_service_tier_to_cached_session().await;
                }
            }
            AppEvent::ApplyAdvancedReasoning { model, effort } => {
                self.request_follow_transcript();
                if app_server.thread_params_mode().settings_owner()
                    == ThreadSettingsOwner::Server
                {
                    self.select_session_model(
                        app_server,
                        model,
                        Some(effort),
                        /*service_tier*/ None,
                        ModelSelectionScope::CloudDefault,
                    )
                    .await;
                    if let Some(model) = sparkle_model.as_ref() {
                        self.chat_widget
                            .on_sparkle_model_selected_from_picker(model);
                    }
                    return Ok(AppRunControl::Continue);
                }
                if self
                    .active_thread_model_setting_update_params(model.clone())
                    .is_some_and(|params| params.permissions.is_some())
                    && self.reject_pending_permission_change()
                {
                    return Ok(AppRunControl::Continue);
                }
                let model_changed = self.chat_widget.current_model() != model
                    || self.chat_widget.current_collaboration_mode().model() != model;
                let default_effort =
                    self.on_apply_advanced_reasoning(model.as_str(), effort.clone());
                if model_changed {
                    self.sync_active_thread_model_setting(
                        app_server,
                        model.clone(),
                        Some(effort.clone()),
                    )
                    .await;
                } else if let Some(mut params) =
                    self.active_thread_reasoning_setting_update_params(Some(effort.clone()))
                {
                    params.collaboration_mode =
                        Some(self.chat_widget.effective_collaboration_mode());
                    self.send_thread_settings_update(app_server, params).await;
                }
                self.sync_active_thread_service_tier_to_cached_session()
                    .await;

                if let Some(default_effort) = default_effort.as_ref()
                    && let Err(err) = self.persist_model_defaults(
                        app_server.request_handle(),
                        crate::config_update::build_model_selection_edits(
                            model.as_str(),
                            Some(default_effort),
                        ),
                        "default model and reasoning effort",
                    )
                    .await
                {
                    let error = format_config_error(&err);
                    tracing::error!(error = %error, "failed to persist conversation model");
                    self.chat_widget
                        .add_error_message(format!("Failed to save default model: {error}"));
                } else {
                    self.chat_widget.add_info_message(
                        format!("Model changed to {model} {effort} for this conversation"),
                        /*hint*/ None,
                    );
                }
            }
            AppEvent::OpenPlanReasoningScopePrompt { model, effort } => {
                if app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud {
                    self.select_session_model(
                        app_server,
                        model,
                        effort,
                        /*service_tier*/ None,
                        ModelSelectionScope::CloudDefault,
                    )
                    .await;
                } else {
                    self.chat_widget
                        .open_plan_reasoning_scope_prompt(model, effort);
                }
            }
            AppEvent::ApplyPermissionShortcut { thread_id, selection } => {
                self.apply_permission_shortcut(app_server, thread_id, selection).await;
            }
            AppEvent::OpenFeedback => {
                let share = self.feedback_share_target(app_server).await;
                self.chat_widget.open_feedback(app_server.thread_params_mode(), share);
            }
            AppEvent::FeedbackSubmitted {
                origin_thread_id,
                category,
                include_logs,
                result,
            } => {
                self.handle_feedback_submitted(origin_thread_id, category, include_logs, result)
                    .await;
            }
            AppEvent::LaunchExternalEditor => {
                if self.chat_widget.external_editor_state() == ExternalEditorState::Active {
                    self.launch_external_editor(tui).await;
                }
            }
            AppEvent::RefreshWindowsSandbox { thread_id } => {
                #[cfg(any(target_os = "windows", test))]
                self.refresh_windows_sandbox_for_thread(app_server, thread_id).await;
                #[cfg(not(any(target_os = "windows", test)))]
                let _ = thread_id;
            }
            AppEvent::BeginWindowsSandboxElevatedSetup {
                preset,
                profile_selection,
            } => {
                #[cfg(target_os = "windows")]
                self.begin_windows_sandbox_setup(
                    app_server,
                    preset,
                    profile_selection,
                    WindowsSandboxEnableMode::Elevated,
                )
                .await;
                #[cfg(not(target_os = "windows"))]
                let _ = (preset, profile_selection);
            }
            AppEvent::BeginWindowsSandboxLegacySetup {
                preset,
                profile_selection,
            } => {
                #[cfg(target_os = "windows")]
                self.begin_windows_sandbox_setup(
                    app_server,
                    preset,
                    profile_selection,
                    WindowsSandboxEnableMode::Legacy,
                )
                .await;
                #[cfg(not(target_os = "windows"))]
                let _ = (preset, profile_selection);
            }
            AppEvent::EnableWindowsSandboxForAgentMode {
                preset,
                mode,
                profile_selection,
            } => {
                #[cfg(any(target_os = "windows", test))]
                {
                    self.windows_sandbox.pending_setup = None;
                }
                #[cfg(target_os = "windows")]
                {
                    self.chat_widget.clear_windows_sandbox_setup_status();
                    if let Some(started_at) = self.windows_sandbox.setup_started_at.take()
                        && mode == WindowsSandboxEnableMode::Elevated
                    {
                        self.session_telemetry.record_duration(
                            "codex.windows_sandbox.elevated_setup_duration_ms",
                            started_at.elapsed(),
                            &[("result", "success")],
                        );
                    }
                    let selected_mode = match mode {
                        WindowsSandboxEnableMode::Elevated => WindowsSandboxSetupMode::Elevated,
                        WindowsSandboxEnableMode::Legacy => WindowsSandboxSetupMode::Unelevated,
                    };
                    let elevated_enabled = selected_mode == WindowsSandboxSetupMode::Elevated;
                    if self
                        .verify_windows_sandbox_mode_after_setup(app_server, selected_mode)
                        .await
                    {
                            self.chat_widget.windows_sandbox_elevated_setup_complete =
                                elevated_enabled;
                            if let Some(selection) = profile_selection {
                                let inline = self.chat_widget.complete_inline_permission_profile_selection();
                                self.select_permission_profile(app_server, selection).await;
                                if inline {
                                    self.chat_widget.event_sender().send(AppEvent::SettingsSelectionClosed);
                                }
                            } else {
                                self.chat_widget.event_sender().send(AppEvent::CodexOp(
                                    AppCommand::override_turn_context(
                                        /*cwd*/ None,
                                        Some(AskForApproval::from(preset.approval)),
                                        Some(self.config.approvals_reviewer),
                                        Some(preset.permission_profile.clone()),
                                        Some(preset.active_permission_profile.clone()),
                                        /*model*/ None,
                                        /*effort*/ None,
                                        /*summary*/ None,
                                        /*service_tier*/ None,
                                        /*collaboration_mode*/ None,
                                    ),
                                ));
                                self.chat_widget.event_sender().send(AppEvent::UpdateAskForApprovalPolicy(
                                    AskForApproval::from(preset.approval),
                                ));
                                self.chat_widget.event_sender()
                                    .send(AppEvent::UpdateActivePermissionProfile(
                                        preset.active_permission_profile.clone(),
                                    ));
                            }
                                self.chat_widget.add_plain_history_lines(vec![
                                    Line::from(vec!["• ".dim(), "Sandbox ready".into()]),
                                    Line::from(vec![
                                        "  ".into(),
                                        "Codex can now safely edit files and execute commands in your computer"
                                            .dark_gray(),
                                    ]),
                                ]);
                    } else if self
                        .chat_widget
                        .recover_inline_permission_profile_selection()
                    {
                        self.chat_widget.event_sender().send(AppEvent::SettingsSelectionClosed);
                    } else {
                        self.chat_widget
                            .retain_input_after_failed_permission_selection();
                    }
                }
                #[cfg(not(target_os = "windows"))]
                {
                    let _ = (preset, mode, profile_selection);
                }
            }
            AppEvent::PersistModelSelection { model, effort } => {
                self.persist_default_model_selection(app_server.request_handle(), model, effort)
                    .await;
            }
            AppEvent::PersistDaybreakSelection { thread_id, enabled } => {
                Box::pin(self.persist_daybreak_selection(app_server, thread_id, enabled)).await;
            }
            AppEvent::SwitchToDaybreakModel { thread_id, model } => {
                Box::pin(self.switch_to_daybreak_model(app_server, thread_id, model)).await;
            }
            AppEvent::DisableUnavailableDaybreak { thread_id, model } => {
                if self.chat_widget.current_model() == model
                    && self.chat_widget.should_disable_daybreak(&model)
                    && Box::pin(self.set_thread_daybreak(app_server, thread_id, /*enabled*/ false)).await
                {
                    self.chat_widget.add_info_message(
                        format!("Daybreak has been turned off for new turns because it is not available for {model} with your current account and server. Prior cybersecurity context in this thread may cause a refusal. You can switch back to a model where you have Daybreak access and use /daybreak to re-enable it."),
                        /*hint*/ None,
                    );
                }
            }
            AppEvent::SelectSessionModel { model, effort, service_tier } => {
                self.request_follow_transcript();
                self.select_session_model(
                    app_server,
                    model,
                    effort,
                    service_tier,
                    ModelSelectionScope::Session,
                )
                .await;
            }
            AppEvent::SaveQuickDial { slot, dial } => {
                self.request_follow_transcript();
                self.save_quick_dial(slot, dial).await;
            }
            AppEvent::OpenRealtimeSettings => {
                if crate::boxed_future!(self.ensure_voice_account()).await {
                    self.chat_widget.open_realtime_settings();
                }
            }
            AppEvent::PersistRealtimeDevice { kind, name } => {
                self.persist_realtime_device(kind, name).await;
            }
            AppEvent::PersistRealtimeInputChannel { channel } => {
                self.persist_realtime_input_channel(channel).await;
            }
            AppEvent::PersistServiceTierSelection { service_tier } => {
                self.refresh_status_line();
                self.config.service_tier = service_tier.clone();
                self.sync_active_thread_service_tier_to_cached_session()
                    .await;
                let edits = crate::config_update::build_service_tier_selection_edits(
                    service_tier.as_deref(),
                );
                match self.persist_model_defaults(app_server.request_handle(), edits, "default service tier")
                    .await
                {
                    Ok(_) => {
                        let message = if let Some(service_tier) = service_tier {
                            format!("Service tier set to {service_tier}")
                        } else {
                            "Service tier cleared".to_string()
                        };
                        self.chat_widget.add_info_message(message, /*hint*/ None);
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "failed to persist service tier selection");
                        let error = format_config_error(&err);
                        self.chat_widget.add_error_message(format!(
                            "Failed to save default service tier: {error}\n\
                             You can continue this task. To save the default, resolve the error above, then switch to a different tier and back to the desired tier."
                        ));
                    }
                }
            }
            AppEvent::UpdateAskForApprovalPolicy(policy) => {
                if self.reject_pending_permission_change() {
                    return Ok(AppRunControl::Continue);
                }
                let mut config = self.config.clone();
                if !self.try_set_approval_policy_on_config(
                    &mut config,
                    policy,
                    "Failed to set approval policy",
                    "failed to set approval policy on app config",
                ) {
                    return Ok(AppRunControl::Continue);
                }
                self.config = config;
                let approval_policy =
                    AskForApproval::from(self.config.permissions.approval_policy.value());
                self.runtime_approval_policy_override =
                    Some(RuntimeApprovalPolicyOverride::Explicit(approval_policy));
                self.chat_widget.set_approval_policy(approval_policy);
                self.sync_active_thread_permission_settings_to_cached_session()
                    .await;
            }
            AppEvent::UpdateActivePermissionProfile(active_permission_profile) => {
                if self.reject_pending_permission_change() {
                    return Ok(AppRunControl::Continue);
                }
                let mut config = self.config.clone();
                let Some(permission_profile) = self
                    .try_set_builtin_active_permission_profile_on_config(
                        &mut config,
                        active_permission_profile.clone(),
                        "Failed to set permission profile",
                        "failed to set active permission profile on app config",
                    )
                else {
                    return Ok(AppRunControl::Continue);
                };
                let permission_profile_for_chat = permission_profile.clone();

                self.config = config;
                if let Err(err) = self
                    .chat_widget
                    .set_permission_profile_from_session_snapshot(
                        PermissionProfileSnapshot::active(
                            permission_profile_for_chat,
                            active_permission_profile.clone(),
                        ),
                    )
                {
                    tracing::warn!(%err, "failed to set permission profile on chat config");
                    self.chat_widget
                        .add_error_message(format!("Failed to set permission profile: {err}"));
                    return Ok(AppRunControl::Continue);
                }
                self.remember_selected_profile(&active_permission_profile);
                self.sync_active_thread_permission_settings_to_cached_session()
                    .await;
                self.chat_widget.submit_initial_user_message_if_pending();
            }
            AppEvent::SelectPermissionProfile(selection) => {
                let inline_selection = self
                    .chat_widget
                    .complete_inline_permission_profile_selection();
                self.select_permission_profile(app_server, selection).await;
                if inline_selection {
                    self.chat_widget.event_sender().send(AppEvent::SettingsSelectionClosed);
                }
            }
            AppEvent::UpdateApprovalsReviewer(policy) => {
                if self.reject_pending_permission_change() {
                    return Ok(AppRunControl::Continue);
                }
                self.runtime_approvals_reviewer_override = Some(policy);
                self.config.approvals_reviewer = policy;
                self.chat_widget.set_approvals_reviewer(policy);
                self.sync_active_thread_permission_settings_to_cached_session()
                    .await;
                if let Err(err) = crate::config_update::write_config_batch(
                    app_server.request_handle(),
                    vec![crate::config_update::replace_config_value(
                        "approvals_reviewer",
                        serde_json::json!(policy.to_string()),
                    )],
                )
                .await
                {
                    tracing::error!(
                        error = %err,
                        "failed to persist approvals reviewer update"
                    );
                    self.chat_widget.add_error_message(format!(
                        "Failed to save approvals reviewer: {}",
                        format_config_error(&err)
                    ));
                }
            }
            AppEvent::EnableFeatureForNewThreads(feature) => {
                self.enable_feature_for_new_threads(tui, app_server, feature)
                    .await;
            }
            AppEvent::UpdateFeatureFlags { updates } => {
                self.update_feature_flags(app_server, updates).await;
            }
            AppEvent::UpdateMemorySettings {
                use_memories,
                generate_memories,
            } => {
                self.update_memory_settings_with_app_server(
                    app_server,
                    use_memories,
                    generate_memories,
                )
                .await;
            }
            AppEvent::ResetMemories => {
                self.reset_memories_with_app_server(app_server).await;
            }
            AppEvent::UpdatePlanModeReasoningEffort(effort) => {
                self.on_update_plan_mode_reasoning_effort(effort);
                self.sync_active_thread_plan_mode_reasoning_setting(app_server)
                    .await;
            }
            AppEvent::PersistRateLimitSwitchPromptHidden => {
                self.local_settings.notices.hide_rate_limit_model_nudge = Some(true);
                if let Err(err) = ConfigEditsBuilder::for_config_path(self.local_settings.user_config_path.as_path())
                    .set_hide_rate_limit_model_nudge(/*acknowledged*/ true)
                    .apply()
                    .await
                {
                    tracing::error!(
                        error = %err,
                        "failed to persist rate limit switch prompt preference"
                    );
                    self.chat_widget.add_error_message(format!(
                        "Failed to save rate limit reminder preference: {err}"
                    ));
                }
            }
            AppEvent::PersistPlanModeReasoningEffort(effort) => {
                self.request_follow_transcript();
                let key_path = "plan_mode_reasoning_effort";
                let edit = if let Some(effort) = &effort {
                    crate::config_update::replace_config_value(
                        key_path,
                        serde_json::json!(effort.to_string()),
                    )
                } else {
                    crate::config_update::clear_config_value(key_path)
                };
                match self.persist_model_defaults(
                    app_server.request_handle(),
                    vec![edit],
                    "Plan mode reasoning effort",
                ).await {
                    Ok(DefaultSave::Saved) => self.config.plan_mode_reasoning_effort = effort,
                    Ok(DefaultSave::SessionOnly) => self.chat_widget.add_info_message(
                        "Plan mode reasoning changed for this session only".to_string(),
                        /*hint*/ None,
                    ),
                    Err(err) => {
                        tracing::error!(error = %err, "failed to persist plan mode reasoning effort");
                        self.chat_widget.add_error_message(format!(
                            "Failed to save Plan mode reasoning effort: {err}"
                        ));
                    }
                }
            }
            AppEvent::PersistModelMigrationPromptAcknowledged {
                from_model,
                to_model,
            } => {
                if let Err(err) = ConfigEditsBuilder::for_config_path(self.local_settings.user_config_path.as_path())
                    .record_model_migration_seen(from_model.as_str(), to_model.as_str())
                    .apply()
                    .await
                {
                    tracing::error!(
                        error = %err,
                        "failed to persist model migration prompt acknowledgement"
                    );
                    self.chat_widget.add_error_message(format!(
                        "Failed to save model migration prompt preference: {err}"
                    ));
                }
            }
            AppEvent::NewAgentsOverviewSession { cwd, .. } => {
                return Box::pin(self.new_agents_overview_session(tui, app_server, cwd)).await;
            }
            AppEvent::OpenThreadLink { thread_id } => {
                return Box::pin(thread_links::open_thread_link(self, tui, app_server, thread_id)).await;
            }
            AppEvent::SelectAgentsOverviewThread { thread_id } => {
                let selection = self.docked_selection(thread_id);
                let result = crate::boxed_future!(self.select_agents_overview_thread(tui, app_server, thread_id)).await;
                match result? {
                    AppRunControl::Continue
                        if self.task_root.is_none()
                            && self.overview_selected_index().is_none() => {
                        self.open_agents_overview(app_server);
                    }
                    AppRunControl::Continue => {
                        self.finish_docked_selection(tui, app_server, selection).await;
                    }
                    AppRunControl::Exit(reason) => return Ok(AppRunControl::Exit(reason)),
                }
            }
            AppEvent::BackfillResumedSubagents { thread_id, backend_id } => {
                if self.task_root == Some(backend_id.thread(thread_id)) && app_server.backend_id() == backend_id {
                    // Earlier replay events have populated the destination's transcript.
                    self.refresh_owned_transcript(tui)?;
                    if !crate::boxed_future!(self.backfill_loaded_subagent_threads(app_server)).await.completed {
                        crate::boxed_future!(self.backfill_loaded_subagent_threads(app_server)).await;
                    }
                    // The scan may outlast the press-only guard window.
                    if self.startup_protected_input_boundary && self.chat_widget.has_active_modal() {
                        self.discard_startup_modal_input(tui)?;
                    }
                    if !self.chat_widget.is_read_only_view() {
                        // Backfill makes parked child requests eligible for replay.
                        // The event loop paints and protects any newly opened modal.
                        crate::boxed_future!(self.replay_agents_overview_requests(app_server, thread_id)).await;
                    }
                    tui.frame_requester().schedule_frame();
                }
            }
            AppEvent::ForkAgentsOverviewThread { thread_id } => {
                if self.reconnect.offline {
                    return Ok(AppRunControl::Continue);
                }
                if !self.threads.side_threads.is_empty()
                    && self.current_displayed_thread_id() != Some(thread_id)
                {
                    self.add_agents_overview_error(
                        "Close the side conversation before forking another task.".into(),
                    );
                    return Ok(AppRunControl::Continue);
                }
                // Attachment replay must not submit queued input on the source task.
                self.chat_widget.fork_in_progress = true;
                let control = crate::boxed_future!(self.select_agents_overview_thread(tui, app_server, thread_id)).await;
                if matches!(&control, Ok(AppRunControl::Continue))
                    && self.current_displayed_thread_id() == Some(thread_id)
                {
                    if let Some(input) = self.chat_widget.capture_thread_input_state() {
                        self.threads.input_states.insert(self.thread_view_key(thread_id), input);
                    }
                    self.app_event_tx.send(AppEvent::ForkAgentsOverviewThreadReady { thread_id });
                } else {
                    self.chat_widget.fork_in_progress = false;
                }
                return control;
            }
            AppEvent::NewAgentsOverviewWorktree { cwd, .. } => {
                Box::pin(self.new_agents_overview_worktree(tui, app_server, cwd)).await;
            }
            AppEvent::AgentsOverviewWorktreeCreated(result) => {
                self.pending_managed_worktree_creation = false;
                self.agents_overview.view_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).creating_worktree = false;
                match result {
                    Ok(mut pending) => {
                        let Some(checkout) = pending.checkout.take() else {
                            return Ok(AppRunControl::Continue);
                        };
                        let manager = pending.manager.clone();
                        let cwd = AbsolutePathBuf::try_from(checkout.cwd.clone())?;
                        return Box::pin(self.start_agents_overview_session(tui, app_server, Some(cwd.into()), Some((manager, checkout)), /*startup_draft*/ None)).await;
                    }
                    Err(error) => self.add_agents_overview_error(error),
                }
            }
            AppEvent::ThreadNameSaved { key, saved } => {
                self.finish_thread_rename(app_server, key, saved).await;
            }
            AppEvent::SuggestThreadName {
                thread_id,
                request_id,
            } => {
                self.suggest_thread_name(app_server, thread_id, request_id)
                    .await;
            }
            AppEvent::RunAgentsOverviewAction { thread_id, action } => {
                self.run_agents_overview_action_with_login(tui, app_server, thread_id, action, async |cloud| {
                    cloud.preview_login_is_current().await
                }).await?;
            }
            AppEvent::StopAgentsOverviewThread { thread_id } => {
                self.stop_agents_overview_thread(app_server, thread_id)
                    .await;
            }
            AppEvent::OpenAgentPicker => {
                self.open_agent_picker(app_server).await;
            }
            AppEvent::ReplayAgentApprovals(root) => {
                if app_server.backend_id() == root.backend_id && self.task_root == Some(root) {
                    self.replay_agents_overview_requests(app_server, root.thread_id).await;
                }
            }
            AppEvent::AgentPickerThreadsLoaded {
                root,
                request_id,
                result,
            } => {
                if self.task_root == Some(root)
                    && app_server.backend_id() == root.backend_id
                    && let Some(link) = self.apply_agent_picker_thread_refresh(
                        app_server,
                        root.thread_id,
                        request_id,
                        result,
                    )
                    && self.sidebar_agent_link_root(tui, link.source) == Some(root.thread_id)
                {
                    Box::pin(self.follow_sidebar_link(tui, app_server, sidebar_visibility::Link::Agent(link.agent))).await?;
                }
            }
            AppEvent::SelectAgentThread(thread_id) => {
                self.select_agent_thread(tui, app_server, thread_id)
                    .await?;
            }
            AppEvent::StartSide {
                parent_thread_id,
                user_message,
                mode,
            } => {
                return crate::boxed_future!(self.handle_start_side(tui, app_server, parent_thread_id, user_message, mode)).await;
            }
            AppEvent::SideCreated {
                backend_id: _,
                parent,
                request,
                result,
            } => {
                Box::pin(self.finish_side_creation(tui, app_server, parent, request, result)).await;
            }
            AppEvent::SideChatRemovalFinished { backend_id, target, request, action, result } => {
                if backend_id == app_server.backend_id()
                    && let Some(side) = self.threads.side_threads.get_mut(&target)
                    && side.close_request == Some(request)
                {
                    side.close_request = None;
                    match (action, result) {
                        (sidebar_close::Action::Archive, Ok(())) => {
                            self.invalidate_saved_chat_discovery(
                                app_server, target, /*removed*/ true, /*displayed*/ true,
                            );
                            sidebar_close::forget_archived(self, tui, app_server, target).await?;
                        }
                        (sidebar_close::Action::CloseTab, Ok(())) => {
                            self.threads.abandoned_side_threads.insert(target);
                            self.discard_thread_local_state(target).await;
                        }
                        (_, Err(message)) => {
                            if action == sidebar_close::Action::Archive {
                                // The server may have stopped the writer before the file move failed.
                                if let Some(channel) = self.threads.thread_event_channels.get_mut(&target) {
                                    channel.mark_replay_only();
                                }
                                self.mark_agent_picker_thread_closed(target);
                            }
                            self.add_agents_overview_error(message);
                        }
                    }
                    tui.frame_requester().schedule_frame();
                }
            }
            AppEvent::SideChatArchived { backend_id, target } => {
                if backend_id == app_server.backend_id() {
                    sidebar_close::forget_archived(self, tui, app_server, target).await?;
                }
            }
            AppEvent::SavedChatPrepared { target, request, result } => {
                Box::pin(self.finish_saved_chat(tui, app_server, target, request, *result)).await?;
            }
            AppEvent::StartQueuedSavedChat => {
                if let Some(target) = self.waiting_saved_chat()
                    && target.backend_id == app_server.backend_id()
                {
                    let wanted = self.wants_saved_chat(target);
                    self.sidebar_mut().opening = None;
                    if wanted {
                        Box::pin(self.open_saved_chat(tui, app_server, target)).await?;
                    }
                    tui.frame_requester().schedule_frame();
                }
            }
            AppEvent::OpenSidebarAgent { backend, source, agent } => {
                if backend == app_server.backend_id()
                    && let Some(root) = self.sidebar_agent_link_root(tui, source)
                {
                    if self.is_confirmed_sidebar_agent(root, agent) {
                        Box::pin(self.follow_sidebar_link(tui, app_server, sidebar_visibility::Link::Agent(agent))).await?;
                    } else if self.agents().picker_refresh.as_ref().is_some_and(|refresh| refresh.root == root) {
                        // Resume can paint a link before its owning thread list returns.
                        self.sidebar_mut().agents.pending_link = Some(sidebar_subagents::PendingLink { backend, source, agent });
                    }
                }
            }
            AppEvent::SidebarDocumentResolved { backend_id, parent, source, focused_thread, request, original_path, path, target, } => {
                let requested = self.threads.sidebars.get_mut(&Some(parent))
                    .and_then(|pane| pane.focus_document_request.take_if(|id| *id == request))
                    .is_some();
                if requested {
                    tui.frame_requester().schedule_frame();
                }
                if backend_id == app_server.backend_id()
                    && self.sidebar_parent() == Some(parent)
                    && self.threads.sidebars.contains_key(&Some(parent))
                {
                    // Late opens can add their tabs without taking back the user's focus.
                    let focus = requested
                        && self.document_request_is_current(tui, app_server, focused_thread, source);
                    match path {
                        Ok(path) => Box::pin(self.open_resolved_document(tui, app_server, source, original_path, path, target, focus)).await?,
                        Err(error) if focus => {
                            if let Some(view) = self.view_for_thread_mut(source) {
                                view.chat_widget.add_error_message(format!("Could not open {original_path}: {error}"));
                            }
                        }
                        Err(_) => {}
                    }
                }
            }
            AppEvent::SavedSideChatsLoaded { backend_id, parent, request, result } => {
                use crate::app_event::SavedSideChatData;
                use crate::sidebar_chooser::Discovery;
                let displayed = self.selected_backend_id() == backend_id
                    && self.current_displayed_thread_id() == Some(parent);
                let can_cycle = displayed && self.can_cycle_scrollback_chats();
                if let Some(pane) = self.threads.sidebars.get_mut(&Some(parent))
                    && let Discovery::Loading { request: pending, backend_id: owner, cycle, .. } = &mut pane.discovery
                    && *pending == request && *owner == backend_id
                {
                    let cycle = std::mem::take(cycle) && can_cycle;
                    match result {
                        _ if backend_id != app_server.backend_id() => pane.set_discovery(Discovery::Idle),
                        Err(error) => {
                            if cycle {
                                self.thread_views.current_mut().chat_widget.add_error_message(format!("Failed to load saved side chats: {error}"));
                            }
                            pane.set_discovery(Discovery::Failed(error));
                        }
                        Ok(SavedSideChatData::LatestPrompts(prompts)) => {
                            pane.latest_prompts = prompts;
                            pane.set_discovery(Discovery::Idle);
                        }
                        Ok(SavedSideChatData::Choices(mut chats)) => {
                            chats.retain(|chat| self.backend_registry.observe(backend_id, chat.id));
                            pane.update_saved_chats(chats);
                            self.refresh_visible_side_chat_prompts(tui, app_server, parent, request);
                            if self.sidebar_parent() == Some(parent) && self.scrollback_side_chats_enabled() {
                                self.sync_side_thread_ui();
                            }
                            if cycle {
                                Box::pin(self.advance_conversation(tui, app_server)).await;
                            }
                        }
                    }
                    tui.frame_requester().schedule_frame();
                }
            }
            AppEvent::SetSkillEnabled { path, enabled } => {
                match crate::config_update::write_skill_enabled(
                    app_server.request_handle(),
                    path.clone(),
                    enabled,
                )
                .await
                {
                    Ok(()) => {
                        self.chat_widget.update_skill_enabled(path, enabled);
                    }
                    Err(err) => {
                        let path_display = path.inferred_native_path_string();
                        self.chat_widget.add_error_message(format!(
                            "Failed to update skill config for {path_display}: {err}"
                        ));
                    }
                }
            }
            AppEvent::SetAppEnabled { id, enabled } => {
                let edits = if enabled {
                    vec![
                        crate::config_update::clear_config_value(
                            crate::config_update::app_scoped_key_path(&id, "enabled"),
                        ),
                        crate::config_update::clear_config_value(
                            crate::config_update::app_scoped_key_path(&id, "disabled_reason"),
                        ),
                    ]
                } else {
                    vec![
                        crate::config_update::replace_config_value(
                            crate::config_update::app_scoped_key_path(&id, "enabled"),
                            serde_json::json!(false),
                        ),
                        crate::config_update::replace_config_value(
                            crate::config_update::app_scoped_key_path(&id, "disabled_reason"),
                            serde_json::json!("user"),
                        ),
                    ]
                };
                match crate::config_update::write_config_batch(app_server.request_handle(), edits)
                    .await
                {
                    Ok(_) => {
                        self.chat_widget.update_connector_enabled(&id, enabled);
                    }
                    Err(err) => {
                        self.chat_widget.add_error_message(format!(
                            "Failed to update app config for {id}: {err}"
                        ));
                    }
                }
            }
            AppEvent::ResolvePermissionProfile { profile_id } => {
                if self.reject_pending_permission_change() {
                    self.chat_widget
                        .retain_input_after_failed_permission_selection();
                    self.chat_widget.event_sender().send(AppEvent::SettingsSelectionClosed);
                    return Ok(AppRunControl::Continue);
                }
                #[cfg(any(target_os = "windows", test))]
                if self.chat_widget.windows_sandbox_local_server
                    && self.windows_sandbox_host() != WindowsSandboxHost::Remote
                    && self.chat_widget.windows_sandbox_config.requirements.is_none()
                    && !self.refresh_windows_sandbox_config(app_server).await
                {
                    self.chat_widget.event_sender().send(AppEvent::SettingsSelectionClosed);
                    return Ok(AppRunControl::Continue);
                }
                self.chat_widget
                    .select_permission_profile(&profile_id);
            }
            AppEvent::OpenPermissionsPopup | AppEvent::OpenApprovalsPopup => {
                self.chat_widget.permission_popup_pending = false;
                if self.reject_pending_permission_change() {
                    self.chat_widget.event_sender().send(AppEvent::SettingsSelectionClosed);
                    return Ok(AppRunControl::Continue);
                }
                #[cfg(any(target_os = "windows", test))]
                if self.chat_widget.windows_sandbox_local_server
                    && self.windows_sandbox_host() != WindowsSandboxHost::Remote
                    && self.chat_widget.windows_sandbox_config.requirements.is_none()
                    && !self.refresh_windows_sandbox_config(app_server).await
                {
                    self.chat_widget.event_sender().send(AppEvent::SettingsSelectionClosed);
                    return Ok(AppRunControl::Continue);
                }
                if app_server.uses_remote_workspace() {
                    self.chat_widget.request_permission_profiles();
                } else {
                    self.chat_widget.open_approvals_popup();
                }
            }
            AppEvent::OpenReviewBranchPicker(cwd) => {
                self.chat_widget.show_review_branch_picker(&cwd).await;
            }
            AppEvent::OpenReviewCommitPicker(cwd) => {
                self.chat_widget.show_review_commit_picker(&cwd).await;
            }
            AppEvent::FullscreenTranscriptSelected { enabled } => {
                self.save_fullscreen_transcript(enabled).await;
            }
            AppEvent::StatusLineSetup {
                items,
                use_theme_colors,
            } => {
                let ids = items.iter().map(ToString::to_string).collect::<Vec<_>>();
                let items_edit = crate::legacy_core::config::edit::status_line_items_edit(&ids);
                let colors_edit =
                    crate::legacy_core::config::edit::status_line_use_colors_edit(use_theme_colors);
                let apply_result = ConfigEditsBuilder::for_config_path(self.local_settings.user_config_path.as_path())
                    .with_edits([items_edit, colors_edit])
                    .apply()
                    .await;
                match apply_result {
                    Ok(()) => {
                        self.local_settings.tui.status_line = Some(ids.clone());
                        self.local_settings.tui.status_line_use_colors = use_theme_colors;
                        self.chat_widget.setup_status_line(items, use_theme_colors);
                        self.chat_widget.refresh_config_panel(/*notice*/ None);
                    }
                    Err(err) => {
                        let error = format_config_error(&err);
                        tracing::error!(error = %error, "failed to persist status line settings; keeping previous selection");
                        self.request_follow_transcript();
                        let message = format!("Failed to save status line settings: {error}");
                        self.chat_widget.report_config_save_error(message);
                    }
                }
            }
            AppEvent::TerminalTitleSetup { items } => {
                let ids = items.iter().map(ToString::to_string).collect::<Vec<_>>();
                let edit = crate::legacy_core::config::edit::terminal_title_items_edit(&ids);
                let apply_result = ConfigEditsBuilder::for_config_path(self.local_settings.user_config_path.as_path())
                    .with_edits([edit])
                    .apply()
                    .await;
                match apply_result {
                    Ok(()) => {
                        self.local_settings.tui.terminal_title = Some(ids.clone());
                        self.chat_widget.setup_terminal_title(items);
                        self.chat_widget.refresh_config_panel(/*notice*/ None);
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "failed to persist terminal title items; keeping previous selection");
                        self.request_follow_transcript();
                        self.chat_widget.revert_terminal_title_setup_preview();
                        let message = format!("Failed to save terminal title items: {err}");
                        self.chat_widget.report_config_save_error(message);
                    }
                }
            }
            AppEvent::SaveConfigPreference(preference) => {
                self.save_config_preference(tui, preference).await;
            }
            AppEvent::SaveReasoningSummary { backend, summary } => {
                if backend == app_server.backend_id() {
                    self.update_reasoning_summary(app_server, Some(summary)).await;
                }
                tui.frame_requester().schedule_frame();
            }
            AppEvent::RefreshConfigReasoningSummary => {
                self.update_reasoning_summary(app_server, /*requested*/ None).await;
                tui.frame_requester().schedule_frame();
            }
            AppEvent::PersistAgentsOverviewGrouping(grouping) => {
                self.persist_agents_overview_grouping(grouping).await;
            }
            AppEvent::SyntaxThemeSelected { name } => {
                let edit = crate::legacy_core::config::edit::syntax_theme_edit(&name);
                let apply_result = ConfigEditsBuilder::for_config_path(self.local_settings.user_config_path.as_path())
                    .with_edits([edit])
                    .apply()
                    .await;
                match apply_result {
                    Ok(()) => {
                        // Ensure the selected theme is active in the current
                        // session.  The preview callback covers arrow-key
                        // navigation, but if the user presses Enter without
                        // navigating, the runtime theme must still be applied.
                        if let Some(theme) = crate::render::highlight::resolve_theme_by_name(
                            &name,
                            Some(&self.local_settings.codex_home),
                        ) {
                            crate::render::highlight::set_syntax_theme(theme);
                        }
                        self.sync_tui_theme_selection(name);
                        self.chat_widget.refresh_config_panel(/*notice*/ None);
                        self.refresh_status_line();
                        tui.frame_requester().schedule_frame();
                    }
                    Err(err) => {
                        self.restore_runtime_theme_from_config();
                        self.refresh_status_line();
                        tracing::error!(error = %err, "failed to persist theme selection");
                        self.request_follow_transcript();
                        let message = format!("Failed to save theme: {err}");
                        self.chat_widget.report_config_save_error(message);
                    }
                }
            }
            AppEvent::KeymapCaptured {
                context,
                action,
                key,
                intent,
            } => {
                self.apply_keymap_capture(app_server, context, action, key, intent)
                    .await;
                self.merge_startup_warnings(tui, &history_cell::StartupWarningsCell::default());
            }
            AppEvent::KeymapCleared { context, action } => {
                self.apply_keymap_clear(context, action).await;
                self.merge_startup_warnings(tui, &history_cell::StartupWarningsCell::default());
            }
            AppEvent::YearRecap(action) => {
                if !crate::uses_remote_workspace_or_environment(
                    &self.app_server_target,
                    &self.environment_manager,
                ) && self.overlay.is_none()
                    && !self.has_queued_startup_protected_request()
                    && !self.chat_widget.has_pending_protected_request()
                {
                    // The player owns keyboard input, including voice mute and stop shortcuts.
                    let voice_active = self.voice_owner_thread_id().is_some();
                    if matches!(action, crate::chatwidget::year_recap::Action::Watch | crate::chatwidget::year_recap::Action::Replay)
                        && (voice_active || self.running_side_thread_id().await.is_some())
                    {
                        self.chat_widget.retire_year_recap();
                        let message = if voice_active {
                            "Stop voice mode before watching your recap from /usage."
                        } else {
                            "A side chat is running. Try again from /usage when it finishes."
                        };
                        self.chat_widget.add_info_message(
                            message.into(),
                            /*hint*/ None,
                        );
                    } else {
                        Box::pin(self.chat_widget.year_recap_action(tui, action, app_server.request_handle())).await;
                    }
                } else {
                    self.chat_widget.retire_year_recap();
                }
            }
            _ => unreachable!("synchronous events are handled by dispatch_event"),
        }
        if let Some(model) = sparkle_model {
            self.chat_widget
                .on_sparkle_model_selected_from_picker(&model);
        }
        Ok(AppRunControl::Continue)
    }
}
