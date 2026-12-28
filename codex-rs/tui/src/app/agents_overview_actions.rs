//! Server RPCs own lifecycle outcomes; cache cleanup follows the backend's removal scope.
//! Archives finish in the background. Deletes defer task notifications in a modal.
//! Removing the current root leaves an unattached dashboard unless a Dot is open.

use super::App;
use super::agents_overview::AGENTS_OVERVIEW_VIEW_ID;
use super::agents_overview::CLOUD_ARCHIVE_LOGIN_TIMEOUT;
use super::agents_overview_discovery::is_overview_root;
use super::agents_overview_pins::PinError;
use super::agents_overview_pins::PinTarget;
use super::agents_overview_pins::save_device_pin;
use super::backend_sessions::BackendSessions;
use super::backend_sessions::SessionSlot;
use crate::app_event::AgentsOverviewAction;
use crate::app_event::AppEvent;
use crate::app_event::OverviewRemoval;
use crate::app_server_session::AppServerSession;
use crate::backend_id::BackendId;
use crate::bottom_pane::BottomPaneView;
use crate::bottom_pane::SelectionItem;
use crate::bottom_pane::SelectionViewParams;
use crate::render::renderable::Renderable;
use crate::tui;
use crate::wrapping::word_wrap_lines;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::CloudRecoverySignInChanged;
use codex_app_server_client::CloudRequestHandle;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::SessionSource;
use codex_app_server_protocol::ThreadLoadedListParams;
use codex_app_server_protocol::ThreadSectionMoveParams;
use codex_app_server_protocol::ThreadSectionMoveResponse;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SubAgentSource;
use codex_state::PINNED_THREAD_SECTION_ID;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use std::collections::HashSet;
use std::future::Future;
use tokio_stream::Stream;
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(super) const ACTION_VIEW_ID: &str = "agents-overview-action";

struct LifecycleHeader(Vec<Line<'static>>);

impl Renderable for LifecycleHeader {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        Renderable::render(
            &Paragraph::new(word_wrap_lines(&self.0, usize::from(area.width))),
            area,
            buf,
        );
    }

    fn desired_height(&self, width: u16) -> u16 {
        word_wrap_lines(&self.0, usize::from(width)).len() as u16
    }
}

/// Keep browsing responsive without queuing actions against a locked server.
pub(super) async fn run_lifecycle_modal<T>(
    tui: &mut tui::Tui,
    app: &mut App,
    operation: impl Future<Output = T>,
    events: impl Stream<Item = tui::TuiEvent> + Unpin,
) -> color_eyre::Result<T> {
    app.cancel_cloud_selection();
    let screen_size = tui.prepare_draw_size()?;
    app.handle_draw_pre_render(tui, screen_size)?;
    app.render_chat_widget_frame(tui, screen_size)?;
    let mut events = events.fuse();
    tokio::pin!(operation);
    let result = loop {
        tokio::select! {
            biased;
            result = &mut operation => break result,
            Some(event) = events.next() => {
                let screen_size = tui.screen_size_for_event(&event)?;
                if matches!(&event, tui::TuiEvent::Paste(_) | tui::TuiEvent::FocusLost) {
                    app.cancel_pending_key_chord();
                }
                let dock_owns_input = app.workspace_center_owns_input();
                let dashboard_active = dock_owns_input || app.chat_widget
                    .selected_index_for_active_view(AGENTS_OVERVIEW_VIEW_ID)
                    .is_some();
                match event {
                    tui::TuiEvent::Key(key) if dashboard_active => {
                        let (key, base_command_copy) = app.resolve_key_layout(tui, key);
                        if let Some(key) =
                            app.route_key_chord_event_with_copy(tui, key, base_command_copy)
                        {
                            if dock_owns_input {
                                if let Some(view) = &mut app.agents_overview.workspace.view {
                                    super::conversation_workspace::dispatch_docked_key(
                                        view,
                                        &mut app.thread_views.current_mut().chat_widget,
                                        key,
                                        app.routed_key_activation,
                                    );
                                }
                            } else {
                                app.thread_views.current_mut().chat_widget.handle_key_event_with_activation_key(key, app.routed_key_activation);
                            }
                        }
                        tui.frame_requester().schedule_frame();
                    }
                    tui::TuiEvent::Paste(text) if dashboard_active => {
                        if dock_owns_input {
                            if let Some(view) = &mut app.agents_overview.workspace.view {
                                view.handle_paste(text);
                            }
                        } else {
                            app.chat_widget.handle_paste(text);
                        }
                        tui.frame_requester().schedule_frame();
                    }
                    tui::TuiEvent::Key(_) | tui::TuiEvent::Paste(_) | tui::TuiEvent::FocusLost | tui::TuiEvent::Mouse(_) => {}
                    tui::TuiEvent::Draw | tui::TuiEvent::Resize(_) | tui::TuiEvent::Resume | tui::TuiEvent::FocusGained => {
                        app.expire_pending_key_chord(tui);
                        app.render_chat_widget_frame(tui, screen_size)?;
                    }
                }
            }
        }
    };
    tui.frame_requester().schedule_frame();
    Ok(result)
}

