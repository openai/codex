use super::*;

impl ChatWidget {
    pub(crate) fn set_awaiting_cloud_turn(&mut self, awaiting: bool) {
        // Live activity changes the queue gate but cannot settle the saved
        // items of a turn whose completion the attachment may have missed.
        if !matches!(
            self.pending_cloud_status,
            Some(PendingCloudStatus::CheckingIdle(..))
        ) {
            self.pending_cloud_status = awaiting.then_some(PendingCloudStatus::AwaitingTurn);
        }
    }

    // A fresh Cloud thread has no replay history, but each reply can still
    // refer to a different computer. Never reuse another item's controller.
    pub(super) fn uses_cloud_stream_keys(&self) -> bool {
        self.thread_params_mode == crate::ThreadParamsMode::Cloud
            || self.transcript.replayed_cloud_text.is_some()
    }

    fn on_keyed_agent_message_delta(&mut self, key: (String, String), delta: String) {
        if self.uses_cloud_stream_keys()
            && self.stream_controller.is_some()
            && self
                .transcript
                .active_streamed_agent_message
                .as_ref()
                .is_some_and(|active| active != &key)
        {
            self.flush_answer_stream_with_separator();
        }
        self.transcript.active_streamed_agent_message = Some(key);
        self.on_agent_message_delta(delta);
    }

    /// Returns whether the retained transcript needs an authoritative snapshot.
    pub(crate) fn apply_parked_notification(&mut self, notification: ServerNotification) -> bool {
        // A parked stream retains rendered rows while another backend owns the screen.
        let links = crate::markdown_render::preferences::DocumentLinks::for_session(
            self.thread_params_mode,
            self.local_settings.workspace_enabled(&self.config),
        );
        crate::markdown_render::preferences::with_document_links(links, || {
            self.handle_server_notification(notification, /*replay_kind*/ None);
        });
        std::mem::take(&mut self.transcript.missing_command_result)
    }

