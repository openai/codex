//! Non-command tool lifecycle rendering for `ChatWidget`.
//!
//! This module handles patch, MCP, web search, image, and collaborator tool
//! events as transcript cells.

use super::*;
use crate::thread_transcript::tools::McpHistory;
use codex_app_server_protocol::McpToolCallProgressNotification;
use codex_utils_path_uri::LegacyAppPathString;

impl ChatWidget {
    pub(super) fn on_patch_apply_begin(&mut self, changes: HashMap<PathBuf, FileChange>) {
        self.add_to_history(history_cell::new_patch_event(changes, &self.config.cwd));
    }

    pub(super) fn on_view_image_tool_call(&mut self, id: String, path: LegacyAppPathString) {
        self.flush_answer_stream_with_separator();
        self.add_to_history(history_cell::new_view_image_tool_call(id, path));
        self.request_redraw();
    }

    pub(super) fn on_image_generation_begin(&mut self) {
        self.flush_answer_stream_with_separator();
        if self.bottom_pane.is_task_running() {
            self.bottom_pane.ensure_status_indicator();
        }
    }

    pub(super) fn on_image_generation_end(
        &mut self,
        turn_id: &str,
        item: codex_app_server_protocol::ImageGenerationItem,
    ) {
        self.flush_answer_stream_with_separator();
        let image = history_cell::new_image_generation_call(
            item.id,
            &item.status,
            item.revised_prompt,
            item.saved_path
                .as_ref()
                .and_then(LegacyAppPathString::to_inferred_abs_path),
        );
        if self.local_settings.transcript_mode.is_owned()
            && !turn_id.is_empty()
            && image.is_turn_output()
        {
            self.turn_lifecycle
                .generated_images
                .record(turn_id.to_owned(), image);
        } else {
            self.add_to_history(image);
        }
        self.request_redraw();
    }

    pub(super) fn flush_generated_images(&mut self, turn_id: &str) {
        let images = self.turn_lifecycle.generated_images.take(turn_id);
        if !images.is_empty() {
            self.flush_answer_and_plan_streams();
            for image in images {
                self.add_to_history(image);
            }
        }
    }

    pub(super) fn on_file_change_completed(&mut self, item: ThreadItemPayload) {
        self.defer_or_handle(
            item,
            InterruptManager::push_item_completed,
            Self::handle_file_change_completed_now,
        );
    }

    pub(super) fn on_mcp_tool_call_started(&mut self, item: ThreadItemPayload, turn_id: String) {
        let std::collections::hash_map::Entry::Vacant(entry) =
            self.transcript.mcp_calls.entry(item.id().to_owned())
        else {
            return;
        };
        entry.insert(transcript::PendingMcpCall {
            turn_id,
            group: None,
            deferred_progress: None,
        });
        self.defer_or_handle(
            item,
            InterruptManager::push_item_started,
            Self::handle_mcp_tool_call_started_now,
        );
    }

    pub(super) fn completes_pending_mcp_call(
        &self,
        item: &ThreadItemPayload,
        turn_id: &str,
    ) -> bool {
        let ThreadItemPayload::McpToolCall { id, status, .. } = item else {
            return false;
        };
        *status != codex_app_server_protocol::McpToolCallStatus::InProgress
            && self
                .transcript
                .mcp_calls
                .get(id)
                .is_some_and(|call| call.turn_id == turn_id)
            && !self.interrupts.has_item_completion(id)
    }

    pub(super) fn on_mcp_tool_call_completed(&mut self, item: ThreadItemPayload) {
        self.defer_or_handle(
            item,
            InterruptManager::push_item_completed,
            Self::handle_mcp_tool_call_completed_now,
        );
    }

    pub(super) fn on_web_search_begin(&mut self, call_id: String) {
        self.flush_answer_stream_with_separator();
        self.flush_active_cell();
        self.transcript.active_cell = Some(Box::new(history_cell::new_active_web_search_call(
            call_id,
            String::new(),
            self.local_settings.tui.animations && self.local_settings.tui.effects.progress,
        )));
        self.bump_active_cell_revision();
        self.request_redraw();
    }

    pub(super) fn on_web_search_end(
        &mut self,
        call_id: String,
        query: String,
        action: codex_app_server_protocol::WebSearchAction,
    ) {
        self.flush_answer_stream_with_separator();
        let mut handled = false;
        if let Some(cell) = self
            .transcript
            .active_cell
            .as_mut()
            .and_then(|cell| cell.as_any_mut().downcast_mut::<WebSearchCell>())
            && cell.call_id() == call_id
        {
            cell.update(action.clone(), query.clone());
            cell.complete();
            self.bump_active_cell_revision();
            self.flush_active_cell();
            handled = true;
        }

        if !handled {
            self.add_to_history(history_cell::new_web_search_call(call_id, query, action));
        }
    }