const ARCHIVE_SIGN_IN_ERROR: &str =
    "Could not verify Cloud sign-in. Sign in again and reopen Codex.";

impl App {
    /// Archive through the row's connection without switching the displayed conversation.
    pub(super) async fn overview_archive_session(
        &mut self,
        backends: &BackendSessions,
        id: ThreadId,
    ) -> Result<SessionSlot, &'static str> {
        let unavailable = "Reconnect to this task before archiving it.";
        let registry = &self.backend_registry;
        let owner = registry.owner(id).ok_or(unavailable)?;
        let slot = backends.listening_slot(owner).ok_or(unavailable)?;
        self.check_thread_owner(owner.thread(id))
            .map_err(|_| unavailable)?;
        registry.request_handle(owner).ok_or(unavailable)?;
        if self.agents_overview.cloud_rows.sign_in_required(owner) {
            return Err(ARCHIVE_SIGN_IN_ERROR);
        }
        self.cancel_cloud_inventory_refresh(backends.session_at(slot))
            .await;
        Ok(slot)
    }

    pub(super) fn toggle_agents_overview_pin<F: Future<Output = bool> + Send + 'static>(
        &mut self,
        thread_id: ThreadId,
        pinned: bool,
        target: PinTarget,
        verify: impl FnOnce(CloudRequestHandle) -> F + Send + 'static,
    ) {
        if self.agents_overview.pending_pin_change.is_some() {
            return;
        }
        let Some((backend_id, request_handle)) = self
            .backend_registry
            .owner(thread_id)
            .and_then(|owner| Some((owner, self.backend_registry.request_handle(owner)?)))
        else {
            self.repaint_agents_overview();
            let message = "Reconnect to this task before changing its pin.";
            self.add_agents_overview_error(message.into());
            return;
        };
        let pins = self.agents_overview.pins_by_backend.get(&backend_id);
        let rows = &mut self.threads.overview;
        // A refresh may have changed the advertised scope while the key was queued.
        if pins.and_then(|pins| pins.target(thread_id)) != Some(target)
            || self.agents_overview.cloud_rows.sign_in_required(backend_id)
            || rows.archived_threads.contains(&thread_id)
            || rows.removed_threads.contains(&thread_id)
        {
            self.repaint_agents_overview();
            return;
        }
        // Keep the selected Cloud task even if search closes during the write.
        if pinned && self.backend_registry.is_cloud(backend_id) {
            rows.retain_search_match(thread_id);
        }
        let device_file = pins
            .and_then(|pins| pins.device_file())
            .filter(|_| target != PinTarget::Shared)
            .map(std::path::Path::to_owned);
        let request_id = Uuid::new_v4();
        self.agents_overview.pending_pin_change = Some((request_id, backend_id));
        let app_event_tx = self.backend_completion_sender(backend_id);
        tokio::spawn(async move {
            let result = async {
                if let AppServerRequestHandle::Cloud(cloud) = &request_handle
                    && !verify(cloud.clone()).await
                {
                    return Err(PinError::SignIn);
                }
                if target != PinTarget::Device {
                    let request = ClientRequest::ThreadSectionMove {
                        request_id: RequestId::String(request_id.to_string()),
                        params: ThreadSectionMoveParams {
                            thread_id: thread_id.to_string(),
                            section_id: pinned.then(|| PINNED_THREAD_SECTION_ID.to_string()),
                            before_thread_id: None,
                        },
                    };
                    request_handle
                        .request_typed::<ThreadSectionMoveResponse>(request)
                        .await
                        .map_err(|error| PinError::Failed(error.to_string()))?;
                }
                if let Some(file) = device_file {
                    tokio::task::spawn_blocking(move || save_device_pin(&file, thread_id, pinned))
                        .await
                        .map_err(std::io::Error::other)
                        .and_then(std::convert::identity)
                        .map_err(|error| {
                            if target == PinTarget::SharedAndDevice && !pinned {
                                PinError::DeviceCleanup
                            } else {
                                PinError::Failed(error.to_string())
                            }
                        })?;
                }
                Ok(target)
            }
            .await;
            app_event_tx.send(AppEvent::AgentsOverviewPinToggled {
                backend_id,
                request_id,
                thread_id,
                pinned,
                result,
            });
        });
    }

    pub(super) fn complete_agents_overview_pin(
        &mut self,
        app_server: &AppServerSession,
        backend_id: BackendId,
        request_id: Uuid,
        thread_id: ThreadId,
        pinned: bool,
        result: Result<PinTarget, PinError>,
    ) {
        if matches!(result, Err(PinError::SignIn)) {
            self.cloud_account_access_lost(backend_id);
        }
        let Some((_, owner)) = self
            .agents_overview
            .pending_pin_change
            .filter(|(id, owner)| *id == request_id && *owner == backend_id)
        else {
            return;
        };
        self.agents_overview.pending_pin_change = None;
        let applied = match result {
            Ok(target) => Some(target),
            Err(PinError::SignIn) => {
                self.repaint_agents_overview();
                return self.add_agents_overview_error(CloudRecoverySignInChanged.to_string());
            }
            Err(PinError::DeviceCleanup) => {
                self.show_agents_overview_error(
                    Some("Unpinned in Cloud"),
                    "Still pinned on this device. Unpin again to remove the device pin.".into(),
                );
                Some(PinTarget::Shared)
            }
            Err(PinError::Failed(error)) => {
                self.add_agents_overview_error(format!(
                    "Failed to {} task: {error}",
                    if pinned { "pin" } else { "unpin" }
                ));
                None
            }
        };
        if let Some(target) = applied
            && let Some(pins) = self.agents_overview.pins_by_backend.get_mut(&owner)
        {
            pins.update(thread_id, pinned, target);
        }
        self.cancel_agents_overview_refresh(backend_id);
        self.refresh_after_overview_action(app_server, backend_id);
        self.repaint_agents_overview();
    }

    fn refresh_after_overview_action(
        &mut self,
        app_server: &AppServerSession,
        backend_id: BackendId,
    ) {
        if backend_id == app_server.backend_id() {
            self.refresh_agents_overview_threads(app_server);
        } else if let Some(handle) = self.backend_registry.request_handle(backend_id) {
            self.agents_overview.pin_refresh_requested = true;
            self.start_agents_overview_refresh_for_backend(backend_id, handle);
        }
    }

    pub(super) fn confirm_agents_overview_action(
        &mut self,
        thread_id: ThreadId,
        action: AgentsOverviewAction,
    ) {
        let Some(thread) = self
            .threads
            .overview
            .threads
            .get(&thread_id)
            .and_then(Option::as_ref)
            .or_else(|| self.threads.overview.search_matches.get(&thread_id))
        else {
            return;
        };
        let name = thread.name.as_deref().unwrap_or(&thread.preview);
        let name = name
            .trim()
            .lines()
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or("Untitled task");
        let (title, description, label) = match action {
            AgentsOverviewAction::Archive
                if self
                    .backend_registry
                    .owner(thread_id)
                    .is_some_and(|owner| self.backend_registry.is_cloud(owner)) =>
            {
                (
                    format!("Archive “{name}”?"),
                    "This stops any running work in this task and archives it. Child agents stay unchanged. Its history can be restored from the resume picker.",
                    "Archive task",
                )
            }
            AgentsOverviewAction::Archive => (
                format!("Archive “{name}”?"),
                "This stops any running work in this task and its child agents, then archives them. Their history can be restored from the resume picker.",
                "Archive task and child agents",
            ),
            AgentsOverviewAction::Delete => (
                format!("Permanently delete “{name}”?"),
                "This stops running work and permanently deletes this task, its child agents, and its saved side chats.",
                "Permanently delete task and history",
            ),
        };
        let app_event_tx = self.app_event_tx.clone();
        self.chat_widget.show_selection_view(SelectionViewParams {
            view_id: Some(ACTION_VIEW_ID),
            header: Box::new(LifecycleHeader(vec![
                title.bold().into(),
                description.dim().into(),
            ])),
            items: vec![
                SelectionItem {
                    name: "Cancel".to_string(),
                    dismiss_on_select: true,
                    ..Default::default()
                },
                SelectionItem {
                    name: label.to_string(),
                    actions: vec![Box::new(move |_| {
                        app_event_tx.send(AppEvent::RunAgentsOverviewAction { thread_id, action })
                    })],
                    dismiss_on_select: true,
                    require_explicit_confirmation: action == AgentsOverviewAction::Delete,
                    ..Default::default()
                },
            ],
            allow_input_when_disconnected: action == AgentsOverviewAction::Archive,
            ..SelectionViewParams::confirmation()
        });
    }

    pub(super) fn known_thread_subtree(&self, thread_id: ThreadId) -> HashSet<ThreadId> {
        let owner = self.backend_registry.owner(thread_id);
        let mut removed = HashSet::from([thread_id]);
        loop {
            let previous_len = removed.len();
            for (id, thread) in &self.threads.overview.threads {
                let Some(thread) = thread else { continue };
                if let (Some(owner), Some(child)) = (owner, self.backend_registry.owner(*id))
                    && owner != child
                {
                    continue;
                }
                let parent = thread
                    .parent_thread_id
                    .as_deref()
                    .and_then(|id| ThreadId::from_string(id).ok())
                    .or(match &thread.source {
                        SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                            parent_thread_id,
                            ..
                        }) => Some(*parent_thread_id),
                        _ => None,
                    });
                if thread.session_id == thread_id.to_string()
                    || parent.is_some_and(|parent| removed.contains(&parent))
                {
                    removed.insert(*id);
                }
            }
            if removed.len() == previous_len {
                break;
            }
        }
        removed
    }

    pub(super) async fn run_agents_overview_action_with_login<
        F: Future<Output = bool> + Send + 'static,
    >(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        action: AgentsOverviewAction,
        verify: impl FnOnce(CloudRequestHandle) -> F + Send + 'static,
    ) -> color_eyre::Result<()> {
        let key = app_server.backend_id().thread(thread_id);
        let overview = &self.threads.overview;
        if self.windows_sandbox_blocks_thread_switch() || overview.blocks_archive(key) {
            return Ok(());
        }
        let archive = action == AgentsOverviewAction::Archive;
        // Cloud archives only the selected thread; Local lifecycle actions include descendants.
        let removes_subtree = action != AgentsOverviewAction::Archive
            || app_server.thread_params_mode()
                != crate::app_server_session::ThreadParamsMode::Cloud;
        // The overview may lack intermediate ancestors, or even the primary's metadata.
        let root_thread_id = self
            .task_root
            .filter(|root| root.backend_id == app_server.backend_id())
            .map(|root| root.thread_id);
        let mut removes_primary = root_thread_id == Some(thread_id);
        let mut attempted = false;
        let check_ancestry = archive && removes_subtree;
        let targets = if check_ancestry {
            self.known_thread_subtree(thread_id)
        } else {
            HashSet::from([thread_id])
        };
        let unchecked_primary = root_thread_id.filter(|id| {
            let cached = overview.threads.get(id).and_then(Option::as_ref);
            check_ancestry && !targets.contains(id) && !cached.is_some_and(is_overview_root)
        });
        self.prepare_agents_overview_removal(&targets);
        let hidden = !archive && self.threads.overview.hidden_threads.insert(thread_id);
        {
            let mut state = self
                .agents_overview
                .view_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.removal = (!archive).then_some(action);
            // Confirmation may have been opened from the rename editor.
            state.rename_target = None;
        }
        let owner = self
            .voice_owner_thread_id()
            .filter(|id| archive && self.check_thread_owner(key.backend_id.thread(*id)).is_ok());
        let voice = owner.map(|id| (id, self.cloud_title_shutdown.subscribe()));
        let tx = self.saved_openings.tx.clone();
        let voice_tx = if removes_subtree {
            tx.clone()
        } else {
            self.saved_openings.voice_tx.clone()
        };
        // A Cloud archive must verify the login before stopping even the selected task's call.
        let mut stop =
            removes_subtree && owner == Some(thread_id) && self.take_voice_stop().is_some();
        let voice_result = if !archive {
            self.repaint_agents_overview();
            self.stop_voice_for_removed_thread(app_server, thread_id)
                .await
        } else {
            Ok(())
        };
        let revoked = self
            .agents_overview
            .cloud_rows
            .login_revocation(key.backend_id);
        let verify_by = tokio::time::Instant::now() + CLOUD_ARCHIVE_LOGIN_TIMEOUT;
        let operation = async move |app_server: &mut AppServerSession| {
            let result = async {
                voice_result?;
                // Check in the queued job so a slow keyring never holds up another row.
                let login_revoked = || revoked.as_ref().is_some_and(CancellationToken::is_cancelled);
                if archive
                    && let AppServerRequestHandle::Cloud(cloud) = app_server.request_handle()
                {
                    let current = tokio::time::timeout_at(verify_by, verify(cloud))
                        .await
                        .unwrap_or(false);
                    if !current || login_revoked() {
                        return Err(CloudRecoverySignInChanged.into());
                    }
                }
                if let Some((owner, mut shutdown)) = voice {
                    let reset_voice = if removes_subtree {
                        owner != thread_id
                            && app_server.thread_read(owner, /*include_turns*/ false).await?.session_id
                                == thread_id.to_string()
                    } else {
                        owner == thread_id
                    };
                    if reset_voice {
                        removes_primary |= root_thread_id == Some(owner);
                        let (ready, reset) = tokio::sync::oneshot::channel();
                        voice_tx.send(AppEvent::ResetRemovedVoice(key, owner, revoked.clone(), ready));
                        stop = tokio::select! { biased; r = reset => r.unwrap_or_default(), _ = shutdown.changed() => false };
                    }
                    if stop && !login_revoked() {
                        Self::stop_thread_voice(app_server.request_handle(), owner).await;
                    }
                    if login_revoked() {
                        return Err(CloudRecoverySignInChanged.into());
                    }
                }
                if removes_subtree
                    && let Some(primary) = root_thread_id
                    && primary != thread_id
                    && owner != Some(primary)
                {
                    removes_primary = app_server
                        .thread_read(primary, /*include_turns*/ false)
                        .await?
                        .session_id
                        == thread_id.to_string();
                }
                if unchecked_primary.is_some() {
                    tx.send(AppEvent::ArchivePrimaryChecked(key, removes_primary));
                }
                let result = match action {
                    AgentsOverviewAction::Archive => app_server.thread_archive(thread_id).await,
                    AgentsOverviewAction::Delete => {
                        app_server
                            .delete_thread_with_saved_side_chats(thread_id)
                            .await
                    }
                };
                // A rejected dispatch never touched the attachment.
                if archive
                    && let Err(err) = &result
                    && let Some(TypedRequestError::Transport { source, .. }) = err.downcast_ref()
                    && matches!(source.get_ref(), Some(e) if e.is::<CloudRecoverySignInChanged>())
                {
                    return Err(CloudRecoverySignInChanged.into());
                }
                attempted = true;
                result
            }
            .await;
            let mut detach_primary = removes_primary && attempted;
            if detach_primary
                && result.is_err()
                && let Some(primary) = root_thread_id
            {
                // A rejected operation may have left the attachment alive. Ask the server directly.
                let mut cursor = None;
                while let Ok(page) = app_server
                    .thread_loaded_list(ThreadLoadedListParams {
                        cursor,
                        limit: None,
                    })
                    .await
                {
                    if page.data.contains(&primary.to_string()) {
                        detach_primary = false;
                        break;
                    }
                    let Some(next) = page.next_cursor else { break };
                    cursor = Some(next);
                }
            }
            let removal = OverviewRemoval {
                action,
                removes_subtree,
                attempted,
                detached: root_thread_id.filter(|_| detach_primary),
            };
            (result, removal)
        };
        if archive {
            let mut server = app_server.request_view();
            self.queue_archive(key, targets, unchecked_primary, async move {
                let (result, removal) = operation(&mut server).await;
                let result = result.map_err(|mut err| {
                    if err.is::<CloudRecoverySignInChanged>() {
                        return ARCHIVE_SIGN_IN_ERROR.into();
                    }
                    let Some(TypedRequestError::Server { source, .. }) = err.downcast_mut() else {
                        return "No valid response from the server.".into();
                    };
                    source.data = None;
                    if source.message == format!("no rollout found for thread id {thread_id}") {
                        return "No saved history for this task.".into();
                    }
                    if crate::app_server_session::is_active_writer_error(&err) {
                        return "Close this task or its agents in the other session.".into();
                    }
                    let reason = err.root_cause().to_string();
                    codex_utils_cli::sanitize_terminal_text(reason.into()).into()
                });
                (result, Some(removal))
            })
            .await;
            if !removes_subtree
                && let Some(pending) = self.threads.overview.pending_archives.get_mut(&key)
            {
                pending.preflight_by = verify_by;
            }
            self.repaint_agents_overview();
            return Ok(());
        }
        let events = tui.event_stream();
        let operation = operation(app_server);
        let outcome = run_lifecycle_modal(tui, self, operation, events).await;
        if hidden {
            self.threads.overview.hidden_threads.remove(&thread_id);
        }
        self.agents_overview
            .view_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .removal = None;
        let (result, removal) = outcome?;
        if result.is_ok() {
            let mut removed = self.known_thread_subtree(thread_id);
            removed.extend(removal.detached);
            self.prepare_agents_overview_removal(&removed);
            for removed_id in removed {
                self.threads.overview.clear_unused_startup(removed_id);
                self.remove_agents_overview_thread(removed_id);
                self.threads.overview.activity.remove(&removed_id);
                self.threads.overview.last_messages.remove(&removed_id);
                self.threads.overview.usage.remove(&removed_id);
                self.threads.overview.refresh_thread_ids.remove(&removed_id);
                self.threads
                    .input_states
                    .remove(&app_server.backend_id().thread(removed_id));
                self.threads
                    .overview
                    .dispatched_requests
                    .remove(&removed_id);
            }
        }
        let result = result.map_err(|error| format!("{error:#}"));
        self.finish_overview_removal(tui, app_server, key.backend_id, removal, result)
            .await
    }

    pub(super) async fn finish_overview_removal(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        backend_id: BackendId,
        removal: OverviewRemoval,
        result: Result<(), String>,
    ) -> color_eyre::Result<()> {
        let (action, attempted) = (removal.action, removal.attempted);
        let mut detach_primary = backend_id == app_server.backend_id()
            && removal.detached.is_some()
            && removal.detached == self.root_thread_id();
        if attempted {
            // Discard reads started before the mutation after recording the removed threads.
            self.cancel_agents_overview_refresh(backend_id);
        }
        if detach_primary && self.chat_widget.dot_room.is_some() {
            self.detach_current_thread_for_navigation(app_server, /*destination*/ None)
                .await;
            self.threads.dots.origin = None;
            self.reset_thread_event_state().await;
            detach_primary = false;
        }
        if detach_primary {
            self.agents_overview.selection_after_removal = self
                .agents_overview
                .selection_after_removal
                .or_else(|| self.overview_selected_thread_id());
            self.reset_for_thread_switch(tui)?;
            let action_views: Vec<_> =
                std::iter::from_fn(|| self.chat_widget.take_active_view(ACTION_VIEW_ID)).collect();
            self.detach_current_thread_for_navigation(app_server, /*destination*/ None)
                .await;
            self.reset_after_leaving_thread(tui).await;
            self.open_agents_overview(app_server);
            for view in action_views.into_iter().rev() {
                self.chat_widget.show_bottom_pane_view(view);
            }
        } else {
            self.repaint_agents_overview();
            if attempted && (!self.reconnect.offline || backend_id != app_server.backend_id()) {
                self.refresh_after_overview_action(app_server, backend_id);
            }
        }
        if let Err(error) = result {
            let verb = match action {
                AgentsOverviewAction::Archive => "archive",
                AgentsOverviewAction::Delete => "delete",
            };
            let in_overview =
                self.agents_overview_has_focus() || self.chat_widget.active_view_is(ACTION_VIEW_ID);
            if action == AgentsOverviewAction::Archive && !in_overview {
                self.chat_widget
                    .add_error_message(format!("Could not archive task {error}"));
                return Ok(());
            }
            let mut header = vec![
                format!("Could not {verb} task").red().bold().into(),
                format!("{error:#}").red().into(),
            ];
            if attempted {
                header.push(
                    "Work may have stopped. Resume the task to continue, or retry the action."
                        .dim()
                        .into(),
                );
            }
            self.chat_widget.show_selection_view(SelectionViewParams {
                view_id: Some(ACTION_VIEW_ID),
                header: Box::new(LifecycleHeader(header)),
                items: vec![SelectionItem {
                    name: "Back to agents".to_string(),
                    dismiss_on_select: true,
                    ..Default::default()
                }],
                allow_input_when_disconnected: action == AgentsOverviewAction::Archive,
                ..SelectionViewParams::picker()
            });
        }

        Ok(())
    }
}

#[cfg(test)]
#[path = "agents_overview_action_progress_tests.rs"]
mod progress_tests;