    pub(crate) fn handle_server_notification(
        &mut self,
        notification: ServerNotification,
        replay_kind: Option<ReplayKind>,
    ) {
        // A history page can overlap buffered events. Do not restart a settled
        // turn or finish a newer one. The latest completion can still fill in
        // missing final text and timing from a partial page.
        if replay_kind == Some(ReplayKind::ThreadSnapshot)
            && match &notification {
                ServerNotification::TurnStarted(n) => self.turn_lifecycle.is_settled(&n.turn.id),
                ServerNotification::TurnCompleted(n) => {
                    self.turn_lifecycle.is_settled(&n.turn.id)
                        && self.turn_lifecycle.question_status(&n.turn.id).is_none()
                }
                _ => false,
            }
        {
            return;
        }

        // Reject misrouted child updates before shared notification handling mutates parent state.
        if let ServerNotification::McpServerStatusUpdated(notification) = &notification
            && let (Some(notification_thread_id), Some(thread_id)) =
                (notification.thread_id.as_deref(), self.thread_id())
            && notification_thread_id != thread_id.to_string()
        {
            return;
        }

        if replay_kind != Some(ReplayKind::ResumeInitialMessages)
            && !self.recover_resumed_reasoning(&notification)
        {
            return;
        }
        let was_replaying_turn_completion = self.thread_usage.replaying_turn_completion;
        if replay_kind.is_some()
            || matches!(
                &notification,
                ServerNotification::TurnStarted(_) | ServerNotification::ItemStarted(_)
            )
        {
            self.dismiss_turn_welcome(replay_kind);
        }
        self.thread_usage.replaying_turn_completion = replay_kind.is_some();
        let from_replay = replay_kind.is_some();
        let is_resume_initial_replay =
            matches!(replay_kind, Some(ReplayKind::ResumeInitialMessages));
        // A rename or a goal refresh on resume says nothing about the pending retry.
        let preserve_retry_status = matches!(
            &notification,
            ServerNotification::Error(ErrorNotification {
                will_retry: true,
                ..
            }) | ServerNotification::ThreadNameUpdated(_)
                | ServerNotification::ThreadGoalCleared(_)
                | ServerNotification::ThreadGoalUpdated(
                    codex_app_server_protocol::ThreadGoalUpdatedNotification { turn_id: None, .. }
                )
        );
        if !is_resume_initial_replay && !preserve_retry_status {
            self.restore_retry_status_header_if_present();
        }
        match notification {
            ServerNotification::McpServerOauthLoginCompleted(notification) => {
                if notification.success {
                    self.add_info_message(
                        format!("Signed in to {}.", notification.name),
                        /*hint*/ None,
                    );
                } else {
                    self.add_error_message(
                        notification
                            .error
                            .unwrap_or_else(|| "MCP sign-in failed.".to_string()),
                    );
                }
            }
            ServerNotification::ThreadTokenUsageUpdated(notification) => {
                self.set_token_info(Some(token_usage_info_from_app_server(
                    notification.token_usage,
                )));
            }
            ServerNotification::ThreadNameUpdated(notification) => {
                match ThreadId::from_string(&notification.thread_id) {
                    Ok(thread_id) => {
                        self.on_thread_name_updated(thread_id, notification.thread_name)
                    }
                    Err(err) => {
                        tracing::warn!(
                            thread_id = notification.thread_id,
                            error = %err,
                            "ignoring app-server ThreadNameUpdated with invalid thread_id"
                        );
                    }
                }
            }
            ServerNotification::ThreadGoalUpdated(notification) => {
                self.on_thread_goal_updated(notification.goal, notification.turn_id);
            }
            ServerNotification::ThreadGoalCleared(notification) => {
                self.on_thread_goal_cleared(notification.thread_id.as_str());
            }
            ServerNotification::ThreadSettingsUpdated(notification) => {
                self.apply_thread_settings(notification, replay_kind);
            }
            ServerNotification::ThreadStatusChanged(notification) => {
                // Idle has no turn ID. Only retire activity restored from history;
                // a newer live turn must finish through its own completion event.
                if notification.status == codex_app_server_protocol::ThreadStatus::Idle
                    && self.turn_lifecycle.agent_turn_running
                    && self.turn_lifecycle.running_from_history
                {
                    self.turn_lifecycle.elapsed_at_idle = self
                        .turn_lifecycle
                        .last_turn_id
                        .clone()
                        .zip(self.bottom_pane.status_elapsed());
                    self.reset_review_mode();
                    self.flush_interrupt_activity();
                    self.finish_mcp_calls();
                    // Computer actions live in the active cell instead of a shared MCP group.
                    if let Some(computer) = self.transcript.active_cell.as_mut().and_then(|cell| {
                        cell.as_any_mut()
                            .downcast_mut::<history_cell::ComputerActivityCell>()
                    }) {
                        computer.mark_failed();
                    }
                    self.flush_completed_tool_activity();
                    self.turn_lifecycle.finish();
                    self.update_task_running_state();
                    self.request_redraw();
                }
            }
            ServerNotification::TurnStarted(notification) => {
                // Recovery can intercept the previous completion while this start is buffered.
                // Finish that reply before the turn reset clears its item key.
                if self.uses_cloud_stream_keys()
                    && self
                        .transcript
                        .active_streamed_agent_message
                        .as_ref()
                        .is_some_and(|(turn, _)| *turn != notification.turn.id)
                {
                    self.flush_answer_stream_with_separator();
                }
                if replay_kind.is_none() {
                    self.set_awaiting_cloud_turn(/*awaiting*/ false);
                }
                self.turn_lifecycle.has_turn_history = true;
                if self
                    .bottom_pane
                    .dismiss_view_by_id(safety_recourse::VIEW_ID)
                    && self.bottom_pane.no_modal_or_popup_active()
                {
                    self.on_modal_or_popup_closed();
                }
                self.safety_recourse = None;
                if from_replay {
                    self.restore_realtime_transcripts_before_turn(&notification.turn.id);
                } else {
                    self.anchor_realtime_transcripts_before_turn(&notification.turn.id);
                }
                if replay_kind.is_none() {
                    self.clear_misalignment_for_new_turn(
                        &notification.turn.id,
                        MisalignmentTurnSource::ServerNotification,
                    );
                }
                if let Some(editor) = &mut self.bottom_pane.questions {
                    editor.expire_before_turn(&notification.turn.id);
                }
                self.turn_lifecycle.record_question_turn(&notification.turn);
                self.turn_lifecycle.last_turn_id = Some(notification.turn.id);
                self.last_non_retry_error = None;
                if !matches!(replay_kind, Some(ReplayKind::ResumeInitialMessages)) {
                    self.warning_display_state.startup_complete = true;
                    if from_replay {
                        self.on_replayed_task_started(notification.turn.started_at);
                    } else {
                        self.on_task_started();
                        if self.turn_lifecycle.admitted_turn_id == self.turn_lifecycle.last_turn_id
                        {
                            self.turn_lifecycle.admitted_turn_id = None;
                        }
                    }
                }
            }
            ServerNotification::TurnCompleted(notification) => {
                if replay_kind.is_none()
                    && !matches!(&self.pending_cloud_status, Some(PendingCloudStatus::CheckingIdle(turn_id, _)) if turn_id != &notification.turn.id)
                {
                    self.pending_cloud_status = None;
                }
                self.restore_realtime_transcripts_before_turn(&notification.turn.id);
                if replay_kind == Some(ReplayKind::ThreadSnapshot)
                    || self.last_turn_id() == Some(notification.turn.id.as_str())
                {
                    self.turn_lifecycle
                        .record_question_completion(&notification.turn);
                }
                // The saved editor is detached. Retire any buffered pages that
                // arrived before their terminal boundary, not a newer turn's.
                if replay_kind == Some(ReplayKind::ThreadSnapshot)
                    && notification.turn.status != TurnStatus::InProgress
                    && self
                        .turn_lifecycle
                        .question_status(&notification.turn.id)
                        .is_some()
                {
                    self.retire_questions();
                }
                self.handle_turn_completed_notification(notification, replay_kind);
            }
            ServerNotification::ItemStarted(notification) => {
                self.handle_item_started_notification(notification, replay_kind);
            }
            ServerNotification::McpToolCallProgress(progress) => {
                self.handle_mcp_progress_now(progress);
            }
            ServerNotification::ItemCompleted(notification) => {
                self.handle_item_completed_notification(notification, replay_kind);
            }
            ServerNotification::AgentMessageDelta(notification) => {
                self.restore_realtime_transcripts_before_turn(&notification.turn_id);
                if !self
                    .transcript
                    .has_replayed_cloud_text(&notification.turn_id, &notification.item_id)
                    && !self.is_realtime_delegated_reasoning_turn(&notification.turn_id)
                    && (from_replay
                        || !self.is_realtime_delegated_agent_item(
                            &notification.turn_id,
                            &notification.item_id,
                        ))
                {
                    self.on_keyed_agent_message_delta(
                        (notification.turn_id, notification.item_id),
                        notification.delta,
                    );
                }
            }
            ServerNotification::PlanDelta(notification) => {
                self.restore_realtime_transcripts_before_turn(&notification.turn_id);
                self.on_plan_delta(notification.delta);
            }
            ServerNotification::ReasoningSummaryTextDelta(notification) => {
                if !self.is_realtime_delegated_reasoning_item(
                    &notification.turn_id,
                    &notification.item_id,
                ) && self.status_state.reasoning_item_id.as_deref()
                    == Some(&notification.item_id)
                {
                    self.on_agent_reasoning_delta(notification.delta);
                }
            }
            ServerNotification::ReasoningTextDelta(notification) => {
                if self.config.show_raw_agent_reasoning
                    && !self.is_realtime_delegated_reasoning_item(
                        &notification.turn_id,
                        &notification.item_id,
                    )
                    && self.status_state.reasoning_item_id.as_deref() == Some(&notification.item_id)
                {
                    self.on_agent_reasoning_delta(notification.delta);
                }
            }
            ServerNotification::ReasoningSummaryPartAdded(notification) => {
                if !self.is_realtime_delegated_reasoning_item(
                    &notification.turn_id,
                    &notification.item_id,
                ) && self.status_state.reasoning_item_id.as_deref()
                    == Some(&notification.item_id)
                {
                    self.on_reasoning_section_break();
                }
            }
            ServerNotification::TerminalInteraction(notification) => {
                self.on_terminal_interaction(notification.process_id, notification.stdin)
            }
            ServerNotification::CommandExecutionOutputDelta(notification) => {
                self.on_exec_command_output_delta(&notification.item_id, &notification.delta);
            }
            ServerNotification::FileChangeOutputDelta(notification) => {
                self.on_patch_apply_output_delta(notification.item_id, notification.delta);
            }
            ServerNotification::TurnDiffUpdated(notification) => {
                self.on_turn_diff(notification.diff)
            }
            ServerNotification::TurnPlanUpdated(notification) => {
                self.on_plan_update(UpdatePlanArgs {
                    explanation: notification.explanation,
                    plan: notification
                        .plan
                        .into_iter()
                        .map(|step| UpdatePlanItemArg {
                            step: step.step,
                            status: match step.status {
                                TurnPlanStepStatus::Pending => UpdatePlanItemStatus::Pending,
                                TurnPlanStepStatus::InProgress => UpdatePlanItemStatus::InProgress,
                                TurnPlanStepStatus::Completed => UpdatePlanItemStatus::Completed,
                            },
                        })
                        .collect(),
                })
            }
            ServerNotification::HookStarted(notification) => {
                self.on_hook_started(notification.run);
            }
            ServerNotification::HookCompleted(notification) => {
                self.on_hook_completed(notification.run);
            }
            ServerNotification::Error(notification) => {
                if notification.will_retry {
                    if !from_replay {
                        let error = notification.error;
                        let message =
                            if let Some(AppServerCodexErrorInfo::ResponseStreamDisconnected {
                                http_status_code: Some(429),
                            }) = error.codex_error_info
                                && let Some(attempt) =
                                    error.message.strip_prefix("Reconnecting... ")
                            {
                                format!("Server is busy, reconnecting {attempt}")
                            } else {
                                error.message
                            };
                        self.on_stream_error(message, error.additional_details);
                    }
                } else if from_replay || !safety_recourse::defer_error(self, &notification) {
                    // Drafts are restored after replay. A rejected steer leaves the turn running.
                    if !matches!(
                        notification.error.codex_error_info,
                        Some(AppServerCodexErrorInfo::ActiveTurnNotSteerable { .. })
                    ) {
                        self.turn_lifecycle
                            .fail_question_turn(&notification.turn_id);
                        if !from_replay && self.owns_questions(&notification.turn_id) {
                            self.retire_questions();
                        }
                    }
                    self.last_non_retry_error = Some((
                        notification.turn_id.clone(),
                        notification.error.message.clone(),
                    ));
                    if !from_replay
                        && notification.error.codex_error_info
                            == Some(AppServerCodexErrorInfo::MisalignmentPolicyViolation)
                    {
                        self.on_misalignment_error(
                            Some(notification.turn_id),
                            notification.error.misalignment,
                        );
                    } else {
                        self.handle_non_retry_error(
                            notification.error.message,
                            notification.error.codex_error_info,
                        );
                    }
                }
            }
            ServerNotification::SkillsChanged(_) => {
                self.refresh_skills_for_current_cwd(/*force_reload*/ true);
            }
            ServerNotification::ModelListChanged(_) | ServerNotification::ModelRerouted(_) => {}
            ServerNotification::ModelVerification(notification) => {
                self.on_app_server_model_verification(&notification.verifications)
            }
            ServerNotification::ModelSafetyBufferingUpdated(notification) => {
                self.on_model_safety_buffering_updated(notification, replay_kind)
            }
            ServerNotification::TurnModerationMetadata(notification) => {
                if !from_replay {
                    safety_recourse::on_metadata(self, notification);
                }
            }
            ServerNotification::AuthRecoveryStarted(notification) => {
                self.add_info_message(notification.message, /*hint*/ None)
            }
            ServerNotification::AuthRecoveryCompleted(notification) => {
                self.add_plain_history_lines(vec![
                    vec!["✓ ".green(), notification.message.into()].into(),
                ]);
            }
            ServerNotification::Warning(notification) => {
                if self.warning_display_state.startup_complete {
                    self.on_warning(notification.message);
                } else if self
                    .warning_display_state
                    .should_display(&notification.message)
                {
                    // Unstable-feature and skill-budget notices arrive as ordinary warnings.
                    // Coalesce initialization diagnostics by lifecycle, not message wording.
                    // Both startup and runtime warnings retain details in the transcript.
                    self.add_to_history(history_cell::StartupWarningsCell::new(vec![
                        notification.message,
                    ]));
                    self.request_redraw();
                }
            }
            ServerNotification::GuardianWarning(notification) => {
                if !notification
                    .message
                    .starts_with("Automatic approval review approved (")
                {
                    self.on_warning(notification.message);
                }
            }
            ServerNotification::StrictReviewRequired(_) => {
                self.app_event_tx.send(AppEvent::InsertHistoryCell(Box::new(
                    history_cell::new_warning_event(
                        "This request requires additional safety checks, some tool calls might take extra time"
                            .to_string(),
                    ),
                )));
                self.request_redraw();
            }
            ServerNotification::DeprecationNotice(notification) => {
                self.on_deprecation_notice(notification.summary, notification.details)
            }
            ServerNotification::ConfigWarning(notification) => {
                let message = notification
                    .details
                    .map(|details| format!("{}: {details}", notification.summary))
                    .unwrap_or(notification.summary);
                if self.warning_display_state.startup_complete {
                    self.on_warning(message);
                } else if self.warning_display_state.should_display(&message) {
                    self.warning_display_state
                        .startup_config_warnings
                        .insert(message.clone());
                    self.add_to_history(history_cell::StartupWarningsCell::new(vec![message]));
                    self.request_redraw();
                }
            }
            ServerNotification::McpServerStatusUpdated(notification) => {
                self.on_mcp_server_status_updated(notification)
            }
            ServerNotification::ItemGuardianApprovalReviewStarted(notification) => {
                self.on_guardian_review_notification(
                    notification.review_id,
                    notification.turn_id,
                    notification.started_at_ms,
                    notification.review,
                    /*completion*/ None,
                    notification.action,
                );
            }
            ServerNotification::ItemGuardianApprovalReviewCompleted(notification) => {
                self.on_guardian_review_notification(
                    notification.review_id,
                    notification.turn_id,
                    notification.started_at_ms,
                    notification.review,
                    Some((notification.completed_at_ms, notification.decision_source)),
                    notification.action,
                );
            }
            ServerNotification::ThreadClosed(_) => {
                if !from_replay {
                    self.on_shutdown_complete();
                }
            }
            // Before we attach this call, a shared daemon can still be
            // broadcasting the previous terminal's call on this thread.
            ServerNotification::ThreadRealtimeStarted(_)
            | ServerNotification::ThreadRealtimeTranscriptDelta(_)
            | ServerNotification::ThreadRealtimeTranscriptDone(_)
            | ServerNotification::ThreadRealtimeError(_)
            | ServerNotification::ThreadRealtimeClosed(_)
                if self.realtime_conversation.startup_abort.is_some() => {}
            ServerNotification::ThreadRealtimeStarted(_) => {
                if !from_replay {
                    self.on_realtime_conversation_started();
                }
            }
            ServerNotification::ThreadRealtimeTranscriptDelta(notification) => {
                if !from_replay {
                    self.on_realtime_transcript_delta(notification.role, notification.delta);
                }
            }
            ServerNotification::ThreadRealtimeTranscriptDone(notification) => {
                if !from_replay {
                    self.on_realtime_transcript_done(notification.role, notification.text);
                }
            }
            ServerNotification::ThreadRealtimeError(notification) => {
                if !from_replay {
                    self.on_realtime_error(notification.message, RealtimeFailureCause::Backend);
                }
            }
            ServerNotification::ThreadRealtimeClosed(notification) => {
                if !from_replay {
                    self.on_realtime_conversation_closed(notification.reason);
                }
            }
            ServerNotification::ServerRequestResolved(_)
            | ServerNotification::AccountUpdated(_)
            | ServerNotification::GatewayOAuthChanged(_)
            | ServerNotification::AccountRateLimitsUpdated(_)
            | ServerNotification::ThreadStarted(_)
            | ServerNotification::ThreadReadStateChanged(_)
            | ServerNotification::ThreadSectionChanged(_)
            | ServerNotification::ThreadReverted(_)
            | ServerNotification::ThreadQueueChanged(_)
            | ServerNotification::ThreadPredictionUpdated(_)
            | ServerNotification::ThreadArchived(_)
            | ServerNotification::ThreadDeleted(_)
            | ServerNotification::ThreadUnarchived(_)
            | ServerNotification::ThreadAttachmentUpdated(_)
            | ServerNotification::RawResponseItemCompleted(_)
            | ServerNotification::RawResponseCompleted(_)
            | ServerNotification::CommandExecOutputDelta(_)
            | ServerNotification::ProcessOutputDelta(_)
            | ServerNotification::ProcessExited(_)
            | ServerNotification::ThreadSampleTextDelta(_)
            | ServerNotification::McpServerEventStream(_)
            | ServerNotification::FileChangePatchUpdated(_)
            | ServerNotification::AppListUpdated(_)
            | ServerNotification::EnvironmentConnected(_)
            | ServerNotification::EnvironmentDisconnected(_)
            | ServerNotification::RemoteControlStatusChanged(_)
            | ServerNotification::ExternalAgentConfigImportProgress(_)
            | ServerNotification::ExternalAgentConfigImportCompleted(_)
            | ServerNotification::FsChanged(_)
            | ServerNotification::ThreadSearchPartial(_)
            | ServerNotification::FuzzyFileSearchSessionUpdated(_)
            | ServerNotification::FuzzyFileSearchSessionCompleted(_)
            | ServerNotification::ThreadRealtimeSdp(_)
            | ServerNotification::ThreadRealtimeItemAdded(_)
            | ServerNotification::ThreadRealtimeItemStarted(_)
            | ServerNotification::ThreadRealtimeItemTranscriptDelta(_)
            | ServerNotification::ThreadRealtimeItemCompleted(_)
            | ServerNotification::ThreadRealtimeOutputAudioDelta(_)
            | ServerNotification::WindowsWorldWritableWarning(_)
            | ServerNotification::WindowsSandboxSetupCompleted(_)
            | ServerNotification::AccountLoginCompleted(_)
            | ServerNotification::ProjectChanged(_)
            | ServerNotification::ThreadProjectUpdated(_) => {}
            ServerNotification::ContextCompacted(_) => {}
        }
        // Tool and hook activity can recreate a hidden row with its default
        // heading. Restore the selected status before that row is rendered.
        if self
            .bottom_pane
            .status_widget()
            .is_some_and(|status| status.header() != self.status_state.current_status.header)
        {
            self.bottom_pane.update_status(
                self.status_state.current_status.header.clone(),
                self.status_state.current_status.details.clone(),
                StatusDetailsCapitalization::Preserve,
                self.status_state.current_status.details_max_lines,
            );
        }
        self.thread_usage.replaying_turn_completion = was_replaying_turn_completion;
    }

