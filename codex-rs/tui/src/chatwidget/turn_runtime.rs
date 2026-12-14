//! Agent turn lifecycle and runtime bookkeeping for `ChatWidget`.
//!
//! This module owns task start/completion state, runtime metrics, plan updates,
//! and completion metadata rendering.
//! Terminal errors retain live question drafts across queued input delivery.

use super::*;

const LEGACY_SAFETY_ACCESS_BLOCK_PREFIX: &str =
    "Invalid prompt: we've limited access to this content for safety reasons.";
const BIO_POLICY_SAFETY_ACCESS_BLOCK_PREFIX: &str =
    "This content was flagged for possible biological risk.";

pub(crate) fn is_bio_policy_error(message: &str) -> bool {
    is_safety_access_block_message(message)
        || serde_json::from_str::<serde_json::Value>(message).is_ok_and(|response| {
            response["error"]["code"].as_str() == Some("bio_policy")
                || response["error"]["message"]
                    .as_str()
                    .is_some_and(is_safety_access_block_message)
        })
}

fn is_safety_access_block_message(message: &str) -> bool {
    message.starts_with(LEGACY_SAFETY_ACCESS_BLOCK_PREFIX)
        || message.starts_with(BIO_POLICY_SAFETY_ACCESS_BLOCK_PREFIX)
        || message.starts_with("This request has been flagged for possible biological risk.")
}

impl ChatWidget {
    fn clear_guardian_review_status(&mut self) {
        self.status_state.pending_guardian_review_status.clear();
        if self.status_state.current_status.is_guardian_review() {
            let header = self
                .mcp_startup_status_header()
                .unwrap_or_else(|| String::from("Working"));
            self.set_status_header(header);
        }
    }

    /// Shutdown can arrive without a final turn event. Keep the last visible
    /// transcript while stopping the running indicator and sleep inhibition.
    pub(crate) fn finish_closed_turn(&mut self) {
        self.turn_lifecycle.finish();
        self.turn_lifecycle.admitted_turn_id = None;
        self.update_task_running_state();
        self.request_redraw();
    }

    /// Synchronize the bottom-pane "task running" indicator with the current lifecycles.
    ///
    /// The bottom pane only has one running flag, but this module treats it as a derived state of
    /// both the agent turn lifecycle and MCP startup lifecycle.
    pub(super) fn update_task_running_state(&mut self) {
        self.bottom_pane
            .set_persistent_turn(self.turn_lifecycle.is_persistent_turn());
        self.bottom_pane.set_task_running(
            self.turn_lifecycle.is_running_or_admitted()
                || self.review.is_review_mode
                || self.mcp_startup_status.is_some(),
        );
        if self.mcp_startup_status.is_some()
            && !self.turn_lifecycle.agent_turn_running
            && !self.review.is_review_mode
        {
            self.bottom_pane.hide_status_indicator();
        }
        self.refresh_status_surfaces();
    }

    pub(super) fn collect_runtime_metrics_delta(&mut self) {
        if let Some(delta) = self.session_telemetry.runtime_metrics_summary() {
            self.apply_runtime_metrics_delta(delta);
        }
    }

    pub(super) fn apply_runtime_metrics_delta(&mut self, delta: RuntimeMetricsSummary) {
        let should_log_timing = has_websocket_timing_metrics(delta);
        self.turn_runtime_metrics.merge(delta);
        if should_log_timing {
            self.log_websocket_timing_totals(delta);
        }
    }

    pub(super) fn log_websocket_timing_totals(&mut self, delta: RuntimeMetricsSummary) {
        if let Some(label) = history_cell::runtime_metrics_label(delta.responses_api_summary()) {
            self.add_plain_history_lines(vec![
                vec!["• ".dim(), format!("WebSocket timing: {label}").dark_gray()].into(),
            ]);
        }
    }

    pub(super) fn refresh_runtime_metrics(&mut self) {
        self.collect_runtime_metrics_delta();
    }

    // Raw reasoning uses the same flow as summarized reasoning

