//! Finish the remaining ordered key transitions. Keys that only edit the UI are already
//! handled by the synchronous dispatcher. Only an unconsumed interrupt resumes routing.

use super::*;

impl App {
    pub(in crate::app) fn handle_key_event(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        key: KeyEvent,
    ) -> impl Future<Output = ()> {
        let action = self.dispatch_key_event(tui, app_server, key);
        self.finish_key_action(tui, app_server, action)
    }

    pub(in crate::app) async fn handle_shared_app_keymap_action(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        key: KeyEvent,
    ) -> bool {
        let Some(action) = self.dispatch_shared_key(tui, app_server, key) else {
            return false;
        };
        self.finish_key_action(tui, app_server, action).await;
        true
    }

    async fn finish_key_action(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        mut action: KeyAction,
    ) {
        loop {
            match action {
                KeyAction::Handled => return,
                KeyAction::Recover(thread_id) => {
                    if !self.chat_widget.is_archived_view() {
                        archived_thread::resume_displayed_thread(self, tui, app_server, thread_id)
                            .await;
                        return;
                    }
                    if let Err(error) = app_server.thread_unarchive(thread_id).await {
                        if app_server.thread_params_mode() != crate::ThreadParamsMode::Cloud
                            && crate::app_server_session::is_active_writer_error(&error)
                        {
                            archived_thread::resume_displayed_thread(
                                self, tui, app_server, thread_id,
                            )
                            .await;
                            return;
                        }
                        // Another client may have restored it before its notification arrived.
                        let already_unarchived = error.chain().any(|cause| {
                            cause.to_string().contains(&format!(
                                "no archived rollout found for thread id {thread_id}"
                            ))
                        }) && app_server
                            .thread_read(thread_id, /*include_turns*/ false)
                            .await
                            .is_ok();
                        if !already_unarchived {
                            self.chat_widget.add_error_message(format!(
                                "Failed to unarchive thread: {error:#}"
                            ));
                            return;
                        }
                    }
                    archived_thread::resume_after_unarchive(self, tui, app_server, thread_id).await;
                }
                KeyAction::SelectAdjacent(direction) => {
                    if let Some(thread_id) = self
                        .adjacent_thread_id_with_backfill(app_server, direction)
                        .await
                    {
                        let _ = self.select_agent_thread(tui, app_server, thread_id).await;
                    }
                }
                KeyAction::Interrupt { key, activation } => {
                    if self.confirm_running_task_exit(key).await
                        || self.maybe_return_from_side(tui, app_server, key).await
                    {
                        return;
                    }
                    action = self.dispatch_composer_key(tui, app_server, key, activation);
                    continue;
                }
                KeyAction::OpenWarnings => {
                    self.verify_managed_daemon().await;
                    self.open_warnings();
                }
                KeyAction::AdvanceConversation => self.advance_conversation(tui, app_server).await,
            }
            return;
        }
    }

    async fn confirm_running_task_exit(&mut self, key_event: KeyEvent) -> bool {
        if matches!(self.app_server_target, AppServerTarget::LocalDaemon { .. })
            && self.overlay.is_none()
            && self.chat_widget.no_modal_or_popup_active()
            && self.chat_widget.composer_is_empty()
            && self.active_side_parent_thread_id().is_none()
            && matches!(
                key_event,
                KeyEvent {
                    code: KeyCode::Char(c),
                    modifiers,
                    kind: KeyEventKind::Press,
                    ..
                } if modifiers.contains(KeyModifiers::CONTROL) && c.eq_ignore_ascii_case(&'c')
            )
        {
            let mut running_thread_id = if self.chat_widget.is_agent_turn_running() {
                self.chat_widget.thread_id()
            } else {
                None
            };
            let mut running_side_thread_id = running_thread_id
                .filter(|thread_id| self.threads.side_threads.contains_key(thread_id));
            if running_side_thread_id.is_none() {
                running_side_thread_id = self.running_side_thread_id().await;
            }
            if running_thread_id.is_none() {
                running_thread_id = running_side_thread_id;
            }

            if let Some(thread_id) = running_thread_id {
                let allow_background = running_side_thread_id.is_none()
                    && !self.chat_widget.has_queued_follow_up_messages();
                self.chat_widget.show_selection_view(SelectionViewParams {
                    title: Some("Task is still running".to_string()),
                    subtitle: Some("Choose what happens to the current task.".to_string()),
                    footer_hint: Some(standard_popup_hint_line()),
                    items: [
                        (
                            "Cancel task",
                            "Stop the current task and stay in Codex",
                            RunningTaskExitAction::CancelTask,
                        ),
                        (
                            "Run in background",
                            "Exit Codex and leave the task running",
                            RunningTaskExitAction::RunInBackground,
                        ),
                        (
                            "Exit",
                            "Stop the current task and exit Codex",
                            RunningTaskExitAction::Exit,
                        ),
                    ]
                    .into_iter()
                    .filter(|(_, _, action)| {
                        allow_background || *action != RunningTaskExitAction::RunInBackground
                    })
                    .map(|(name, description, action)| SelectionItem {
                        name: name.to_string(),
                        description: Some(description.to_string()),
                        actions: vec![Box::new(move |tx| {
                            tx.send(AppEvent::RunningTaskExit { action, thread_id });
                        })],
                        dismiss_on_select: true,
                        ..Default::default()
                    })
                    .collect(),
                    ..SelectionViewParams::picker()
                });
                return true;
            }
        }

        false
    }
}
