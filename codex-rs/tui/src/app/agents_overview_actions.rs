//! Server RPCs own lifecycle outcomes; cache cleanup follows the backend's removal scope.
//! Keep the dashboard browsable during RPCs while deferring task notifications.
//! Removing the current root leaves an unattached dashboard, even when it is empty.

use super::App;
use super::agents_overview::AGENTS_OVERVIEW_VIEW_ID;
use super::agents_overview_pins::PinError;
use super::agents_overview_pins::PinTarget;
use super::agents_overview_pins::save_device_pin;
use crate::app_event::AgentsOverviewAction;
use crate::app_event::AppEvent;
use crate::app_server_session::AppServerSession;
use crate::backend_id::BackendId;
use crate::bottom_pane::BottomPaneView;
use crate::bottom_pane::SelectionItem;
use crate::bottom_pane::SelectionViewParams;
use crate::chatwidget::ChatWidget;
use crate::render::renderable::Renderable;
use crate::tui;
use crate::wrapping::word_wrap_lines;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::CloudRecoverySignInChanged;
use codex_app_server_client::CloudRequestHandle;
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
use uuid::Uuid;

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
                        let key = app.resolve_key_layout(tui, key);
                        if let Some(key) = app.route_key_chord_event(tui, key) {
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

impl App {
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
        if backend_id == app_server.backend_id() {
            self.refresh_agents_overview_threads(app_server);
        } else if let Some(handle) = self.backend_registry.request_handle(backend_id) {
            self.agents_overview.pin_refresh_requested = true;
            self.start_agents_overview_refresh_for_backend(backend_id, handle);
        }

        self.repaint_agents_overview();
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
                if self.app_server_target == crate::AppServerTarget::Cloud =>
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
        self.chat_widget.show_selection_view(SelectionViewParams {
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
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::RunAgentsOverviewAction { thread_id, action })
                    })],
                    dismiss_on_select: true,
                    require_explicit_confirmation: action == AgentsOverviewAction::Delete,
                    ..Default::default()
                },
            ],
            ..SelectionViewParams::confirmation()
        });
    }

    pub(super) fn known_thread_subtree(&self, thread_id: ThreadId) -> HashSet<ThreadId> {
        let mut removed = HashSet::from([thread_id]);
        loop {
            let previous_len = removed.len();
            for (id, thread) in &self.threads.overview.threads {
                let Some(thread) = thread else { continue };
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

    pub(super) async fn run_agents_overview_action(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        action: AgentsOverviewAction,
    ) -> color_eyre::Result<()> {
        if self.windows_sandbox_blocks_thread_switch() {
            return Ok(());
        }
        // Cloud archives only the selected thread; Local lifecycle actions include descendants.
        let removes_subtree = action != AgentsOverviewAction::Archive
            || app_server.thread_params_mode()
                != crate::app_server_session::ThreadParamsMode::Cloud;
        // The overview may lack intermediate ancestors, or even the primary's metadata.
        let mut removes_primary = self.root_thread_id() == Some(thread_id);
        let mut attempted = false;
        let root_thread_id = self.root_thread_id();
        let events = tui.event_stream();
        self.prepare_agents_overview_removal(&HashSet::from([thread_id]));
        let hidden = self.threads.overview.hidden_threads.insert(thread_id);
        {
            let mut state = self
                .agents_overview
                .view_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.removal = Some(action);
            // Confirmation may have been opened from the rename editor.
            state.rename_target = None;
        }
        self.repaint_agents_overview();
        let voice_result = if removes_subtree || self.voice_owner_thread_id() == Some(thread_id) {
            self.stop_voice_for_removed_thread(app_server, thread_id)
                .await
        } else {
            Ok(())
        };
        let operation = async {
            let result = async {
                voice_result?;
                if removes_subtree
                    && let Some(primary) = root_thread_id
                    && primary != thread_id
                {
                    removes_primary = app_server
                        .thread_read(primary, /*include_turns*/ false)
                        .await?
                        .session_id
                        == thread_id.to_string();
                }
                attempted = true;
                match action {
                    AgentsOverviewAction::Archive => app_server.thread_archive(thread_id).await,
                    AgentsOverviewAction::Delete => {
                        app_server
                            .delete_thread_with_saved_side_chats(thread_id)
                            .await
                    }
                }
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
            (result, detach_primary)
        };
        let outcome = run_lifecycle_modal(tui, self, operation, events).await;
        if hidden {
            self.threads.overview.hidden_threads.remove(&thread_id);
        }
        self.agents_overview
            .view_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .removal = None;
        let (result, detach_primary) = outcome?;

        if result.is_ok() {
            let mut removed = if removes_subtree {
                self.known_thread_subtree(thread_id)
            } else {
                HashSet::from([thread_id])
            };
            if let Some(primary) = self.root_thread_id()
                && removes_primary
            {
                removed.insert(primary);
            }
            self.prepare_agents_overview_removal(&removed);
            for removed_id in removed {
                self.threads.overview.clear_unused_startup(removed_id);
                if action == AgentsOverviewAction::Archive {
                    self.archive_agents_overview_thread(removed_id);
                } else {
                    self.remove_agents_overview_thread(removed_id);
                }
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
        if attempted {
            // Discard reads started before the mutation after recording the removed threads.
            self.cancel_agents_overview_refresh(app_server.backend_id());
        }
        if detach_primary {
            self.agents_overview.selection_after_removal = self
                .agents_overview
                .selection_after_removal
                .or_else(|| self.overview_selected_thread_id());
            self.reset_for_thread_switch(tui)?;
            self.pending_thread_switch_resets += 1;
            self.app_event_tx
                .send(AppEvent::ResetTranscriptForThreadSwitch);
            self.detach_current_thread_for_navigation(app_server, /*destination*/ None)
                .await;
            self.reset_thread_event_state().await;
            let init = self.chatwidget_init_for_forked_or_resumed_thread(
                tui,
                self.config.clone(),
                /*initial_user_message*/ None,
            );
            self.replace_chat_widget(ChatWidget::new_with_app_event(init));
            self.open_agents_overview(app_server);
        } else {
            self.repaint_agents_overview();
            if attempted {
                self.refresh_agents_overview_threads(app_server);
            }
        }
        if let Err(error) = result {
            let verb = match action {
                AgentsOverviewAction::Archive => "archive",
                AgentsOverviewAction::Delete => "delete",
            };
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
                header: Box::new(LifecycleHeader(header)),
                items: vec![SelectionItem {
                    name: "Back to agents".to_string(),
                    dismiss_on_select: true,
                    ..Default::default()
                }],
                ..SelectionViewParams::picker()
            });
        }

        Ok(())
    }
}

#[cfg(test)]
#[path = "agents_overview_action_progress_tests.rs"]
mod progress_tests;