    pub(super) fn on_task_started(&mut self) {
        self.retire_year_recap();
        self.status_state.program_status_after_turn =
            crate::terminal_program_status::ProgramStatus::Idle;
        self.bottom_pane.dismiss_composer_sparkle();
        self.clear_context_compaction();
        if !self.input_queue.user_turn_pending_start {
            self.turn_lifecycle.persistent_turn =
                self.accepted_reasoning_effort() == Some(ReasoningEffortConfig::Persistent);
        }
        self.input_queue.user_turn_pending_start = false;
        self.reset_safety_buffering_for_turn_start();
        self.turn_lifecycle.start(Instant::now());
        self.transcript.reset_turn_flags();
        self.adaptive_chunking.reset();
        if self.plan_stream_controller.take().is_some() {
            self.request_pending_usage_output_insertion_after_stream_shutdown();
        }
        self.turn_runtime_metrics = RuntimeMetricsSummary::default();
        self.session_telemetry.reset_runtime_metrics();
        self.bottom_pane.clear_quit_shortcut_hint();
        self.quit_shortcut_expires_at = None;
        self.quit_shortcut_key = None;
        self.update_task_running_state();
        self.bottom_pane.ensure_status_indicator();
        self.bottom_pane.reset_status_timer(Duration::ZERO);
        self.status_state.retry_status_header = None;
        self.clear_active_hook_cell();
        self.status_state.pending_status_indicator_restore = false;
        self.bottom_pane
            .set_interrupt_hint_visible(/*visible*/ true);
        self.status_state.terminal_title_status_kind = TerminalTitleStatusKind::Working;
        if self.mcp_startup_status.is_none() || !self.status_header_is_mcp_startup_owned() {
            self.set_status_header(String::from("Working"));
        }
        self.reasoning_summary_parts.clear();
        self.reasoning_buffer.clear();
        self.reasoning_header = None;
        self.status_state.reasoning_item_id = None;
        self.status_state.reasoning_resume_turn_id = None;
        self.set_ambient_pet_notification(
            crate::pets::PetNotificationKind::Running,
            /*body*/ None,
        );
        self.request_redraw();
    }

    pub(super) fn on_replayed_task_started(&mut self, started_at: Option<i64>) {
        self.on_task_started();
        if let Some(started_at) = started_at {
            let elapsed_secs = chrono::Utc::now().timestamp().saturating_sub(started_at);
            self.bottom_pane.reset_status_timer(Duration::from_secs(
                elapsed_secs.try_into().unwrap_or_default(),
            ));
        }
    }

    pub(super) fn on_task_complete(
        &mut self,
        last_agent_message: Option<String>,
        completion: Option<history_cell::FinalMessageSeparator>,
        from_replay: bool,
    ) {
        if self.status_state.reasoning_resume_turn_id.is_some() {
            self.on_agent_reasoning_final();
        }
        self.input_queue.submit_pending_steers_after_interrupt = false;
        let sanitized_last_agent_message = last_agent_message.as_deref().map(|message| {
            parse_assistant_markdown(message, self.config.cwd.as_path()).visible_markdown
        });
        // For desktop notifications: prefer the notification payload, fall back to
        // the item-level copy source if present, otherwise send an empty string.
        let committed = self.transcript.committed_turn_response.take();
        let notification_response = sanitized_last_agent_message
            .as_ref()
            .filter(|message| !message.is_empty())
            .cloned()
            .or_else(|| committed.map(|(_, text)| text))
            .unwrap_or_default();
        // If a stream is currently active, finalize it.
        self.flush_answer_and_plan_streams();
        self.flush_interrupt_activity();
        self.finish_dynamic_activity();
        self.flush_unified_exec_wait_streak();
        self.flush_completed_tool_activity();
        if !from_replay {
            self.collect_runtime_metrics_delta();
        }
        let runtime_metrics = (!from_replay && !self.turn_runtime_metrics.is_empty())
            .then_some(self.turn_runtime_metrics);
        if let Some(completion) = completion {
            self.add_to_history(completion.with_runtime_metrics(runtime_metrics));
        } else if let Some(runtime_metrics) = runtime_metrics {
            self.add_to_history(history_cell::FinalMessageSeparator::new(
                /*elapsed_seconds*/ None,
                Some(runtime_metrics),
            ));
        }
        self.turn_runtime_metrics = RuntimeMetricsSummary::default();
        if !from_replay {
            self.request_status_line_branch_refresh();
            self.request_status_line_git_summary_refresh();
            self.refresh_thread_usage_after_turn();
        }
        // Mark task stopped and request redraw now that all content is in history.
        self.clear_context_compaction();
        self.status_state.pending_status_indicator_restore = false;
        self.status_state.reasoning_item_id = None;
        self.status_state.reasoning_resume_turn_id = None;
        self.reasoning_header = None;
        self.input_queue.user_turn_pending_start = false;
        self.clear_active_hook_cell();
        self.clear_guardian_review_status();
        self.turn_lifecycle.finish();
        self.status_state.program_status_after_turn = if from_replay {
            crate::terminal_program_status::ProgramStatus::Idle
        } else {
            crate::terminal_program_status::ProgramStatus::Done
        };
        self.clear_safety_buffering();
        self.update_task_running_state();
        self.clear_turn_command_state();
        if !from_replay {
            let body = Notification::agent_turn_preview(&notification_response);
            self.set_ambient_pet_notification(crate::pets::PetNotificationKind::Review, body);
        }
        self.request_redraw();

        let had_pending_steers = !self.input_queue.pending_steers.is_empty();
        self.refresh_pending_input_preview();

        if !from_replay && !self.has_queued_follow_up_messages() && !had_pending_steers {
            self.maybe_prompt_plan_implementation();
        }
        // Keep this flag for replayed completion events so a subsequent live TurnComplete can
        // still show the prompt once after thread switch replay.
        if !from_replay {
            self.transcript.saw_plan_item_this_turn = false;
        }
        if !from_replay {
            // Emit a notification only when the live agent is waiting for the user.
            if !self.maybe_send_next_queued_input()
                && self.can_notify_turn_complete(self.last_turn_id())
            {
                self.notify(Notification::AgentTurnComplete {
                    response: notification_response,
                });
            }
            self.maybe_show_pending_rate_limit_prompt();
        }
    }

