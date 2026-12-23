use super::thread_input::can_accept_direct_input;
use super::thread_input::ensure_direct_input_allowed;
use super::*;
use chrono::Utc;
use codex_app_server_protocol::FunctionCallOutputKind;
use codex_app_server_protocol::ImageReference as V2ImageReference;
use codex_app_server_protocol::ThreadEnvironmentAttachParams;
use codex_app_server_protocol::ThreadEnvironmentAttachResponse;
use codex_app_server_protocol::ThreadGuardianAssessment;
use codex_app_server_protocol::ThreadGuardianReviewParams;
use codex_app_server_protocol::ThreadGuardianReviewResponse;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::ThreadPrepareApprovedPlanParams;
use codex_app_server_protocol::ThreadPrepareApprovedPlanResponse;
use codex_core::guardian_review::RecordedReviewMode;
use codex_protocol::AgentPath;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageReference as CoreImageReference;
use codex_protocol::protocol::TurnEnvironmentRequests;
use codex_protocol::protocol::TurnSettingsUpdate;
use codex_protocol::protocol::TurnSettingsUpdateOutcome;
use codex_protocol::turn_input::AnnotatedResponseItem;
use codex_protocol::turn_input::InjectedResponseItem;
use codex_protocol::turn_input::ItemRetention;
use codex_protocol::turn_input::ResponseItemAnnotations;
use codex_utils_path_uri::PathUri;
use tokio::sync::Semaphore;

use crate::image_url::REMOTE_IMAGE_URL_ERROR;
use crate::image_url::is_remote_image_url;

pub(super) fn validate_user_input_image_urls(
    input: &[V2UserInput],
) -> Result<(), JSONRPCErrorError> {
    if input.iter().any(|item| {
        matches!(
            item,
            V2UserInput::Image {
                image: V2ImageReference::Inline { url },
                ..
            } if is_remote_image_url(url)
        )
    }) {
        return Err(invalid_request(REMOTE_IMAGE_URL_ERROR));
    }
    Ok(())
}