    pub(super) fn handle_turn_completed_notification(
        &mut self,
        notification: TurnCompletedNotification,
        replay_kind: Option<ReplayKind>,
    ) {
        if replay_kind.is_none()
            && notification.turn.status != TurnStatus::InProgress
            && self.turn_lifecycle.admitted_turn_id.as_deref()
                == Some(notification.turn.id.as_str())
        {
            self.turn_lifecycle.admitted_turn_id = None;
        }
        // User-message dedupe only suppresses the app-server echo of a prompt
        // this TUI already rendered locally. Once that turn ends, another
        // client can submit the same text and it still needs its own user cell.
        self.last_rendered_user_message_display = None;
        let finish_questions = replay_kind.is_none() && self.owns_questions(&notification.turn.id);
        if matches!(
            notification.turn.status,
            TurnStatus::Interrupted | TurnStatus::Failed
        ) {
            if finish_questions {
                self.retire_questions();
            }
            self.turn_lifecycle.defer_completion(&notification.turn);
        }
        let live_turn =
            replay_kind.is_none() && self.last_turn_id() == Some(notification.turn.id.as_str());
        let mut recourse = self.safety_recourse.take_if(|_| live_turn);
        let was_replaying_turn_completion = self.thread_usage.replaying_turn_completion;
        self.thread_usage.replaying_turn_completion = replay_kind.is_some();
        let previous_completion = self
            .turn_lifecycle
            .completing_turn_id
            .replace(notification.turn.id.clone());
        // A transport gap can omit item/completed for a tool already on screen.
        // Finish its existing row before processing the turn's final answer.
        if replay_kind.is_none() && notification.turn.status != TurnStatus::InProgress {
            for item in notification.turn.item_payloads() {
                if let ThreadItemPayload::CommandExecution { id, status, .. } = item
                    && *status != codex_app_server_protocol::CommandExecutionStatus::InProgress
                    && self.running_commands.contains_key(id)
                    && !self.interrupts.has_item_completion(id)
                {
                    self.on_command_execution_completed(item.clone());
                } else if self.completes_pending_mcp_call(item, &notification.turn.id) {
                    self.on_mcp_tool_call_completed(item.clone());
                }
            }
        }
        match notification.turn.status {
            TurnStatus::Completed => {
                let last_agent_message = final_agent_message(
                    &notification.turn,
                    self.is_realtime_delegated_reasoning_turn(&notification.turn.id),
                );
                if let Some((item, _)) = last_agent_message
                    && needs_agent_message(
                        self.transcript.last_completed_agent_message.as_ref(),
                        &notification.turn.id,
                        item,
                    )
                {
                    self.handle_thread_item(
                        item.clone(),
                        notification.turn.id.clone(),
                        replay_kind
                            .map_or(ThreadItemRenderSource::Live, ThreadItemRenderSource::Replay),
                    );
                }
                if replay_kind.is_none()
                    && let Some((item, _)) = last_agent_message
                {
                    self.speak_completed_realtime_delegation(&notification.turn.id, item);
                }
                if finish_questions {
                    self.finish_async_questions(&notification.turn.id);
                }
                self.last_non_retry_error = None;
                self.flush_generated_images(&notification.turn.id);
                let completion = self.completion_cell(&notification.turn, replay_kind);
                self.on_task_complete(
                    last_agent_message.map(|(_, text)| text.to_owned()),
                    completion,
                    replay_kind.is_some(),
                );
            }
            TurnStatus::Interrupted => {
                self.last_non_retry_error = None;
                self.flush_generated_images(&notification.turn.id);
                let reason = if self
                    .turn_lifecycle
                    .take_budget_limited(notification.turn.id.as_str())
                {
                    TurnAbortReason::BudgetLimited
                } else {
                    TurnAbortReason::Interrupted
                };
                self.on_interrupted_server_turn(reason, &notification.turn.id);
            }
            TurnStatus::Failed => {
                self.flush_generated_images(&notification.turn.id);
                let error = notification
                    .turn
                    .error
                    .or_else(|| recourse.as_mut()?.deferred_error.take());
                if let Some(error) = error {
                    if replay_kind.is_none()
                        && error.codex_error_info
                            == Some(AppServerCodexErrorInfo::MisalignmentPolicyViolation)
                    {
                        self.on_misalignment_error(
                            Some(notification.turn.id.clone()),
                            error.misalignment,
                        );
                        self.last_non_retry_error = None;
                    } else if safety_recourse::render_failure(self, recourse, &error) {
                        self.last_non_retry_error = None;
                    } else if self.last_non_retry_error.as_ref()
                        == Some(&(notification.turn.id.clone(), error.message.clone()))
                    {
                        self.last_non_retry_error = None;
                        if replay_kind.is_none() {
                            if !self.input_queue.user_turn_pending_start {
                                self.update_task_running_state();
                            }
                            self.maybe_send_next_queued_input();
                        }
                    } else {
                        self.handle_non_retry_error(error.message, error.codex_error_info);
                    }
                } else {
                    self.last_non_retry_error = None;
                    self.finalize_turn();
                    self.request_redraw();
                    self.maybe_send_next_queued_input();
                }
            }
            TurnStatus::InProgress => {}
        }
        if replay_kind.is_none() {
            self.finish_realtime_turn(&notification.turn.id);
        }
        self.turn_lifecycle.completing_turn_id = previous_completion;
        self.thread_usage.replaying_turn_completion = was_replaying_turn_completion;
    }