    fn can_notify_turn_complete(&self, turn_id: Option<&str>) -> bool {
        !self
            .current_goal_status
            .as_ref()
            .is_some_and(GoalStatusState::is_active)
            && !turn_id.is_some_and(|id| self.should_hide_realtime_delegation(id))
    }

    pub(crate) fn finish_cloud_handoff(
        &mut self,
        active_turn: Option<&str>,
        latest_turn: Option<&str>,
    ) {
        let intercepted = self.intercepted_cloud_completion.take();
        if active_turn.is_none()
            && !self.maybe_send_next_queued_input()
            && let Some((id, Some(response))) = intercepted
            && latest_turn == Some(id.as_str())
            && self.can_notify_turn_complete(latest_turn)
        {
            self.notify(Notification::AgentTurnComplete { response });
        }
    }

    pub(super) fn maybe_prompt_plan_implementation(&mut self) {
        if !self.collaboration_modes_enabled() {
            return;
        }
        if self.has_queued_follow_up_messages() {
            return;
        }
        if self.active_mode_kind() != ModeKind::Plan {
            return;
        }
        if !self.transcript.saw_plan_item_this_turn {
            return;
        }
        if !self.bottom_pane.no_modal_or_popup_active() {
            return;
        }

        if matches!(
            self.rate_limit_switch_prompt,
            RateLimitSwitchPromptState::Pending
        ) {
            return;
        }

        self.open_plan_implementation_prompt();
    }

    pub(super) fn open_plan_implementation_prompt(&mut self) {
        let default_mask = collaboration_modes::default_mode_mask(self.model_catalog.as_ref());
        let context_usage_label = self.plan_implementation_context_usage_label();

        self.bottom_pane
            .show_selection_view(plan_implementation::selection_view_params(
                default_mask,
                self.transcript.latest_proposed_plan_markdown.as_deref(),
                context_usage_label.as_deref(),
            ));
        self.notify(Notification::PlanModePrompt {
            title: PLAN_IMPLEMENTATION_TITLE.to_string(),
        });
    }

    /// Returns a context-used label for the plan implementation prompt.
    ///
    /// The footer reports context remaining because it is ambient status, but
    /// this prompt is asking whether to discard prior conversation state before
    /// implementing a plan. Reporting used context makes the cleanup tradeoff
    /// explicit. A fully fresh or unknown context window returns no label so
    /// the clear-context option does not imply urgency without evidence.
    pub(super) fn plan_implementation_context_usage_label(&self) -> Option<String> {
        let info = self.token_info.as_ref()?;
        let percent = self.context_remaining_percent(info);

        let used_tokens = self.context_used_tokens(info, percent.is_some());
        if let Some(percent) = percent {
            let used_percent = 100 - percent.clamp(0, 100);
            if used_percent <= 0 {
                return None;
            }
            return Some(format!("{used_percent}% used"));
        }

        if let Some(tokens) = used_tokens
            && tokens > 0
        {
            return Some(format!("{} used", format_tokens_compact(tokens)));
        }

        None
    }