pub(super) fn parse_injected_items(
    values: Vec<serde_json::Value>,
) -> Result<Vec<InjectedResponseItem>, JSONRPCErrorError> {
    let items = values
        .into_iter()
        .enumerate()
        .map(|(index, value)| {
            serde_json::from_value::<InjectedResponseItem>(value)
                .map_err(|err| format!("items[{index}] is not a valid response item: {err}"))
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(invalid_request)?;
    for item in &items {
        validate_response_item_image_urls(std::slice::from_ref(&item.item))?;
    }
    Ok(items)
}

fn validate_response_item_image_urls(items: &[ResponseItem]) -> Result<(), JSONRPCErrorError> {
    if items.iter().any(|item| match item {
        ResponseItem::Message { content, .. } => content.iter().any(|item| {
            matches!(
                item,
                ContentItem::InputImage { image: CoreImageReference::Inline { image_url }, .. } if is_remote_image_url(image_url)
            )
        }),
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => {
            output.content_items().is_some_and(|content| {
                content.iter().any(|item| {
                    matches!(
                        item,
                        FunctionCallOutputContentItem::InputImage { image: CoreImageReference::Inline { image_url }, .. }
                            if is_remote_image_url(image_url)
                    )
                })
            })
        }
        ResponseItem::Reasoning { .. }
        | ResponseItem::AgentMessage { .. }
        | ResponseItem::LocalShellCall { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::WebSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::Compaction { .. }
        | ResponseItem::ConfigurationUpdate { .. }
        | ResponseItem::CompactionTrigger { .. }
        | ResponseItem::ContextCompaction { .. }
        | ResponseItem::AdditionalTools { .. }
        | ResponseItem::Other => false,
    }) {
        return Err(invalid_request(REMOTE_IMAGE_URL_ERROR));
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct TurnRequestProcessor {
    thread_manager: Arc<ThreadManager>,
    thread_store: Arc<dyn ThreadStore>,
    outgoing: Arc<OutgoingMessageSender>,
    analytics_events_client: AnalyticsEventsClient,
    config: Arc<Config>,
    config_manager: ConfigManager,
    pending_thread_unloads: PendingThreadUnloads,
    thread_state_manager: ThreadStateManager,
    thread_watch_manager: ThreadWatchManager,
    steer_recency_writer: Arc<Semaphore>,
    skills_watcher: Arc<SkillsWatcher>,
    turn_cost_worker: Option<crate::turn_cost_worker::TurnCostWorkerHandle>,
}

fn map_additional_context(
    additional_context: HashMap<String, AdditionalContextEntry>,
) -> BTreeMap<String, CoreAdditionalContextEntry> {
    additional_context
        .into_iter()
        .map(|(key, entry)| {
            let entry = CoreAdditionalContextEntry {
                value: entry.value,
                kind: match entry.kind {
                    AdditionalContextKind::Untrusted => CoreAdditionalContextKind::Untrusted,
                    AdditionalContextKind::Application => CoreAdditionalContextKind::Application,
                },
                name: entry.name,
            };
            (key, entry)
        })
        .collect()
}

#[derive(Default)]
struct ThreadEnvironmentOverride {
    environment_requests: Option<TurnEnvironmentRequests>,
    // Only default-environment updates replace the task's separately persisted root selection.
    runtime_workspace_roots: Option<Vec<AbsolutePathBuf>>,
}

struct ThreadSettingsBuildParams {
    method: &'static str,
    disabled_plugin_ids: Option<Vec<String>>,
    environment_override: ThreadEnvironmentOverride,
    approval_policy: Option<codex_app_server_protocol::AskForApproval>,
    approvals_reviewer: Option<codex_app_server_protocol::ApprovalsReviewer>,
    sandbox_policy: Option<codex_app_server_protocol::SandboxPolicy>,
    permissions: Option<String>,
    model: Option<String>,
    service_tier: Option<Option<String>>,
    effort: Option<ReasoningEffort>,
    summary: Option<ReasoningSummary>,
    collaboration_mode: Option<CollaborationMode>,
    personality: Option<Personality>,
}

impl TurnRequestProcessor {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        thread_manager: Arc<ThreadManager>,
        thread_store: Arc<dyn ThreadStore>,
        outgoing: Arc<OutgoingMessageSender>,
        analytics_events_client: AnalyticsEventsClient,
        config: Arc<Config>,
        config_manager: ConfigManager,
        pending_thread_unloads: PendingThreadUnloads,
        thread_state_manager: ThreadStateManager,
        thread_watch_manager: ThreadWatchManager,
        skills_watcher: Arc<SkillsWatcher>,
        turn_cost_worker: Option<crate::turn_cost_worker::TurnCostWorkerHandle>,
    ) -> Self {
        Self {
            thread_manager,
            thread_store,
            outgoing,
            analytics_events_client,
            config,
            config_manager,
            pending_thread_unloads,
            thread_state_manager,
            thread_watch_manager,
            steer_recency_writer: Arc::new(Semaphore::new(/*permits*/ 1)),
            skills_watcher,
            turn_cost_worker,
        }
    }

    pub(crate) async fn turn_start(
        &self,
        request_id: ConnectionRequestId,
        params: TurnStartParams,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        validate_user_input_image_urls(&params.input)?;
        self.turn_start_inner(
            request_id,
            params,
            app_server_client_name,
            app_server_client_version,
        )
        .await
        .map(|response| Some(response.into()))
    }

    pub(crate) async fn thread_guardian_review(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadGuardianReviewParams,
        cancellation: &CancellationToken,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let (thread_id, thread) = self.load_thread(&params.thread_id).await?;
        self.ensure_direct_input_allowed(request_id, thread.as_ref())
            .await?;
        self.config_manager
            .check_thread_model_provider(thread.config().await.as_ref())
            .await
            .map_err(|error| config_load_error(&error))?;
        match self
            .ensure_conversation_listener(
                thread_id,
                request_id.connection_id,
                /*raw_events_enabled*/ false,
            )
            .await?
        {
            EnsureConversationListenerResult::Attached => {}
            EnsureConversationListenerResult::ConnectionClosed => return Ok(None),
        }
        // Older servers silently ignore rootEvidence. Acknowledge it on success so clients
        // can distinguish a worker review from one that used only the injected history.
        let used_root_evidence = params.root_evidence.is_some();
        // The startup flag installs the reviewer. A thread override cannot change it.
        let mode = if self.config.features.enabled(Feature::GuardianV3) {
            if used_root_evidence {
                return Err(invalid_request(
                    "Guardian V3 recorded review does not support rootEvidence",
                ));
            }
            RecordedReviewMode::Attached(Box::pin(codex_guardian_v3::route_pending_history(
                Arc::clone(&thread),
            )))
        } else {
            RecordedReviewMode::Transcript {
                root_evidence: params.root_evidence,
            }
        };
        let result = thread
            .review_recorded_call(&params.tool_call, mode, cancellation)
            .await
            .map_err(|err| match err.details() {
                CodexErrorDetails::InvalidRequest(message) => invalid_request(message.clone()),
                _ => internal_error(format!("Guardian review failed: {err}")),
            })?;
        Ok(Some(
            ThreadGuardianReviewResponse {
                used_root_evidence,
                call_id: result.call_id,
                assessment: ThreadGuardianAssessment {
                    outcome: result.assessment.outcome,
                    risk_level: result.assessment.risk_level.into(),
                    user_authorization: result.assessment.user_authorization.into(),
                    rationale: result.assessment.rationale,
                },
            }
            .into(),
        ))
    }

    pub(crate) async fn thread_inject_items(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadInjectItemsParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.thread_inject_items_response_inner(request_id, params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn thread_prepare_approved_plan(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadPrepareApprovedPlanParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let (_, thread) = self.load_thread(&params.thread_id).await?;
        self.ensure_direct_input_allowed(request_id, thread.as_ref())
            .await?;
        let actual_chars = params.markdown.chars().count();
        if actual_chars > MAX_USER_INPUT_TEXT_CHARS {
            return Err(Self::input_too_large_error(actual_chars));
        }
        let attachment_path = params
            .attachment_path
            .map(PathUri::from_host_native_path)
            .transpose()
            .map_err(|_| invalid_params("`attachmentPath` must be absolute on the app server"))?;
        let prompt = thread
            .prepare_approved_plan(attachment_path.as_ref(), &params.markdown)
            .await
            .map_err(|err| match err.details() {
                CodexErrorDetails::InvalidRequest(message) => invalid_request(message.clone()),
                _ => internal_error(format!("failed to prepare the approved plan: {err}")),
            })?;
        Ok(Some(ThreadPrepareApprovedPlanResponse { prompt }.into()))
    }

    pub(crate) async fn thread_settings_update(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadSettingsUpdateParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.thread_settings_update_inner(request_id, params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn thread_environment_attach(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadEnvironmentAttachParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let (_, thread) = self.load_thread(&params.thread_id).await?;
        let environment = resolve_turn_environment_requests(
            self.thread_manager.as_ref(),
            Some(vec![TurnEnvironmentParams {
                environment_id: params.environment_id,
                cwd: params.cwd,
                runtime_workspace_roots: None,
            }]),
        )?
        .and_then(|mut requests| requests.pop())
        .ok_or_else(|| internal_error("missing resolved environment for attach"))?;
        thread
            .attach_environment(
                params.turn_id,
                environment,
                self.request_trace_context(request_id).await,
            )
            .await
            .map_err(|err| match err.details() {
                CodexErrorDetails::InvalidRequest(message) => invalid_request(message.clone()),
                _ => internal_error(format!("failed to attach environment: {err}")),
            })?;
        Ok(Some(ThreadEnvironmentAttachResponse {}.into()))
    }

    pub(crate) async fn turn_settings_update(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnSettingsUpdateParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let (_, thread) = self.load_thread(&params.thread_id).await?;
        self.ensure_direct_input_allowed(request_id, thread.as_ref())
            .await?;
        let environments =
            resolve_turn_environment_requests(self.thread_manager.as_ref(), params.environments)?;
        let (reply, outcome) = oneshot::channel();
        self.submit_core_op(
            request_id,
            &thread,
            Op::TurnSettings {
                turn_id: params.turn_id,
                update: TurnSettingsUpdate {
                    request_country: None,
                    approvals_reviewer: params
                        .approvals_reviewer
                        .map(codex_app_server_protocol::ApprovalsReviewer::to_core),
                    environments,
                    model: params.model,
                    // Match thread/settings/update: public null does not clear effort.
                    effort: params.effort.map(Some),
                    summary: params.summary,
                    service_tier: params.service_tier,
                },
                reply,
            },
        )
        .await
        .map_err(|err| internal_error(format!("failed to submit turn settings: {err}")))?;
        let outcome = outcome
            .await
            .map_err(|_| internal_error("turn settings operation ended before replying"))?;
        let status = match outcome {
            TurnSettingsUpdateOutcome::Applied => TurnSettingsUpdateStatus::Applied,
            TurnSettingsUpdateOutcome::TargetUnavailable => {
                TurnSettingsUpdateStatus::TargetUnavailable
            }
            TurnSettingsUpdateOutcome::Rejected { reason } => return Err(invalid_request(reason)),
        };
        Ok(Some(TurnSettingsUpdateResponse { status }.into()))
    }

    pub(crate) async fn turn_steer(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnSteerParams,
        background_tasks: &TaskTracker,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        validate_user_input_image_urls(&params.input)?;
        self.turn_steer_inner(request_id, params, background_tasks)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn turn_interrupt(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnInterruptParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let result = self.turn_interrupt_inner(request_id, params).await;
        if let Err(error) = &result {
            self.track_error_response(request_id, error, /*error_type*/ None);
        }
        result.map(|response| response.map(Into::into))
    }

    pub(crate) async fn thread_realtime_start(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRealtimeStartParams,
        origin: crate::transport::ConnectionOrigin,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let (params, sideband_base_url) =
            crate::voice_backend::observer_endpoint(origin, &self.config.chatgpt_base_url, params)?;
        self.thread_realtime_start_inner(request_id, params, sideband_base_url)
            .await
            .map(|response| response.map(Into::into))
    }

    pub(crate) async fn thread_realtime_append_audio(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRealtimeAppendAudioParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.thread_realtime_append_audio_inner(request_id, params)
            .await
            .map(|response| response.map(Into::into))
    }

    pub(crate) async fn thread_realtime_append_text(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRealtimeAppendTextParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.thread_realtime_append_text_inner(request_id, params)
            .await
            .map(|response| response.map(Into::into))
    }

    pub(crate) async fn thread_realtime_append_speech(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRealtimeAppendSpeechParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.thread_realtime_append_speech_inner(request_id, params)
            .await
            .map(|response| response.map(Into::into))
    }

    pub(crate) async fn thread_realtime_stop(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRealtimeStopParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.thread_realtime_stop_inner(request_id, params)
            .await
            .map(|response| response.map(Into::into))
    }

    pub(crate) async fn thread_realtime_list_voices(
        &self,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        Ok(Some(
            ThreadRealtimeListVoicesResponse {
                voices: RealtimeVoicesList::builtin(),
            }
            .into(),
        ))
    }

    pub(crate) async fn review_start(
        &self,
        request_id: &ConnectionRequestId,
        params: ReviewStartParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let (_, thread) = self.load_thread(&params.thread_id).await?;
        self.ensure_direct_input_allowed(request_id, thread.as_ref())
            .await?;
        self.config_manager
            .check_thread_model_provider(thread.config().await.as_ref())
            .await
            .map_err(|error| config_load_error(&error))?;
        let (review_request, display_text) = Self::review_request_from_target(params.target)?;
        let turn_id = self
            .submit_core_op(request_id, thread.as_ref(), Op::Review { review_request })
            .await
            .map_err(|err| match err.details() {
                CodexErrorDetails::InvalidRequest(message) => invalid_request(message.clone()),
                _ => internal_error(format!("failed to start review: {err}")),
            })?;
        Ok(Some(
            ReviewStartResponse {
                turn: Self::build_review_turn(turn_id, display_text),
                review_thread_id: params.thread_id,
            }
            .into(),
        ))
    }

    fn track_error_response(
        &self,
        request_id: &ConnectionRequestId,
        error: &JSONRPCErrorError,
        error_type: Option<AnalyticsJsonRpcError>,
    ) {
        self.analytics_events_client.track_error_response(
            request_id.connection_id.0,
            request_id.request_id.clone(),
            error.clone(),
            error_type,
        );
    }

    async fn load_thread(
        &self,
        thread_id: &str,
    ) -> Result<(ThreadId, Arc<CodexThread>), JSONRPCErrorError> {
        // Resolve the core conversation handle from a v2 thread id string.
        let thread_id = ThreadId::from_string(thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;

        let thread = self
            .thread_manager
            .get_thread(thread_id)
            .await
            .map_err(|_| invalid_request(format!("thread not found: {thread_id}")))?;

        Ok((thread_id, thread))
    }

    async fn thread_workspace_kind(&self, thread: &CodexThread) -> Option<String> {
        let db = thread.state_db()?;
        let thread_id = thread.startup_metadata().thread_id;
        // Saving a new thread consumes its staged assignment, so read staging first.
        let staged_project_id = self
            .thread_manager
            .thread_store()
            .read_pending_thread_metadata(thread_id)
            .await
            .ok()?
            .and_then(|patch| patch.project_id.flatten());
        let assigned = db
            .thread_has_project(thread_id, staged_project_id.as_deref())
            .await
            .ok()?;
        Some(if assigned { "project" } else { "projectless" }.to_owned())
    }

    async fn ensure_direct_input_allowed(
        &self,
        request_id: &ConnectionRequestId,
        thread: &CodexThread,
    ) -> Result<(), JSONRPCErrorError> {
        ensure_direct_input_allowed(thread)
            .await
            .inspect_err(|error| {
                self.track_error_response(request_id, error, /*error_type*/ None);
            })
    }

    fn normalize_collaboration_mode(
        &self,
        mut collaboration_mode: CollaborationMode,
    ) -> CollaborationMode {
        if collaboration_mode.settings.developer_instructions.is_none()
            && let Some(instructions) = builtin_collaboration_mode_presets()
                .into_iter()
                .find(|preset| preset.mode == Some(collaboration_mode.mode))
                .and_then(|preset| preset.developer_instructions.flatten())
                .filter(|instructions| !instructions.is_empty())
        {
            collaboration_mode.settings.developer_instructions = Some(instructions);
        }

        collaboration_mode
    }

    fn review_request_from_target(
        target: ApiReviewTarget,
    ) -> Result<(ReviewRequest, String), JSONRPCErrorError> {
        let core_target = match target {
            ApiReviewTarget::UncommittedChanges => CoreReviewTarget::UncommittedChanges,
            ApiReviewTarget::BaseBranch { branch } => {
                let branch = branch.trim().to_string();
                if branch.is_empty() {
                    return Err(invalid_request("branch must not be empty"));
                }
                CoreReviewTarget::BaseBranch { branch }
            }
            ApiReviewTarget::Commit { sha, title } => {
                let sha = sha.trim().to_string();
                if sha.is_empty() {
                    return Err(invalid_request("sha must not be empty"));
                }
                let title = title
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty());
                CoreReviewTarget::Commit { sha, title }
            }
            ApiReviewTarget::Custom { instructions } => {
                let instructions = instructions.trim().to_string();
                if instructions.is_empty() {
                    return Err(invalid_request("instructions must not be empty"));
                }
                CoreReviewTarget::Custom { instructions }
            }
        };
        let hint = codex_core::review_prompts::user_facing_hint(&core_target);
        let review_request = ReviewRequest {
            target: core_target,
            user_facing_hint: Some(hint.clone()),
        };

        Ok((review_request, hint))
    }

    async fn request_trace_context(
        &self,
        request_id: &ConnectionRequestId,
    ) -> Option<codex_protocol::protocol::W3cTraceContext> {
        self.outgoing.request_trace_context(request_id).await
    }

    async fn submit_core_op(
        &self,
        request_id: &ConnectionRequestId,
        thread: &CodexThread,
        op: Op,
    ) -> CodexResult<String> {
        thread
            .submit_with_trace(op, self.request_trace_context(request_id).await)
            .await
    }

    pub(super) fn input_too_large_error(actual_chars: usize) -> JSONRPCErrorError {
        let mut error = invalid_params(format!(
            "Input exceeds the maximum length of {MAX_USER_INPUT_TEXT_CHARS} characters."
        ));
        error.data = Some(serde_json::json!({
            "input_error_code": INPUT_TOO_LARGE_ERROR_CODE,
            "max_chars": MAX_USER_INPUT_TEXT_CHARS,
            "actual_chars": actual_chars,
        }));
        error
    }

    pub(super) fn validate_v2_input_limit(items: &[V2UserInput]) -> Result<(), JSONRPCErrorError> {
        let actual_chars: usize = items.iter().map(V2UserInput::text_char_count).sum();
        if actual_chars > MAX_USER_INPUT_TEXT_CHARS {
            return Err(Self::input_too_large_error(actual_chars));
        }
        Ok(())
    }

    async fn turn_start_inner(
        &self,
        request_id: ConnectionRequestId,
        params: TurnStartParams,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
    ) -> Result<TurnStartResponse, JSONRPCErrorError> {
        let (thread_id, thread) =
            self.load_thread(&params.thread_id)
                .await
                .inspect_err(|error| {
                    self.track_error_response(&request_id, error, /*error_type*/ None);
                })?;
        self.ensure_direct_input_allowed(&request_id, thread.as_ref())
            .await?;
        let requirements = self
            .config_manager
            .check_thread_model_provider(thread.config().await.as_ref())
            .await
            .map_err(|error| config_load_error(&error))?;
        if let Some(tool_output) = &params.tool_output {
            if !params.input.is_empty() {
                return Err(invalid_request(
                    "`toolOutput` cannot be combined with nonempty `input`",
                ));
            }
            if tool_output.name.is_empty() {
                return Err(invalid_request("`toolOutput.name` must not be empty"));
            }
            if tool_output
                .kind
                .is_some_and(FunctionCallOutputKind::is_prompt)
                && !matches!(tool_output.output, FunctionCallOutputBody::Text(_))
            {
                return Err(invalid_request(
                    "`toolOutput.output` must be a string when `toolOutput.kind` is `delegation` or `automation`",
                ));
            }
        }
        let actual_chars = params
            .input
            .iter()
            .map(V2UserInput::text_char_count)
            .sum::<usize>()
            + params
                .tool_output
                .as_ref()
                .map_or(0, |output| match &output.output {
                    FunctionCallOutputBody::Text(text) => text.chars().count(),
                    FunctionCallOutputBody::ContentItems(items) => items
                        .iter()
                        .map(|item| match item {
                            FunctionCallOutputContentItem::InputText { text } => {
                                text.chars().count()
                            }
                            _ => 0,
                        })
                        .sum(),
                });
        if actual_chars > MAX_USER_INPUT_TEXT_CHARS {
            let error = Self::input_too_large_error(actual_chars);
            self.track_error_response(
                &request_id,
                &error,
                Some(AnalyticsJsonRpcError::Input(InputError::TooLarge)),
            );
            return Err(error);
        }
        // Validate before changing the thread's live MCP policy.
        let additional_context = params.additional_context.map(map_additional_context);
        additional_context
            .iter()
            .flat_map(BTreeMap::values)
            .try_for_each(CoreAdditionalContextEntry::validate)
            .map_err(invalid_request)
            .inspect_err(|error| {
                self.track_error_response(&request_id, error, /*error_type*/ None);
            })?;
        // TUI composer prompts carry a client message ID. Helper requests omit it.
        let inferred_workspace_kind = if app_server_client_name.as_deref() == Some("codex-tui")
            && params.client_user_message_id.is_some()
        {
            self.thread_workspace_kind(&thread).await
        } else {
            None
        };
        Self::set_app_server_client_info(
            thread.as_ref(),
            app_server_client_name,
            app_server_client_version,
        )
        .await
        .inspect_err(|error| {
            self.track_error_response(&request_id, error, /*error_type*/ None);
        })?;
        let runtime_workspace_roots = params
            .runtime_workspace_roots
            .map(resolve_runtime_workspace_roots);
        let environment_requests =
            resolve_turn_environment_requests(self.thread_manager.as_ref(), params.environments)?;

        let turn_has_input = !params.input.is_empty();
        let input = if let Some(tool_output) = params.tool_output {
            let item = ResponseItem::FunctionCallOutput {
                id: None,
                call_id: None,
                name: Some(tool_output.name),
                namespace: tool_output.namespace,
                output: FunctionCallOutputPayload {
                    body: tool_output.output,
                    success: None,
                },
                internal_chat_message_metadata_passthrough: None,
            };
            validate_response_item_image_urls(std::slice::from_ref(&item))?;
            if tool_output.retain || tool_output.kind.is_some() {
                TurnInput::AnnotatedResponseItem(AnnotatedResponseItem {
                    item,
                    annotations: ResponseItemAnnotations {
                        retain: tool_output.retain,
                        kind: tool_output.kind,
                    },
                })
            } else {
                TurnInput::ResponseItem(item)
            }
        } else {
            TurnInput::UserInput {
                content: params
                    .input
                    .into_iter()
                    .map(V2UserInput::into_core)
                    .collect(),
                client_id: params.client_user_message_id,
            }
        };
        let cwd = resolve_request_cwd(params.cwd)?;
        let environment_override = self
            .build_environment_override(
                thread.as_ref(),
                cwd,
                runtime_workspace_roots,
                environment_requests,
            )
            .await;
        let thread_settings = self
            .build_thread_settings_overrides(
                thread.as_ref(),
                Some(&requirements),
                ThreadSettingsBuildParams {
                    method: "turn/start",
                    disabled_plugin_ids: params.disabled_plugin_ids,
                    environment_override,
                    approval_policy: params.approval_policy,
                    approvals_reviewer: params.approvals_reviewer,
                    sandbox_policy: params.sandbox_policy,
                    permissions: params.permissions,
                    model: params.model,
                    service_tier: params.service_tier,
                    effort: params.effort,
                    summary: params.summary,
                    collaboration_mode: params.collaboration_mode,
                    personality: params.personality,
                },
            )
            .await?;

        let submission = thread
            .start_or_steer_turn(
                TurnInputRequest::new(input)
                    .with_thread_settings(thread_settings)
                    .on_start(TurnStartOptions {
                        inferred_workspace_kind,
                        turn_trigger: params.turn_trigger,
                        parent_turn_id: params.parent_turn_id,
                        root_turn_id: params.root_turn_id,
                        final_output_json_schema: params.output_schema,
                        service_tier: params.service_tier_for_turn,
                        prompt_cache_ttl: None,
                        cyber_access_program: params.cyber_access_program.map(Into::into),
                        ..Default::default()
                    })
                    .with_additional_context(additional_context)
                    .with_responses_metadata(params.responsesapi_client_metadata)
                    .with_responses_metadata_patch(params.responsesapi_client_metadata_patch)
                    .with_trace(self.request_trace_context(&request_id).await),
            )
            .await
            .map_err(|err| {
                let error = match err.details() {
                    CodexErrorDetails::InvalidRequest(message) => invalid_request(message.clone()),
                    _ => internal_error(format!("failed to submit turn input: {err}")),
                };
                self.track_error_response(&request_id, &error, /*error_type*/ None);
                error
            })?;
        let (turn_id, root_turn_id, started) = match submission {
            TurnInputSubmission::Accepted => {
                return Err(internal_error(
                    "user input unexpectedly returned agent acceptance".to_string(),
                ));
            }
            TurnInputSubmission::Started {
                turn_id,
                root_turn_id,
                ..
            } => (turn_id, root_turn_id, true),
            TurnInputSubmission::Steered {
                turn_id,
                root_turn_id,
                ..
            } => (turn_id, root_turn_id, false),
            TurnInputSubmission::NotSubmitted { reason } => {
                let error = if reason == NotSubmittedReason::ServerDraining {
                    crate::error_code::server_draining_error()
                } else {
                    internal_error(format!("failed to submit turn input: {reason:?}"))
                };
                self.track_error_response(&request_id, &error, /*error_type*/ None);
                return Err(error);
            }
        };

        if turn_has_input && started {
            let config_snapshot = thread.config_snapshot().await;
            if config_snapshot.are_environments_configured() {
                codex_memories_write::start_memories_startup_task(
                    Arc::clone(&self.thread_manager),
                    thread_id,
                    Arc::clone(&thread),
                    thread.config().await,
                    config_snapshot.permission_profile,
                    &config_snapshot.session_source,
                );
            }
        }

        self.outgoing
            .record_request_turn_id(&request_id, &turn_id)
            .await;
        let turn = Turn {
            id: turn_id,
            client_turn_id: None,
            root_turn_id: Some(root_turn_id),
            items: vec![],
            items_view: TurnItemsView::NotLoaded,
            error: None,
            status: TurnStatus::InProgress,
            started_at: None,
            completed_at: None,
            duration_ms: None,
        };

        Ok(TurnStartResponse { turn })
    }

    async fn build_environment_override(
        &self,
        thread: &CodexThread,
        cwd: Option<AbsolutePathBuf>,
        workspace_roots: Option<Vec<AbsolutePathBuf>>,
        environment_requests: Option<Vec<TurnEnvironmentRequest>>,
    ) -> ThreadEnvironmentOverride {
        if cwd.is_none() && workspace_roots.is_none() && environment_requests.is_none() {
            return ThreadEnvironmentOverride::default();
        }

        // Explicit environment requests own their workspace roots and pass through unchanged. Top-level
        // `runtimeWorkspaceRoots` is only a compatibility input for default environments.
        if let Some(environment_requests) = environment_requests {
            let legacy_fallback_cwd = match cwd {
                Some(cwd) => cwd,
                None => match environment_requests
                    .iter()
                    .find(|request| request.environment_id == LOCAL_ENVIRONMENT_ID)
                    .and_then(|request| request.cwd.to_abs_path().ok())
                {
                    Some(cwd) => cwd,
                    None => thread.config_snapshot().await.cwd().clone(),
                },
            };
            return ThreadEnvironmentOverride {
                environment_requests: Some(TurnEnvironmentRequests::new(
                    legacy_fallback_cwd,
                    environment_requests,
                )),
                ..Default::default()
            };
        }

        // Default-environment updates retain the task's fallback roots, not its active roots.
        let snapshot = thread.thread_settings_snapshot().await;
        let current_cwd = snapshot.cwd;
        let legacy_fallback_cwd = cwd.unwrap_or_else(|| current_cwd.clone());
        let workspace_roots = match workspace_roots {
            Some(workspace_roots) => workspace_roots,
            None => path_utils::replace_path_and_deduplicate(
                snapshot.runtime_workspace_roots.unwrap_or_default(),
                current_cwd.as_path(),
                legacy_fallback_cwd.clone(),
            ),
        };
        let environment_requests = self
            .thread_manager
            .default_environment_requests(&legacy_fallback_cwd, &workspace_roots);
        ThreadEnvironmentOverride {
            environment_requests: Some(TurnEnvironmentRequests::new(
                legacy_fallback_cwd,
                environment_requests,
            )),
            runtime_workspace_roots: Some(workspace_roots),
        }
    }

    async fn build_thread_settings_overrides(
        &self,
        thread: &CodexThread,
        requirements: Option<&codex_config::ConfigRequirementsToml>,
        params: ThreadSettingsBuildParams,
    ) -> Result<codex_protocol::protocol::ThreadSettingsOverrides, JSONRPCErrorError> {
        let ThreadSettingsBuildParams {
            method,
            disabled_plugin_ids,
            environment_override:
                ThreadEnvironmentOverride {
                    environment_requests,
                    runtime_workspace_roots,
                },
            approval_policy,
            approvals_reviewer,
            sandbox_policy,
            permissions,
            model,
            service_tier,
            effort,
            summary,
            collaboration_mode,
            personality,
        } = params;

        if sandbox_policy.is_some() && permissions.is_some() {
            return Err(invalid_request(
                "`permissions` cannot be combined with `sandboxPolicy`",
            ));
        }

        let collaboration_mode =
            collaboration_mode.map(|mode| self.normalize_collaboration_mode(mode));
        let has_environment_override = environment_requests.is_some();
        let snapshot = if permissions.is_some() {
            Some(thread.config_snapshot().await)
        } else {
            None
        };

        let has_any_overrides = has_environment_override
            || disabled_plugin_ids.is_some()
            || approval_policy.is_some()
            || approvals_reviewer.is_some()
            || sandbox_policy.is_some()
            || permissions.is_some()
            || model.is_some()
            || service_tier.is_some()
            || effort.is_some()
            || summary.is_some()
            || collaboration_mode.is_some()
            || personality.is_some();

        let approval_policy =
            approval_policy.map(codex_app_server_protocol::AskForApproval::to_core);
        let approvals_reviewer =
            approvals_reviewer.map(codex_app_server_protocol::ApprovalsReviewer::to_core);
        let sandbox_policy = if let Some(mut policy) = sandbox_policy {
            let requirements = match requirements {
                Some(requirements) => requirements,
                None => &self
                    .config_manager
                    .load_managed_requirements()
                    .await
                    .map_err(|err| config_load_error(&err))?,
            };
            if ConfigManager::legacy_profile_id(requirements, &policy)?.is_some()
                && let codex_app_server_protocol::SandboxPolicy::WorkspaceWrite {
                    writable_roots,
                    ..
                } = &mut policy
                && !writable_roots.is_empty()
            {
                let selections;
                let (id, roots) = match &environment_requests {
                    Some(requests) => requests
                        .environment_requests
                        .as_slice()
                        .as_array()
                        .map(|[env]| (&env.environment_id, &env.workspace_roots)),
                    None => {
                        selections = thread.environment_selections().await;
                        selections
                            .as_slice()
                            .as_array()
                            .map(|[env]| (&env.environment_id, &env.workspace_roots))
                    }
                }
                .ok_or_else(|| {
                    invalid_request("sandboxPolicy.writableRoots requires one selected environment")
                })?;
                // The legacy response can expand /var to /private/var. Only
                // resolve system aliases for local roots, never mutable symlinks.
                let aliases = roots
                    .iter()
                    .filter(|_| id == LOCAL_ENVIRONMENT_ID)
                    .filter_map(|root| root.to_abs_path().ok()?.normalize_system_aliases().ok())
                    .map(|root| PathUri::from_abs_path(&root))
                    .collect::<Vec<_>>();
                if writable_roots.iter().any(|root| {
                    root.to_inferred_path_uri()
                        .is_none_or(|path| !roots.contains(&path) && !aliases.contains(&path))
                }) {
                    return Err(invalid_request(
                        "sandboxPolicy.writableRoots exceeds the selected workspace roots",
                    ));
                }
                // Echoed folders must follow the environment, not become absolute grants.
                writable_roots.clear();
            }
            let policy = policy
                .try_to_core()
                .map_err(|err| invalid_request(format!("invalid sandboxPolicy: {err}")))?;
            Some(policy)
        } else {
            None
        };
        let (permission_profile, active_permission_profile, profile_workspace_roots) =
            if let Some(permissions) = permissions {
                let Some(snapshot) = snapshot.as_ref() else {
                    return Err(internal_error(format!(
                        "{method} permission selection missing thread snapshot"
                    )));
                };
                let thread_config = thread.config().await;
                let cwd = environment_requests.as_ref().map_or_else(
                    || snapshot.cwd().clone(),
                    |environment_requests| environment_requests.legacy_fallback_cwd.clone(),
                );
                let config = self
                    .config_manager
                    .load_permission_config_for_thread(&thread_config, cwd, permissions)
                    .await
                    .map_err(|error| config_load_error(&error))?;
                if requirements.is_some_and(|checked| {
                    let resolved = config.config_layer_stack.requirements_toml();
                    checked.model_provider != resolved.model_provider
                        || checked.model_providers != resolved.model_providers
                }) {
                    return Err(invalid_request(
                        "provider requirements changed during turn/start, please retry",
                    ));
                }
                // Startup config is allowed to fall back when requirements
                // disallow a configured profile. An explicit settings update
                // is different: reject it before accepting the request.
                if let Some(warning) = config.startup_warnings.iter().find(|warning| {
                    warning.contains("Configured value for `permission_profile` is disallowed")
                }) {
                    return Err(invalid_request(format!(
                        "invalid thread settings override: {warning}"
                    )));
                }
                (
                    Some(config.permissions.permission_profile().clone()),
                    config.permissions.active_permission_profile(),
                    Some(config.permissions.profile_workspace_roots().to_vec()),
                )
            } else {
                (None, None, None)
            };
        let effort = effort.map(Some);

        if has_any_overrides {
            thread
                .preview_thread_settings_overrides(CodexThreadSettingsOverrides {
                    request_country: None,
                    turn_extension_init: None,
                    disabled_plugin_ids: disabled_plugin_ids.clone(),
                    environments: environment_requests.clone(),
                    runtime_workspace_roots: runtime_workspace_roots.clone(),
                    approval_policy,
                    approvals_reviewer,
                    requested_approvals_reviewer: None,
                    sandbox_policy: sandbox_policy.clone(),
                    permission_profile: permission_profile.clone(),
                    active_permission_profile: active_permission_profile.clone(),
                    profile_workspace_roots: profile_workspace_roots.clone(),
                    windows_sandbox_level: None,
                    model: model.clone(),
                    effort: effort.clone(),
                    summary,
                    service_tier: service_tier.clone(),
                    collaboration_mode: collaboration_mode.clone(),
                    personality,
                })
                .await
                .map_err(|err| {
                    invalid_request(format!("invalid thread settings override: {err}"))
                })?;
        }

        Ok(codex_protocol::protocol::ThreadSettingsOverrides {
            request_country: None,
            disabled_plugin_ids,
            environments: environment_requests,
            runtime_workspace_roots,
            profile_workspace_roots,
            approval_policy,
            approvals_reviewer,
            sandbox_policy,
            permission_profile,
            active_permission_profile,
            windows_sandbox_level: None,
            model,
            effort,
            summary,
            service_tier,
            collaboration_mode,
            personality,
        })
    }

    async fn thread_settings_update_inner(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadSettingsUpdateParams,
    ) -> Result<ThreadSettingsUpdateResponse, JSONRPCErrorError> {
        let (_, thread) = self.load_thread(&params.thread_id).await?;
        self.ensure_direct_input_allowed(request_id, thread.as_ref())
            .await?;
        let cwd = resolve_request_cwd(params.cwd)?;
        let environments =
            resolve_turn_environment_requests(self.thread_manager.as_ref(), params.environments)?;
        let environment_override = self
            .build_environment_override(
                thread.as_ref(),
                cwd,
                /*workspace_roots*/ None,
                environments,
            )
            .await;
        let thread_settings = self
            .build_thread_settings_overrides(
                thread.as_ref(),
                /*requirements*/ None,
                ThreadSettingsBuildParams {
                    method: "thread/settings/update",
                    disabled_plugin_ids: params.disabled_plugin_ids,
                    environment_override,
                    approval_policy: params.approval_policy,
                    approvals_reviewer: params.approvals_reviewer,
                    sandbox_policy: params.sandbox_policy,
                    permissions: params.permissions,
                    model: params.model,
                    service_tier: params.service_tier,
                    effort: params.effort,
                    summary: params.summary,
                    collaboration_mode: params.collaboration_mode,
                    personality: params.personality,
                },
            )
            .await?;

        if thread_settings != codex_protocol::protocol::ThreadSettingsOverrides::default() {
            let (reply, outcome) = oneshot::channel();
            self.submit_core_op(
                request_id,
                thread.as_ref(),
                Op::ThreadSettings {
                    thread_settings,
                    reply: Some(reply),
                },
            )
            .await
            .map_err(|err| internal_error(format!("failed to update thread settings: {err}")))?;
            outcome
                .await
                .map_err(|_| internal_error("thread settings operation ended before replying"))?
                .map_err(|err| match err.details() {
                    CodexErrorDetails::InvalidRequest(message) => invalid_request(message.clone()),
                    _ => internal_error(format!("failed to update thread settings: {err}")),
                })?;
        }

        Ok(ThreadSettingsUpdateResponse {})
    }

    async fn thread_inject_items_response_inner(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadInjectItemsParams,
    ) -> Result<ThreadInjectItemsResponse, JSONRPCErrorError> {
        let (_, thread) = self.load_thread(&params.thread_id).await?;
        let items = parse_injected_items(params.items);
        // Only native children need the mailbox exception. Roots keep their existing
        // history injection path, which persists idle input before acknowledging it.
        let config_snapshot = thread.config_snapshot().await;
        let agent_mail = !can_accept_direct_input(
            thread.multi_agent_version(),
            &config_snapshot.session_source,
        ) && items.as_ref().is_ok_and(|items| {
            !items.is_empty()
                && items.iter().all(|item| {
                    matches!(item.retention, ItemRetention::Unspecified)
                        && matches!(
                            &item.item,
                            ResponseItem::AgentMessage { author, recipient, content, .. }
                                if matches!(content.as_slice(), [AgentMessageInputContent::InputText { .. }])
                                    && AgentPath::try_from(author.as_str()).is_ok()
                                    && AgentPath::try_from(recipient.as_str()).is_ok()
                        )
                })
        }) && !thread.config().await.multi_agent_v2.disable_native_tools;
        if !agent_mail {
            self.ensure_direct_input_allowed(request_id, thread.as_ref())
                .await?;
        }
        let items = items?;

        let result = if agent_mail {
            thread
                .inject_response_items(items.into_iter().map(|item| item.item).collect())
                .await
        } else {
            thread.inject_response_items_with_retention(items).await
        };
        result.map_err(|err| match err.details() {
            CodexErrorDetails::InvalidRequest(message) => invalid_request(message.clone()),
            _ => internal_error(format!("failed to inject response items: {err}")),
        })?;
        Ok(ThreadInjectItemsResponse {})
    }

    async fn set_app_server_client_info(
        thread: &CodexThread,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
    ) -> Result<(), JSONRPCErrorError> {
        thread
            .set_app_server_client_info(app_server_client_name, app_server_client_version)
            .await
            .map_err(|err| internal_error(format!("failed to set app server client info: {err}")))
    }

    async fn turn_steer_inner(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnSteerParams,
        background_tasks: &TaskTracker,
    ) -> Result<TurnSteerResponse, JSONRPCErrorError> {
        let (thread_id, thread) =
            self.load_thread(&params.thread_id)
                .await
                .inspect_err(|error| {
                    self.track_error_response(request_id, error, /*error_type*/ None);
                })?;
        self.ensure_direct_input_allowed(request_id, thread.as_ref())
            .await?;
        self.config_manager
            .check_thread_model_provider(thread.config().await.as_ref())
            .await
            .map_err(|error| config_load_error(&error))?;

        if params.expected_turn_id.is_empty() {
            return Err(invalid_request("expectedTurnId must not be empty"));
        }
        self.outgoing
            .record_request_turn_id(request_id, &params.expected_turn_id)
            .await;
        if let Err(error) = Self::validate_v2_input_limit(&params.input) {
            self.track_error_response(
                request_id,
                &error,
                Some(AnalyticsJsonRpcError::Input(InputError::TooLarge)),
            );
            return Err(error);
        }

        let mapped_items: Vec<CoreInputItem> = params
            .input
            .into_iter()
            .map(V2UserInput::into_core)
            .collect();
        let additional_context = params.additional_context.map(map_additional_context);

        let submission = thread
            .steer_turn(
                TurnInputRequest::new(TurnInput::UserInput {
                    content: mapped_items,
                    client_id: params.client_user_message_id,
                })
                .with_additional_context(additional_context)
                .with_responses_metadata(params.responsesapi_client_metadata)
                .with_responses_metadata_patch(params.responsesapi_client_metadata_patch),
                params.expected_turn_id,
            )
            .await
            .map_err(|err| {
                let error = match err.details() {
                    CodexErrorDetails::InvalidRequest(message) => invalid_request(message.clone()),
                    _ => internal_error(format!("failed to steer turn: {err}")),
                };
                self.track_error_response(request_id, &error, /*error_type*/ None);
                error
            })?;
        let turn_id = match submission {
            SteerSubmission::Steered { turn_id, .. } => turn_id,
            SteerSubmission::NotSubmitted { reason } => {
                let (message, data, error_type) = match reason {
                    NotSubmittedReason::ServerDraining => {
                        return Err(crate::error_code::server_draining_error());
                    }
                    NotSubmittedReason::NoActiveTurn | NotSubmittedReason::NotIdle => (
                        "no active turn to steer".to_string(),
                        None,
                        Some(AnalyticsJsonRpcError::TurnSteer(
                            TurnSteerRequestError::NoActiveTurn,
                        )),
                    ),
                    NotSubmittedReason::ExpectedTurnMismatch { expected, actual } => (
                        format!("expected active turn id `{expected}` but found `{actual}`"),
                        None,
                        Some(AnalyticsJsonRpcError::TurnSteer(
                            TurnSteerRequestError::ExpectedTurnMismatch,
                        )),
                    ),
                    NotSubmittedReason::ActiveTurnNotSteerable { turn_kind } => {
                        let (message, turn_steer_error) = match turn_kind {
                            codex_protocol::protocol::NonSteerableTurnKind::Review => (
                                "cannot steer a review turn".to_string(),
                                TurnSteerRequestError::NonSteerableReview,
                            ),
                            codex_protocol::protocol::NonSteerableTurnKind::Compact => (
                                "cannot steer a compact turn".to_string(),
                                TurnSteerRequestError::NonSteerableCompact,
                            ),
                        };
                        let error = TurnError {
                            misalignment: None,
                            message: message.clone(),
                            codex_error_info: Some(CodexErrorInfo::ActiveTurnNotSteerable {
                                turn_kind: turn_kind.into(),
                            }),
                            additional_details: None,
                        };
                        let data = match serde_json::to_value(error) {
                            Ok(data) => Some(data),
                            Err(error) => {
                                tracing::error!(
                                    ?error,
                                    "failed to serialize active-turn-not-steerable turn error"
                                );
                                None
                            }
                        };
                        (
                            message,
                            data,
                            Some(AnalyticsJsonRpcError::TurnSteer(turn_steer_error)),
                        )
                    }
                    NotSubmittedReason::EmptyInput => (
                        "input must not be empty".to_string(),
                        None,
                        Some(AnalyticsJsonRpcError::Input(InputError::Empty)),
                    ),
                    NotSubmittedReason::ActiveTurnOutputSchemaMismatch => (
                        "active turn uses a different output schema".to_string(),
                        None,
                        None,
                    ),
                    NotSubmittedReason::PendingTriggerTurn
                    | NotSubmittedReason::PlanMode
                    | NotSubmittedReason::Superseded => (
                        "no active turn to steer".to_string(),
                        None,
                        Some(AnalyticsJsonRpcError::TurnSteer(
                            TurnSteerRequestError::NoActiveTurn,
                        )),
                    ),
                };
                let mut error = invalid_request(message);
                error.data = data;
                self.track_error_response(request_id, &error, error_type);
                return Err(error);
            }
        };
        // A steer has no turn-start event. Reserve its place in the list now,
        // before the background write can be overtaken by another action.
        if let Some(db) = thread.state_db() {
            let recency_at = db.allocate_thread_recency_at(Utc::now());
            let writer = Arc::clone(&self.steer_recency_writer);
            let thread = Arc::downgrade(&thread);
            let record_recency = async move {
                let recency_at = recency_at?;
                // Leave a connection for interrupt handling even in a two-connection pool.
                let _permit = writer.acquire().await?;
                let touch = || db.apply_allocated_thread_recency_at(thread_id, recency_at);
                if !touch().await?
                    && let Some(thread) = thread.upgrade()
                {
                    // An early steer can precede the first thread index write.
                    thread.flush_rollout().await?;
                    touch().await?;
                }
                anyhow::Ok(())
            };
            background_tasks.spawn(async move {
                if let Err(err) = record_recency.await {
                    warn!(%thread_id, %err, "failed to record steer recency");
                }
            });
        }
        Ok(TurnSteerResponse { turn_id })
    }

    async fn prepare_realtime_conversation_thread(
        &self,
        request_id: &ConnectionRequestId,
        thread_id: &str,
    ) -> Result<Option<(ThreadId, Arc<CodexThread>)>, JSONRPCErrorError> {
        let (thread_id, thread) = self.load_thread(thread_id).await?;
        self.ensure_direct_input_allowed(request_id, thread.as_ref())
            .await?;

        match self
            .ensure_conversation_listener(
                thread_id,
                request_id.connection_id,
                /*raw_events_enabled*/ false,
            )
            .await
        {
            Ok(EnsureConversationListenerResult::Attached) => {}
            Ok(EnsureConversationListenerResult::ConnectionClosed) => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        }

        Ok(Some((thread_id, thread)))
    }

    async fn thread_realtime_start_inner(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRealtimeStartParams,
        sideband_base_url: Option<String>,
    ) -> Result<Option<ThreadRealtimeStartResponse>, JSONRPCErrorError> {
        let attaches_existing_call = matches!(
            &params.transport,
            Some(ThreadRealtimeStartTransport::ExistingCall { .. })
        );
        if attaches_existing_call {
            let unsupported_option = if params.include_startup_context == Some(true) {
                Some("includeStartupContext")
            } else if params.prompt.is_some() {
                Some("prompt")
            } else if params
                .initial_items
                .as_ref()
                .is_some_and(|items| !items.is_empty())
                // Live sends initialItems in the first session.history frame.
                && !matches!(
                    &params.transport,
                    Some(ThreadRealtimeStartTransport::ExistingCall { call_id, .. })
                        if sideband_base_url.is_some() && call_id.starts_with("live_")
                )
            {
                Some("initialItems")
            } else if params.model.is_some() {
                Some("model")
            } else if params.delegation_ack_filler.is_some() {
                Some("delegationAckFiller")
            } else {
                None
            };
            if let Some(option) = unsupported_option {
                return Err(invalid_request(format!(
                    "existingCall transport does not support {option}"
                )));
            }
        }
        let Some((_, thread)) = self
            .prepare_realtime_conversation_thread(request_id, &params.thread_id)
            .await?
        else {
            return Ok(None);
        };
        self.submit_core_op(
            request_id,
            thread.as_ref(),
            Op::RealtimeConversationStart(ConversationStartParams {
                client_managed_handoffs: params.client_managed_handoffs.unwrap_or(false),
                delegation_ack_filler: params.delegation_ack_filler,
                flush_transcript_tail_on_session_end: params
                    .flush_transcript_tail_on_session_end
                    .unwrap_or(false),
                codex_responses_as_items: params.codex_responses_as_items.unwrap_or(false),
                codex_response_item_prefix: params.codex_response_item_prefix,
                codex_response_handoff_mode: params.codex_response_handoff_mode.unwrap_or_default(),
                backend_reasoning_status: params.backend_reasoning_status,
                codex_response_handoff_channel_prefixes: params
                    .codex_response_handoff_channel_prefixes,
                model: params.model,
                output_modality: params.output_modality,
                include_startup_context: params
                    .include_startup_context
                    .unwrap_or(!attaches_existing_call),
                initial_items: params
                    .initial_items
                    .unwrap_or_default()
                    .into_iter()
                    .map(|item| ConversationTextParams {
                        text: item.text,
                        role: item.role,
                    })
                    .collect(),
                realtime_start_instructions: params.realtime_start_instructions,
                realtime_end_instructions: params.realtime_end_instructions,
                prompt: params.prompt,
                realtime_session_id: params.realtime_session_id,
                voice_session_id: params.voice_session_id,
                transport: params.transport.map(|transport| match transport {
                    ThreadRealtimeStartTransport::Websocket => {
                        ConversationStartTransport::Websocket
                    }
                    ThreadRealtimeStartTransport::Webrtc { sdp } => {
                        ConversationStartTransport::Webrtc { sdp }
                    }
                    ThreadRealtimeStartTransport::ExistingCall { call_id, .. } => {
                        ConversationStartTransport::ExistingCall {
                            call_id,
                            sideband_base_url,
                        }
                    }
                }),
                version: params.version,
            }),
        )
        .await
        .map_err(|err| internal_error(format!("failed to start realtime conversation: {err}")))?;
        Ok(Some(ThreadRealtimeStartResponse::default()))
    }

    async fn thread_realtime_append_audio_inner(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRealtimeAppendAudioParams,
    ) -> Result<Option<ThreadRealtimeAppendAudioResponse>, JSONRPCErrorError> {
        let Some((_, thread)) = self
            .prepare_realtime_conversation_thread(request_id, &params.thread_id)
            .await?
        else {
            return Ok(None);
        };
        self.submit_core_op(
            request_id,
            thread.as_ref(),
            Op::RealtimeConversationAudio(ConversationAudioParams {
                frame: params.audio.into(),
            }),
        )
        .await
        .map_err(|err| {
            internal_error(format!(
                "failed to append realtime conversation audio: {err}"
            ))
        })?;
        Ok(Some(ThreadRealtimeAppendAudioResponse::default()))
    }

    async fn thread_realtime_append_text_inner(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRealtimeAppendTextParams,
    ) -> Result<Option<ThreadRealtimeAppendTextResponse>, JSONRPCErrorError> {
        let Some((_, thread)) = self
            .prepare_realtime_conversation_thread(request_id, &params.thread_id)
            .await?
        else {
            return Ok(None);
        };
        self.submit_core_op(
            request_id,
            thread.as_ref(),
            Op::RealtimeConversationText(ConversationTextParams {
                text: params.text,
                role: params.role,
            }),
        )
        .await
        .map_err(|err| {
            internal_error(format!(
                "failed to append realtime conversation text: {err}"
            ))
        })?;
        Ok(Some(ThreadRealtimeAppendTextResponse::default()))
    }

    async fn thread_realtime_append_speech_inner(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRealtimeAppendSpeechParams,
    ) -> Result<Option<ThreadRealtimeAppendSpeechResponse>, JSONRPCErrorError> {
        let Some((_, thread)) = self
            .prepare_realtime_conversation_thread(request_id, &params.thread_id)
            .await?
        else {
            return Ok(None);
        };
        self.submit_core_op(
            request_id,
            thread.as_ref(),
            Op::RealtimeConversationSpeech(ConversationSpeechParams { text: params.text }),
        )
        .await
        .map_err(|err| {
            internal_error(format!(
                "failed to append realtime conversation speech: {err}"
            ))
        })?;
        Ok(Some(ThreadRealtimeAppendSpeechResponse::default()))
    }

    async fn thread_realtime_stop_inner(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRealtimeStopParams,
    ) -> Result<Option<ThreadRealtimeStopResponse>, JSONRPCErrorError> {
        let Some((_, thread)) = self
            .prepare_realtime_conversation_thread(request_id, &params.thread_id)
            .await?
        else {
            return Ok(None);
        };
        self.submit_core_op(request_id, thread.as_ref(), Op::RealtimeConversationClose)
            .await
            .map_err(|err| {
                internal_error(format!("failed to stop realtime conversation: {err}"))
            })?;
        Ok(Some(ThreadRealtimeStopResponse::default()))
    }

    fn build_review_turn(turn_id: String, display_text: String) -> Turn {
        let item = ThreadItem::untimed(ThreadItemPayload::UserMessage {
            id: turn_id.clone(),
            client_id: None,
            content: vec![V2UserInput::Text {
                text: display_text,
                text_elements: Vec::new(),
            }],
        });

        Turn {
            id: turn_id,
            client_turn_id: None,
            root_turn_id: None,
            items: vec![item],
            items_view: TurnItemsView::NotLoaded,
            error: None,
            status: TurnStatus::InProgress,
            started_at: None,
            completed_at: None,
            duration_ms: None,
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "register the interrupt before the listener can consume the validated turn's terminal event"
    )]
    async fn turn_interrupt_inner(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnInterruptParams,
    ) -> Result<Option<TurnInterruptResponse>, JSONRPCErrorError> {
        let TurnInterruptParams { thread_id, turn_id } = params;
        let (thread_uuid, thread) = self.load_thread(&thread_id).await?;

        // Startup interrupts have no target and are acknowledged on submission.
        if turn_id.is_empty() {
            self.submit_core_op(request_id, thread.as_ref(), Op::Interrupt)
                .await
                .map_err(|err| internal_error(format!("failed to interrupt startup: {err}")))?;
            return Ok(Some(TurnInterruptResponse {}));
        }

        // Reply when the target completes or aborts.
        let thread_state = self.thread_state_manager.thread_state(thread_uuid).await;
        let submit_interrupt = {
            let mut thread_state = thread_state.lock().await;
            // Serialize registration with listener shutdown. A handler may also have
            // loaded the old runtime before a replacement listener was installed.
            if thread_state.listener_shutdown
                || (thread_state.shutdown_drain.is_some()
                    && !thread_state.listener_matches(&thread))
            {
                return Err(invalid_request(
                    "thread runtime is no longer accepting interrupts",
                ));
            }
            let listener_turn_id = thread_state.active_turn_id();
            if let Some(active_turn_id) = listener_turn_id
                && active_turn_id != turn_id
            {
                return Err(invalid_request(format!(
                    "expected active turn id {turn_id} but found {active_turn_id}"
                )));
            }
            let terminal_turn_id = interrupt_terminal_turn_id(&thread_state, &turn_id)
                .ok_or_else(|| invalid_request("no active turn to interrupt"))?;
            let awaiting_review_delegate = thread_state
                .turn_summaries
                .get(terminal_turn_id)
                .is_some_and(|summary| summary.awaiting_review_delegate);
            let submit_interrupt = match thread.current_turn_id().await {
                // Core reserves the ID before it announces the turn.
                Some(id)
                    if id == terminal_turn_id
                        && (listener_turn_id.is_some()
                            || awaiting_review_delegate
                            || matches!(thread.agent_status().await, AgentStatus::Running)) =>
                {
                    true
                }
                // Core drops the slot before publishing TurnAborted.
                None if thread_state
                    .pending_interrupts
                    .iter()
                    .any(|(id, _)| id == terminal_turn_id) =>
                {
                    false
                }
                // Review entry can precede task registration. Other visible turns with
                // no Core slot are already finishing and only need the terminal reply.
                None if awaiting_review_delegate => true,
                None if listener_turn_id.is_some()
                    && thread_state.turn_summaries.contains_key(terminal_turn_id) =>
                {
                    false
                }
                Some(_) | None => return Err(invalid_request("no active turn to interrupt")),
            };
            let terminal_turn_id = terminal_turn_id.to_owned();
            thread_state
                .pending_interrupts
                .push((terminal_turn_id, request_id.clone()));
            submit_interrupt
        };

        self.outgoing
            .record_request_turn_id(request_id, &turn_id)
            .await;
        if !submit_interrupt {
            return Ok(None);
        }

        match self
            .submit_core_op(request_id, thread.as_ref(), Op::Interrupt)
            .await
        {
            Ok(_) => Ok(None),
            Err(err) => {
                let mut state = thread_state.lock().await;
                let Some(index) = state
                    .pending_interrupts
                    .iter()
                    .position(|(_, id)| id == request_id)
                else {
                    // The listener already settled this request.
                    return Ok(None);
                };
                state.pending_interrupts.remove(index);
                Err(internal_error(format!("failed to interrupt turn: {err}")))
            }
        }
    }

    fn listener_task_context(&self) -> ListenerTaskContext {
        ListenerTaskContext {
            thread_manager: Arc::clone(&self.thread_manager),
            thread_store: Arc::clone(&self.thread_store),
            thread_state_manager: self.thread_state_manager.clone(),
            outgoing: Arc::clone(&self.outgoing),
            pending_thread_unloads: Arc::clone(&self.pending_thread_unloads),
            thread_watch_manager: self.thread_watch_manager.clone(),
            codex_home: self.config.codex_home.to_path_buf(),
            skills_watcher: Arc::clone(&self.skills_watcher),
            turn_cost_worker: self.turn_cost_worker.clone(),
        }
    }

    async fn ensure_conversation_listener(
        &self,
        conversation_id: ThreadId,
        connection_id: ConnectionId,
        raw_events_enabled: bool,
    ) -> Result<EnsureConversationListenerResult, JSONRPCErrorError> {
        super::thread_lifecycle::ensure_conversation_listener(
            self.listener_task_context(),
            conversation_id,
            connection_id,
            raw_events_enabled,
        )
        .await
    }
}

fn interrupt_terminal_turn_id<'a>(state: &'a ThreadState, turn_id: &'a str) -> Option<&'a str> {
    let terminal_id = if state.forwarded_turn_id.as_deref() == Some(turn_id) {
        // History can still name the delegate after the outer turn has finished.
        let outer_id = state.last_started_turn_id.as_deref()?;
        if !state.turn_summaries.contains_key(outer_id) {
            return None;
        }
        outer_id
    } else {
        turn_id
    };
    (state.last_terminal_turn_id.as_deref() != Some(terminal_id)).then_some(terminal_id)
}

#[cfg(test)]
#[path = "turn_interrupt_tests.rs"]
mod turn_interrupt_tests;