    pub(super) fn on_collab_event(&mut self, cell: impl HistoryCell + 'static) {
        self.flush_answer_stream_with_separator();
        self.add_to_history(cell);
        self.request_redraw();
    }

    pub(super) fn on_collab_agent_tool_call(&mut self, item: ThreadItemPayload) {
        let ThreadItemPayload::CollabAgentToolCall {
            id, tool, status, ..
        } = &item
        else {
            return;
        };
        if matches!(tool, CollabAgentTool::SpawnAgent)
            && let Some(spawn_request) = multi_agents::spawn_request_summary(&item)
        {
            self.pending_collab_spawn_requests
                .insert(id.clone(), spawn_request);
        }

        let cached_spawn_request = if matches!(tool, CollabAgentTool::SpawnAgent)
            && !matches!(status, CollabAgentToolCallStatus::InProgress)
        {
            self.pending_collab_spawn_requests.remove(id)
        } else {
            None
        };

        if let Some(cell) = multi_agents::tool_call_history_cell(
            &item,
            cached_spawn_request.as_ref(),
            |thread_id| self.collab_agent_metadata(thread_id),
        ) {
            self.on_collab_event(cell);
        }
    }

    pub(super) fn on_sub_agent_activity(&mut self, item: ThreadItemPayload) {
        // Background agents can finish while the parent answer is still streaming.
        // Keep that stream intact until its authoritative message completion.
        // After the turn stops, leftover prompts must not hold up late activity.
        if !self.turn_lifecycle.agent_turn_running && self.stream_controller.is_none() {
            self.handle_sub_agent_activity_now(item);
        } else {
            self.defer_or_handle(
                item,
                InterruptManager::push_item_completed,
                Self::handle_sub_agent_activity_now,
            );
        }
    }

    fn handle_sub_agent_activity_now(&mut self, item: ThreadItemPayload) {
        if let Some(cell) = multi_agents::sub_agent_activity_history_cell(&item) {
            self.on_collab_event(cell);
        }
    }

    pub(crate) fn handle_file_change_completed_now(&mut self, item: ThreadItemPayload) {
        let ThreadItemPayload::FileChange { status, .. } = item else {
            return;
        };
        // If the patch was successful, just let the "Edited" block stand.
        // Otherwise, add a failure block.
        if matches!(status, codex_app_server_protocol::PatchApplyStatus::Failed) {
            self.add_to_history(history_cell::new_patch_apply_failure(String::new()));
        }
    }

    pub(crate) fn handle_mcp_tool_call_started_now(&mut self, item: ThreadItemPayload) {
        let ThreadItemPayload::McpToolCall {
            id,
            server,
            environment_id,
            tool,
            arguments,
            ..
        } = item
        else {
            return;
        };
        self.flush_answer_stream_with_separator();
        let invocation = McpInvocation {
            server,
            environment_id,
            tool,
            arguments: Some(arguments),
        };
        let computer = invocation.is_computer_activity();
        let mut call = history_cell::new_active_mcp_tool_call(
            id,
            invocation,
            self.local_settings.tui.animations && self.local_settings.tui.effects.progress,
        );
        if self.read_only_history {
            call.freeze_snapshot();
        }
        if let Some(pending) = self.transcript.mcp_calls.get_mut(call.call_id())
            && let Some(progress) = pending.deferred_progress.take()
        {
            call.update_progress(progress);
        }
        if computer {
            self.update_computer_activity(|cell| cell.start(call));
        } else {
            let calls = if let Some(active) = self
                .transcript
                .active_cell
                .as_ref()
                .and_then(|cell| cell.as_any().downcast_ref::<ActiveMcpCalls>())
            {
                active.clone()
            } else {
                self.flush_active_cell();
                let calls = ActiveMcpCalls::default();
                self.transcript.active_cell = Some(Box::new(calls.clone()));
                calls
            };
            if let Some(pending) = self.transcript.mcp_calls.get_mut(call.call_id()) {
                pending.group = Some(calls.clone());
            }
            calls.start(call);
        }
        self.bump_active_cell_revision();
        self.request_redraw();
    }

    pub(super) fn handle_mcp_progress_now(&mut self, progress: McpToolCallProgressNotification) {
        if self
            .thread_id()
            .is_some_and(|id| id.to_string() != progress.thread_id)
        {
            return;
        }
        let Some(pending) = self.transcript.mcp_calls.get_mut(&progress.item_id) else {
            return;
        };
        if pending.turn_id != progress.turn_id {
            return;
        }
        let changed = if let Some(group) = &pending.group {
            group.update_progress(&progress.item_id, progress.message)
        } else if let Some(call) = self
            .transcript
            .active_cell
            .as_mut()
            .and_then(|cell| {
                cell.as_any_mut()
                    .downcast_mut::<history_cell::ComputerActivityCell>()
            })
            .and_then(|computer| {
                computer
                    .group
                    .calls
                    .iter_mut()
                    .find(|call| call.call_id() == progress.item_id)
            })
        {
            call.update_progress(progress.message)
        } else {
            // A queued start needs only the latest status when it becomes visible.
            pending.deferred_progress = Some(progress.message);
            return;
        };
        if changed {
            self.bump_active_cell_revision();
            self.request_redraw();
        }
    }