    pub(crate) fn has_unsent_input(&self) -> bool {
        !self.composer_is_empty()
            || self.has_undispatched_input()
            || self.pending_image_submission.is_some()
            || self.has_queued_follow_up_messages()
    }

    pub(crate) fn has_queued_follow_up_messages(&self) -> bool {
        self.input_queue.has_queued_follow_up_messages()
    }

    pub(super) fn handle_app_server_steer_rejected_error(
        &mut self,
        codex_error_info: &AppServerCodexErrorInfo,
    ) -> bool {
        matches!(
            codex_error_info,
            AppServerCodexErrorInfo::ActiveTurnNotSteerable { .. }
        ) && self.enqueue_rejected_steer()
    }

    /// Finalize any active exec as failed and stop/clear agent-turn UI state.
    ///
    /// This does not clear MCP startup tracking, because MCP startup can overlap with turn cleanup
    /// and should continue to drive the bottom-pane running indicator while it is in progress.
    pub(super) fn finalize_turn(&mut self) {
        self.flush_answer_and_plan_streams();
        self.flush_interrupt_activity();
        self.finish_dynamic_activity();
        if self.status_state.reasoning_resume_turn_id.is_some() {
            self.on_agent_reasoning_final();
        }
        self.status_state.reasoning_item_id = None;
        self.status_state.reasoning_resume_turn_id = None;
        self.reasoning_header = None;
        self.clear_context_compaction();
        self.clear_safety_buffering();
        self.safety_recourse = None;
        // Drop preview-only stream tail content on any termination path before
        // failed-cell finalization, so transient tail cells are never persisted.
        self.clear_active_stream_tail();
        // Ensure any spinner is replaced by a red ✗ and flushed into history.
        self.finalize_active_cell_as_failed();
        // Turn-scoped hook rows are transient live state; once the turn is over,
        // do not leave an orphaned running row behind if no matching completion
        // event arrived before cancellation.
        self.clear_active_hook_cell();
        // Reset running state and clear streaming buffers.
        self.input_queue.user_turn_pending_start = false;
        self.clear_guardian_review_status();
        self.turn_lifecycle.finish();
        self.status_state.program_status_after_turn = if self.thread_usage.replaying_turn_completion
        {
            crate::terminal_program_status::ProgramStatus::Idle
        } else {
            crate::terminal_program_status::ProgramStatus::Error
        };
        self.update_task_running_state();
        self.clear_turn_command_state();
        self.adaptive_chunking.reset();
        self.stream_controller = None;
        self.plan_stream_controller = None;
        self.request_pending_usage_output_insertion_after_stream_shutdown();
        self.status_state.pending_status_indicator_restore = false;
        self.safety_buffering_prompt = None;
        self.request_status_line_branch_refresh();
        self.request_status_line_git_summary_refresh();
        self.refresh_thread_usage_after_turn();
        self.maybe_show_pending_rate_limit_prompt();
    }

    fn clear_turn_command_state(&mut self) {
        self.transcript.missing_command_result |= !self.app_event_tx.view_focused()
            && self.running_commands.values().any(|cmd| cmd.ends_with_turn);
        self.running_commands.clear();
        self.suppressed_exec_calls.clear();
        self.last_unified_wait = None;
        self.unified_exec_wait_streak = None;
    }

    pub(super) fn on_server_overloaded_error(&mut self, message: String) {
        self.input_queue.submit_pending_steers_after_interrupt = false;
        self.finalize_turn();

        let message = if message.trim().is_empty() {
            "Codex is currently experiencing high load.".to_string()
        } else {
            message
        };

        self.add_to_history(history_cell::new_error_event(message));
        self.request_redraw();
        self.maybe_send_next_queued_input();
    }