    fn handle_item_started_notification(
        &mut self,
        notification: ItemStartedNotification,
        replay_kind: Option<ReplayKind>,
    ) {
        self.restore_realtime_transcripts_before_turn(&notification.turn_id);
        match notification.item.payload {
            ThreadItemPayload::UserMessage {
                content, client_id, ..
            } if replay_kind.is_none() => {
                self.hold_cloud_steer_retry(&notification.turn_id, client_id.as_deref());
                self.note_realtime_user_item_started(&notification.turn_id, &content);
            }
            ThreadItemPayload::UserMessage { content, .. }
                if realtime::realtime_delegation_input(&content).is_some() =>
            {
                self.remember_realtime_delegated_reasoning_turn(&notification.turn_id);
            }
            ThreadItemPayload::AgentMessage {
                id,
                text,
                questions,
                file_environment,
                ..
            } => {
                let delegated = replay_kind.is_none()
                    && self.is_realtime_delegated_agent_item(&notification.turn_id, &id);
                // Some streams carry their first text on item/started. Async questions
                // render with their choices on completion.
                if delegated
                    || self.is_realtime_delegated_reasoning_turn(&notification.turn_id)
                    || self
                        .transcript
                        .has_replayed_cloud_text(&notification.turn_id, &id)
                    || questions.is_some()
                {
                    return;
                }
                let key = (notification.turn_id, id);
                if self.thread_params_mode == crate::ThreadParamsMode::Cloud
                    && let Some(environment) = file_environment
                {
                    self.transcript
                        .file_environment(key.clone())
                        .get_or_init(|| environment);
                }
                if text.is_empty() {
                    return;
                }
                // A tool can interrupt this item and cause a second start before completion.
                if self.transcript.active_streamed_agent_message.as_ref() != Some(&key)
                    && self.transcript.last_flushed_agent_message.as_ref() != Some(&key)
                {
                    // ItemStarted carries initial text, even when history already restored it.
                    let prefix = self
                        .transcript
                        .unfinished_cloud_source(&key.0, &key.1)
                        .unwrap_or_default();
                    if let Some(suffix) = text.strip_prefix(prefix)
                        && !suffix.is_empty()
                    {
                        self.on_keyed_agent_message_delta(key, suffix.to_owned());
                    }
                }
            }
            ThreadItemPayload::Reasoning {
                id,
                summary,
                content,
            } => {
                if replay_kind.is_none()
                    && !self.is_realtime_delegated_reasoning_turn(&notification.turn_id)
                {
                    // A later voice handoff can steer this turn without making an
                    // already-started typed reasoning item private.
                    self.remember_typed_reasoning_item(notification.turn_id.clone(), &id);
                }
                if !matches!(replay_kind, Some(ReplayKind::ResumeInitialMessages))
                    && !self.is_realtime_delegated_reasoning_item(&notification.turn_id, &id)
                    && self.status_state.reasoning_item_id.as_ref() != Some(&id)
                {
                    self.on_reasoning_item_started(id);
                    self.replace_reasoning_parts(summary, content);
                }
            }
            ThreadItemPayload::Sleep(item)
                if !matches!(replay_kind, Some(ReplayKind::ResumeInitialMessages)) =>
            {
                self.turn_lifecycle.sleep_item_id = Some(item.id);
                self.refresh_goal_status_indicator_for_time_tick();
            }
            ThreadItemPayload::ContextCompaction { id }
                if !matches!(replay_kind, Some(ReplayKind::ResumeInitialMessages)) =>
            {
                // Buffered starts reconstruct an in-flight compaction when switching tasks.
                let elapsed = if replay_kind == Some(ReplayKind::ThreadSnapshot) {
                    let elapsed_ms = chrono::Utc::now()
                        .timestamp_millis()
                        .saturating_sub(notification.started_at_ms)
                        .max(0);
                    Duration::from_millis(elapsed_ms as u64)
                } else {
                    Duration::ZERO
                };
                self.on_context_compaction_started(id, elapsed);
            }
            item @ ThreadItemPayload::CommandExecution { .. } => {
                // Buffered notifications were received from this thread's live subscription.
                self.on_command_execution_started(item, ThreadItemRenderSource::Live)
            }
            ThreadItemPayload::FileChange { id: _, changes, .. } => {
                self.on_patch_apply_begin(changes);
            }
            item @ ThreadItemPayload::McpToolCall { .. } => {
                self.on_mcp_tool_call_started(item, notification.turn_id)
            }
            item @ ThreadItemPayload::DynamicToolCall { .. } => self.on_dynamic_tool_item(item),
            ThreadItemPayload::WebSearch(item) => {
                self.on_web_search_begin(item.id);
            }
            ThreadItemPayload::ImageGeneration(_) => {
                self.on_image_generation_begin();
            }
            ThreadItemPayload::CollabAgentToolCall {
                id,
                tool,
                status,
                sender_thread_id,
                receiver_thread_ids,
                prompt,
                model,
                reasoning_effort,
                agents_states,
            } => self.on_collab_agent_tool_call(ThreadItemPayload::CollabAgentToolCall {
                id,
                tool,
                status,
                sender_thread_id,
                receiver_thread_ids,
                prompt,
                model,
                reasoning_effort,
                agents_states,
            }),
            ThreadItemPayload::EnteredReviewMode { review, .. } if replay_kind.is_none() => {
                self.enter_review_mode_with_hint(review, /*from_replay*/ false);
            }
            _ => {}
        }
    }