    pub(crate) fn handle_mcp_tool_call_completed_now(&mut self, item: ThreadItemPayload) {
        self.flush_answer_stream_with_separator();
        let Some(history) = McpHistory::from_item(item) else {
            return;
        };
        let pending = self.transcript.mcp_calls.remove(&history.id);
        if history.invocation.is_computer_activity() {
            let call = history_cell::new_active_mcp_tool_call(
                history.id,
                history.invocation,
                self.local_settings.tui.animations && self.local_settings.tui.effects.progress,
            );
            self.update_computer_activity(|cell| {
                cell.complete(call, history.duration, history.result)
            });
        } else if let Some(group) = pending.and_then(|call| call.group) {
            group.complete(&history.id, history.duration, history.result);
            // A displaced group already owns its position in history. Only the
            // current live tail still needs to emit its completed rows.
            if let Some(active) = self
                .transcript
                .active_cell
                .as_ref()
                .and_then(|cell| cell.as_any().downcast_ref::<ActiveMcpCalls>())
            {
                let ready = active.take_completed();
                // Frozen replay rows can still be waiting for an earlier result.
                if active.is_empty() {
                    let _ = self.transcript.take_active_cell();
                }
                if !ready.is_empty() {
                    for cell in ready {
                        self.app_event_tx
                            .send(AppEvent::InsertHistoryCell(Box::new(cell)));
                    }
                    self.request_pending_usage_output_insertion();
                }
            }
        } else {
            // Replay may deliver only the completed item.
            self.add_to_history(history.into_cell());
        }
        self.bump_active_cell_revision();
        self.request_redraw();
    }

    /// Preserve pending calls and timers, returning the revisions before and after hydration.
    pub(crate) fn prepend_active_computer_history(
        &mut self,
        older: &dyn HistoryCell,
        turns: &[Turn],
    ) -> Option<(u64, u64)> {
        let previous_revision = self.transcript.active_cell_revision;
        let active = self.transcript.active_cell.as_mut().and_then(|cell| {
            cell.as_any_mut()
                .downcast_mut::<history_cell::ComputerActivityCell>()
        })?;
        let older = crate::thread_transcript::older_computer_group(older, active, turns)?;
        active.prepend(older);
        self.bump_active_cell_revision();
        Some((previous_revision, self.transcript.active_cell_revision))
    }

    /// Reuse only adjacent computer calls; all other active cells form a transcript boundary.
    fn update_computer_activity(
        &mut self,
        update: impl FnOnce(&mut history_cell::ComputerActivityCell),
    ) {
        if let Some(cell) = self.transcript.active_cell.as_mut().and_then(|cell| {
            cell.as_any_mut()
                .downcast_mut::<history_cell::ComputerActivityCell>()
        }) {
            update(cell);
        } else {
            self.flush_active_cell();
            let mut cell = history_cell::ComputerActivityCell::default();
            update(&mut cell);
            self.transcript.active_cell = Some(Box::new(cell));
        }
    }

    pub(crate) fn handle_queued_item_started_now(&mut self, item: ThreadItemPayload) {
        match item {
            item @ ThreadItemPayload::CommandExecution { .. } => {
                self.handle_command_execution_started_now(item);
            }
            item @ ThreadItemPayload::McpToolCall { .. } => {
                self.handle_mcp_tool_call_started_now(item);
            }
            item @ ThreadItemPayload::DynamicToolCall { .. } => {
                self.handle_dynamic_tool_item_now(item)
            }
            _ => {}
        }
    }

    pub(crate) fn handle_queued_item_completed_now(&mut self, item: ThreadItemPayload) {
        match item {
            item @ ThreadItemPayload::CommandExecution { .. } => {
                self.handle_command_execution_completed_now(item);
            }
            item @ ThreadItemPayload::FileChange { .. } => {
                self.handle_file_change_completed_now(item)
            }
            item @ ThreadItemPayload::McpToolCall { .. } => {
                self.handle_mcp_tool_call_completed_now(item)
            }
            item @ ThreadItemPayload::DynamicToolCall { .. } => {
                self.handle_dynamic_tool_item_now(item)
            }
            item @ ThreadItemPayload::SubAgentActivity { .. } => {
                self.handle_sub_agent_activity_now(item)
            }
            _ => {}
        }
    }
}