    fn on_error(&mut self, message: String) {
        self.input_queue.submit_pending_steers_after_interrupt = false;
        self.finalize_turn();
        self.add_to_history(history_cell::new_error_event(message));
        self.set_ambient_pet_notification(
            crate::pets::PetNotificationKind::Failed,
            /*body*/ None,
        );
        self.request_redraw();

        // After an error ends the turn, try sending the next queued input.
        self.maybe_send_next_queued_input();
    }

    pub(crate) fn handle_turn_start_rejection(&mut self, message: String) -> bool {
        if !self.input_queue.user_turn_pending_start {
            return false;
        }
        self.on_error(message);
        true
    }

    pub(crate) fn cyber_policy_notice(&self) -> crate::daybreak::Notice {
        if !self.daybreak_account_eligible() || self.side_conversation_active() {
            return crate::daybreak::Notice::Apply;
        }
        let can_switch_model = !self.model_catalog.provider_may_have_changed()
            && !self.restrict_model_picker_to_luna_reserve();
        let model = self.selected_model();
        crate::daybreak::notice_for_setting(
            self.model_catalog.models(),
            &model,
            self.daybreak_enabled_for_model(&model),
            can_switch_model,
        )
    }

    pub(super) fn daybreak_refusal_action(
        &self,
        notice: &crate::daybreak::Notice,
    ) -> Option<SelectionItem> {
        use crate::daybreak::Notice;
        let thread_id = self.thread_id?;
        let (name, action): (String, SelectionAction) = match notice {
            Notice::Disabled => (
                "Enable Daybreak".into(),
                Box::new(move |tx| {
                    tx.send(AppEvent::PersistDaybreakSelection {
                        thread_id,
                        enabled: true,
                    })
                }),
            ),
            Notice::SwitchModel(model) => {
                let name = self.model_catalog.display_name(model);
                let model = model.clone();
                (
                    format!("Switch to {name} and enable Daybreak"),
                    Box::new(move |tx| {
                        tx.send(AppEvent::SwitchToDaybreakModel {
                            thread_id,
                            model: model.clone(),
                        })
                    }),
                )
            }
            Notice::Apply | Notice::Astra | Notice::Enabled => return None,
        };
        Some(SelectionItem {
            name,
            actions: vec![action],
            dismiss_on_select: true,
            ..Default::default()
        })
    }

    pub(super) fn on_cyber_policy_error(&mut self) {
        let notice = self.cyber_policy_notice();
        let action = self.daybreak_refusal_action(&notice);
        let title = if matches!(notice, crate::daybreak::Notice::SwitchModel(_)) {
            safety_recourse::SWITCH_MODEL_TITLE
        } else {
            "Turn on Daybreak for your next request?"
        };
        self.input_queue.submit_pending_steers_after_interrupt = false;
        self.finalize_turn();
        self.add_to_history(history_cell::new_cyber_policy_error_event(notice));
        if !self.thread_usage.replaying_turn_completion
            && !self.blocks_direct_input
            && let Some(action) = action
        {
            self.bottom_pane.show_selection_view(SelectionViewParams {
                title: Some(title.into()),
                items: vec![
                    action,
                    SelectionItem {
                        name: "Not now".into(),
                        dismiss_on_select: true,
                        ..Default::default()
                    },
                ],
                ..SelectionViewParams::picker()
            });
            self.defer_input_until_settings_applied();
        }
        self.request_redraw();

        // After an error ends the turn, try sending the next queued input.
        self.maybe_send_next_queued_input();
    }