    fn handle_item_completed_notification(
        &mut self,
        notification: ItemCompletedNotification,
        replay_kind: Option<ReplayKind>,
    ) {
        self.restore_realtime_transcripts_before_turn(&notification.turn_id);
        if replay_kind.is_none()
            && self.is_realtime_delegated_reasoning_turn(&notification.turn_id)
            && realtime::is_private_realtime_agent_item(&notification.item.payload)
            && !matches!(&notification.item.payload, ThreadItemPayload::AgentMessage { id, .. } | ThreadItemPayload::Reasoning { id, .. }
            if matches!(
                self.realtime_conversation.agent_items.get(&(notification.turn_id.clone(), id.clone())),
                Some(realtime::RealtimeAgentItemOrigin::Typed)
            ))
        {
            return;
        }
        // Buffered items can introduce questions only while their turn is still open.
        if replay_kind == Some(ReplayKind::ThreadSnapshot)
            && !self.turn_lifecycle.is_settled(&notification.turn_id)
            && let ThreadItemPayload::AgentMessage {
                id,
                questions: Some(questions),
                ..
            } = &notification.item.payload
        {
            self.add_async_questions(id, questions);
        }
        if replay_kind.is_none()
            && let ThreadItemPayload::Reasoning { id, .. } = &notification.item.payload
            && self.status_state.reasoning_item_id.as_ref() != Some(id)
        {
            return;
        }
        let was_finished =
            std::mem::replace(&mut self.transcript.recording_finished_cloud_text, true);
        match notification.item.payload {
            ThreadItemPayload::Sleep(item)
                if self.turn_lifecycle.sleep_item_id.as_ref() == Some(&item.id) =>
            {
                self.turn_lifecycle.sleep_item_id = None;
                self.refresh_goal_status_indicator_for_time_tick();
            }
            item @ ThreadItemPayload::CommandExecution { .. } => {
                self.on_command_execution_completed(item)
            }
            item => self.handle_thread_item(
                item,
                notification.turn_id,
                replay_kind.map_or(ThreadItemRenderSource::Live, ThreadItemRenderSource::Replay),
            ),
        }
        self.transcript.recording_finished_cloud_text = was_finished;
    }
}

/// Select the final reply that can be displayed when streaming events were missed.
pub(crate) fn final_agent_message(
    turn: &Turn,
    realtime_delegated: bool,
) -> Option<(&ThreadItemPayload, &str)> {
    turn.item_payloads().rev().find_map(|item| match item {
        ThreadItemPayload::AgentMessage {
            text,
            phase: Some(MessagePhase::FinalAnswer) | None,
            ..
        } if !realtime_delegated || !realtime::is_private_realtime_agent_item(item) => {
            Some((item, text.as_str()))
        }
        _ => None,
    })
}

fn needs_agent_message(
    last: Option<&(String, String)>,
    turn: &str,
    item: &ThreadItemPayload,
) -> bool {
    last.is_none_or(|(turn_id, item_id)| turn_id != turn || item_id != item.id())
}