    pub(super) fn on_rate_limit_error(&mut self, error_kind: RateLimitErrorKind, message: String) {
        self.invalidate_ordinary_usage_recovery();
        // on_error can drain queued input, before the asynchronous recovery read completes.
        self.input_queue.rate_limit_recovery_pending = self.has_chatgpt_account;
        let usage_limit_error = matches!(error_kind, RateLimitErrorKind::UsageLimit);
        let rate_limit_reached_type = self.codex_rate_limit_reached_type.map(|kind| {
            if usage_limit_error {
                match kind {
                    RateLimitReachedType::WorkspaceOwnerCreditsDepleted => {
                        RateLimitReachedType::WorkspaceOwnerUsageLimitReached
                    }
                    RateLimitReachedType::WorkspaceMemberCreditsDepleted => {
                        RateLimitReachedType::WorkspaceMemberUsageLimitReached
                    }
                    other => other,
                }
            } else {
                kind
            }
        });
        if self.codex_rate_limit_reached_type != rate_limit_reached_type {
            self.clear_backend_banner();
        }
        self.codex_rate_limit_reached_type = rate_limit_reached_type;
        // Keep owner remediation in history even when the optional backend banner is unavailable.
        let (message, nudge) = match rate_limit_reached_type {
            Some(RateLimitReachedType::WorkspaceOwnerCreditsDepleted) => (
                    "You're out of credits. Your workspace is out of credits. Add credits to continue using Codex."
                        .to_string(),
                    None,
            ),
            Some(RateLimitReachedType::WorkspaceOwnerUsageLimitReached) => (
                    "Usage limit reached. You've reached your usage limit. Increase your limits to continue using codex."
                        .to_string(),
                    None,
            ),
            Some(RateLimitReachedType::WorkspaceMemberCreditsDepleted) =>
                (message, Some(AddCreditsNudgeCreditType::Credits)),
            Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached) =>
                (message, Some(AddCreditsNudgeCreditType::UsageLimit)),
            Some(RateLimitReachedType::RateLimitReached) | None => (message, None),
        };
        self.on_error(message);
        if !self.has_applicable_backend_banner()
            && let Some(credit_type) = nudge
        {
            self.open_workspace_owner_nudge_prompt(credit_type);
        }
        if self.has_chatgpt_account {
            self.app_event_tx.send(AppEvent::RefreshRateLimits {
                origin: crate::app_event::RateLimitRefreshOrigin::Recovery,
            });
        }
    }

    pub(super) fn handle_non_retry_error(
        &mut self,
        message: String,
        codex_error_info: Option<AppServerCodexErrorInfo>,
    ) {
        if codex_error_info
            .as_ref()
            .is_some_and(|info| self.handle_app_server_steer_rejected_error(info))
        {
            return;
        }
        let question_drafts = if self.thread_usage.replaying_turn_completion {
            None
        } else {
            self.take_question_drafts()
        };
        if codex_error_info == Some(AppServerCodexErrorInfo::MisalignmentPolicyViolation) {
            self.on_misalignment_policy_violation();
        } else if codex_error_info
            .as_ref()
            .is_some_and(is_app_server_cyber_policy_error)
        {
            self.on_cyber_policy_error();
        } else if is_bio_policy_error(&message) {
            self.input_queue.submit_pending_steers_after_interrupt = false;
            self.finalize_turn();
            self.add_to_history(history_cell::new_safety_access_block_event());
            self.request_redraw();
            self.maybe_send_next_queued_input();
        } else if let Some(info) = codex_error_info
            .as_ref()
            .and_then(app_server_rate_limit_error_kind)
        {
            match info {
                RateLimitErrorKind::ServerOverloaded => self.on_server_overloaded_error(message),
                RateLimitErrorKind::UsageLimit | RateLimitErrorKind::Generic => {
                    self.on_rate_limit_error(info, message)
                }
            }
        } else {
            self.on_error(message);
        }
        if let Some(drafts) = question_drafts
            && !self.has_misalignment_policy_violation()
        {
            self.restore_question_drafts(&drafts);
            self.refresh_pending_input_preview();
            self.request_redraw();
        }
    }

    pub(super) fn on_warning(&mut self, message: impl Into<String>) {
        let message = message.into();
        if !self.warning_display_state.should_display(&message) {
            return;
        }
        self.add_to_history(history_cell::new_warning_event(message));
        self.request_redraw();
    }

    pub(super) fn on_app_server_model_verification(
        &mut self,
        verifications: &[AppServerModelVerification],
    ) {
        if verifications.contains(&AppServerModelVerification::TrustedAccessForCyber) {
            self.on_warning(TRUSTED_ACCESS_FOR_CYBER_VERIFICATION_WARNING);
        }
    }

    pub(super) fn on_plan_update(&mut self, update: UpdatePlanArgs) {
        self.transcript.saw_plan_update_this_turn = true;
        let total = update.plan.len();
        let completed = update
            .plan
            .iter()
            .filter(|item| match &item.status {
                StepStatus::Completed => true,
                StepStatus::Pending | StepStatus::InProgress => false,
            })
            .count();
        self.transcript.last_plan_progress = (total > 0).then_some((completed, total));
        self.refresh_status_surfaces();
        self.add_to_history(history_cell::new_plan_update(update));
    }
}
