//! Builds and sends foreground and speculative remote V2 compaction attempts.
//! Only known legacy compaction models omit final-answer schemas.

use crate::context::UserGoalUpdate;
use codex_login::AuthOwner;
use codex_protocol::ResponseItemId;
use codex_protocol::openai_models::CatalogModel;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::sync::Arc;

use super::CompactionRequestTransport;
use super::RemoteCompactionV2Output;
use super::run_remote_compaction_request_v2;
use crate::Prompt;
use crate::client::ModelClientSession;
use crate::compact::CompactionAnalyticsDetails;
use crate::compact_remote_history::trim_function_call_history_to_fit_context_window;
use crate::context::world_state::WorldState;
use crate::context_manager::ContextManager;
use crate::context_manager::rejected_audio;
use crate::context_manager::replace_unresolvable_media_files;
use crate::responses_metadata::CompactionTurnMetadata;
use crate::session::CompactionPrefix;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use codex_analytics::CompactionImplementation;
use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_analytics::CompactionTrigger;
use codex_history::CodexHarnessMetadata;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TokenUsage;
use codex_rollout_trace::CompactionTraceContext;
use codex_tools::ToolSpec;
use tokio_util::sync::CancellationToken;
use tracing::info;

pub(super) struct RemoteCompactV2Attempt {
    pub(super) rejected_audio_file_ids: BTreeSet<String>,
    pub(super) input_goal_ids: HashSet<ResponseItemId>,
    pub(super) trace_input_history: Option<Vec<ResponseItem>>,
    pub(super) prompt_input: Vec<ResponseItem>,
    pub(super) prompt_input_metadata: Vec<Option<CodexHarnessMetadata>>,
    pub(super) compaction_output: ResponseItem,
    pub(super) compaction_response_id: String,
    pub(super) token_usage: Option<TokenUsage>,
    /// Keeps a session created for standalone compaction alive through lifecycle completion.
    pub(super) owned_client_session: Option<ModelClientSession>,
}

pub(super) enum RemoteCompactV2AttemptInput<'a> {
    Foreground(Option<&'a mut ModelClientSession>),
    Background(Box<BackgroundCompactionInput>),
}

pub(crate) struct BackgroundCompactionCandidate {
    pub(crate) prefix: CompactionPrefix,
    pub(super) model_info: Arc<CatalogModel>,
    pub(super) cutoff_world_state: Arc<WorldState>,
    pub(super) attempt: RemoteCompactV2Attempt,
}

pub(crate) struct BackgroundCompactionInput {
    prefix: CompactionPrefix,
    turn_state: Option<String>,
    window: (String, u64, codex_protocol::ContextWindowId),
    base_instructions: BaseInstructions,
    input: Vec<ResponseItem>,
    metadata: Vec<Option<CodexHarnessMetadata>>,
}

pub(super) async fn run_remote_compact_v2_attempt(
    request: &mut crate::hook_runtime::sampling::SamplingRequest,
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    compaction_trace: &CompactionTraceContext,
    compaction_metadata: CompactionTurnMetadata,
    analytics_details: &mut CompactionAnalyticsDetails,
    input: RemoteCompactV2AttemptInput<'_>,
) -> CodexResult<RemoteCompactV2Attempt> {
    let turn_context = &step_context.turn;
    let mut owned_client_session = None;
    let (
        model_info,
        input_goal_ids,
        trace_input_history,
        base_instructions,
        mut input,
        mut prompt_input_metadata,
        mut transport,
        captured_window,
    ) = match input {
        RemoteCompactV2AttemptInput::Foreground(client_session) => {
            let model_info = turn_context.model_info();
            let mut history = sess.clone_history().await;
            let input_goal_ids = UserGoalUpdate::message_ids(history.raw_items());
            let tools_in_history = step_context.incremental_tools_feature().is_some()
                && history.has_tool_declarations();
            let base_instructions = if tools_in_history {
                BaseInstructions {
                    text: String::new(),
                    provenance: None,
                }
            } else {
                sess.get_prompt_base_instructions().await
            };
            let (rewritten_outputs, estimated_deleted_tokens) =
                trim_function_call_history_to_fit_context_window(
                    &mut history,
                    turn_context,
                    turn_context.model_context_window(),
                    &base_instructions,
                );
            if rewritten_outputs > 0 {
                info!(
                    turn_id = %turn_context.sub_id,
                    rewritten_outputs,
                    "rewrote history outputs before remote compaction v2"
                );
            }
            if estimated_deleted_tokens > 0 {
                let max_local_deleted_tokens = sess.estimated_tokens_since_last_usage().await;
                analytics_details.active_context_tokens_before = analytics_details
                    .active_context_tokens_before
                    .map(|active_context_tokens_before| {
                        active_context_tokens_before
                            .saturating_sub(estimated_deleted_tokens.min(max_local_deleted_tokens))
                    });
            }
            let trace_input_history = compaction_trace
                .is_enabled()
                .then(|| history.raw_items().cloned().collect());
            let (mut input, metadata): (Vec<_>, Vec<_>) = history
                .for_prompt_annotated(
                    &model_info.input_modalities,
                    sess.services.image_store.as_ref(),
                )
                .await
                .into_iter()
                .map(|envelope| (envelope.item, envelope.metadata))
                .unzip();
            sess.services
                .executed_tool_calls
                .attach_to_compaction_prompt(&mut input);
            let client_session = client_session.unwrap_or_else(|| {
                owned_client_session.insert(sess.services.model_client.new_session())
            });
            (
                model_info,
                input_goal_ids,
                trace_input_history,
                base_instructions,
                input,
                metadata,
                CompactionRequestTransport::Foreground(client_session, compaction_metadata.phase()),
                None,
            )
        }
        RemoteCompactV2AttemptInput::Background(input) => (
            &step_context.settings.model_info,
            UserGoalUpdate::message_ids(input.input.iter()),
            None,
            input.base_instructions,
            input.input,
            input.metadata,
            CompactionRequestTransport::Background(input.turn_state, input.prefix.auth_owner),
            Some(input.window),
        ),
    };
    let mut unavailable =
        rejected_audio::unavailable_file_audio(&input, sess.services.image_store.as_ref()).await;
    let budget_audio = crate::compact_audio::applies(turn_context, &model_info.input_modalities);
    let durations =
        if budget_audio && crate::compact_audio::proactive_trimming_enabled(turn_context) {
            Some(crate::session::file_audio::snapshot(sess).await)
        } else {
            None
        };
    // If the preferred file has expired, older recordings omitted for space
    // may fit again. Keep the original pairs only for a budgeted file retry.
    let over_budget = durations
        .as_deref()
        .filter(|d| crate::compact_audio::request_exceeds_budget(&input, d));
    let mut untrimmed = over_budget
        .filter(|_| {
            input
                .iter()
                .any(|item| item.file_audio_ids().next().is_some())
        })
        .map(|_| (input.clone(), prompt_input_metadata.clone()));
    rejected_audio::project_compaction_audio(
        &mut input,
        &mut prompt_input_metadata,
        &unavailable,
        over_budget,
    );
    let tools_in_history = step_context.incremental_tools_feature().is_some()
        && input
            .iter()
            .any(|item| matches!(item, ResponseItem::AdditionalTools { .. }));
    let tool_router = &step_context.tool_router;
    // Bedrock uses the same model names with an `openai.` prefix.
    let compaction_model = model_info
        .slug
        .strip_prefix("openai.")
        .unwrap_or(&model_info.slug);
    // These legacy families summarize on the final channel; GPT-5.2-Codex does not.
    // All other models, including future names, are assumed to have a separate summary channel.
    let uses_legacy_compaction = compaction_model == "gpt-5"
        || compaction_model.starts_with("gpt-5-")
        || compaction_model == "gpt-5.1"
        || compaction_model.starts_with("gpt-5.1-")
        || ((compaction_model == "gpt-5.2" || compaction_model.starts_with("gpt-5.2-"))
            && !compaction_model.starts_with("gpt-5.2-codex"))
        || compaction_model == "gpt-5.4-nano"
        || compaction_model.starts_with("gpt-5.4-nano-");
    let mut prompt = Arc::new(Prompt {
        input,
        tools: if tools_in_history {
            tool_router
                .model_visible_specs()
                .iter()
                .filter(|tool| matches!(tool, ToolSpec::WebSearch { .. }))
                .cloned()
                .collect()
        } else {
            tool_router.model_visible_specs()
        },
        parallel_tool_calls: true,
        base_instructions,
        // Preserve the cached output-format prefix except for known legacy compaction models.
        output_schema: if uses_legacy_compaction {
            None
        } else {
            turn_context.final_output_json_schema.clone()
        },
        output_schema_strict: !crate::guardian::is_basic_session_source(
            &turn_context.session_source,
        ),
        prompt_cache_ttl: turn_context.prompt_cache_ttl,
        cyber_access_program: turn_context.cyber_access_program,
        saved_program: turn_context.extension_data.get(),
        retry_route: turn_context.extension_data.get(),
    });

    let mut responses_metadata = match captured_window {
        Some(window) => {
            sess.compaction_responses_metadata_for_window(step_context, compaction_metadata, window)
        }
        None => {
            sess.compaction_responses_metadata(step_context, compaction_metadata)
                .await
        }
    };
    responses_metadata.tool_namespaces_info = tool_router.tool_namespaces_info().cloned();
    let mut audio_retries = 0;
    let mut retried_file = false;
    let RemoteCompactionV2Output {
        compaction_output,
        response_id,
        token_usage,
    } = loop {
        // Recompute attribution against each smaller request. A file that
        // disappears after preflight still gets at most one file retry.
        let submitted_audio = rejected_audio::SubmittedFileAudio::from_request(
            &prompt.input,
            /*accepted*/ None,
            prompt
                .input
                .iter()
                .zip(&prompt_input_metadata)
                .filter_map(|(item, metadata)| {
                    rejected_audio::clear_checkpoint(item, metadata.as_ref())
                }),
        );
        Arc::make_mut(&mut prompt)
            .input
            .push(ResponseItem::CompactionTrigger {});
        // A retry can edit its input while the worker still holds this attempt's snapshot.
        let trace_prompt = Arc::clone(&prompt);
        let trace_model = model_info.slug.clone();
        let trace_attempt = compaction_trace.start_attempt(move || {
            serde_json::json!({
                "model": trace_model,
                "instructions": trace_prompt.base_instructions.text.as_str(),
                "input": &trace_prompt.input,
                "parallel_tool_calls": trace_prompt.parallel_tool_calls,
            })
        });
        let compaction_output_result = run_remote_compaction_request_v2(
            request,
            sess,
            step_context,
            &prompt,
            &responses_metadata,
            &mut transport,
            submitted_audio.as_ref(),
        )
        .await;
        trace_attempt.record_result(
            compaction_output_result
                .as_ref()
                .map(|output| std::slice::from_ref(&output.compaction_output)),
        );
        let error = match compaction_output_result {
            Ok(output) => break output,
            Err(error) => error,
        };
        let input = &mut Arc::make_mut(&mut prompt).input;
        input.pop(); // A compaction trigger belongs only to the request.
        if budget_audio && crate::compact_audio::combined_limit(error.details()) {
            // A later file rejection can free room even when the first
            // request fit our estimate and only Responses detected overflow.
            if !retried_file && submitted_audio.is_some() && untrimmed.is_none() {
                untrimmed = Some((input.clone(), prompt_input_metadata.clone()));
            }
            if !crate::compact_audio::retry_compaction(
                error.details(),
                &mut audio_retries,
                turn_context.history_sequence_at_start,
                input,
                &mut prompt_input_metadata,
            ) {
                return Err(error);
            }
            if let CompactionRequestTransport::Foreground(client, _) = &mut transport {
                client.discard_websocket_continuation("audio_retry");
            }
            continue;
        }
        let rejected_id = submitted_audio
            .filter(|_| !retried_file)
            .and_then(|audio| audio.rejected_file_id(error.details()))
            .ok_or(error)?;
        retried_file = true;
        unavailable.insert(rejected_id);
        if let Some((original, metadata)) = untrimmed.take() {
            *input = original;
            prompt_input_metadata = metadata;
        }
        rejected_audio::project_compaction_audio(
            input,
            &mut prompt_input_metadata,
            &unavailable,
            durations.as_deref(),
        );
    };
    let mut prompt_input = Arc::unwrap_or_clone(prompt).input;
    prompt_input.pop(); // Exclude the request-only trigger from checkpoint history.
    Ok(RemoteCompactV2Attempt {
        rejected_audio_file_ids: unavailable,
        input_goal_ids,
        trace_input_history,
        prompt_input,
        prompt_input_metadata,
        compaction_output,
        compaction_response_id: response_id,
        token_usage,
        owned_client_session,
    })
}

// Defer normalization and attribution until the caller releases the session lock.
pub(crate) async fn capture_background_input(
    sess: &Session,
    step_context: &StepContext,
    mut snapshot: ContextManager,
    base_instructions: BaseInstructions,
    turn_state: Option<String>,
    auth_owner: Option<AuthOwner>,
    window: (String, u64, codex_protocol::ContextWindowId),
) -> BackgroundCompactionInput {
    let base_instructions =
        if step_context.incremental_tools_feature().is_some() && snapshot.has_tool_declarations() {
            BaseInstructions {
                text: String::new(),
                provenance: None,
            }
        } else {
            base_instructions
        };
    let prefix = CompactionPrefix {
        generation: snapshot.history_version(),
        len: snapshot.annotated_items().len(),
        auth_owner,
    };
    trim_function_call_history_to_fit_context_window(
        &mut snapshot,
        &step_context.turn,
        step_context.settings.model_info.usable_context_window(),
        &base_instructions,
    );
    snapshot.normalize_history(&step_context.settings.model_info.input_modalities);
    snapshot.project_file_audio_for_prompt();
    let (mut input, metadata): (Vec<_>, Vec<_>) = snapshot
        .into_annotated_items()
        .into_iter()
        .map(|envelope| (envelope.item, envelope.metadata))
        .unzip();
    sess.services
        .executed_tool_calls
        .attach_to_compaction_prompt(&mut input);
    BackgroundCompactionInput {
        prefix,
        turn_state,
        window,
        base_instructions,
        input,
        metadata,
    }
}

pub(crate) async fn run_background_compaction(
    sess: &Arc<Session>,
    step_context: Arc<StepContext>,
    cutoff_world_state: Arc<WorldState>,
    phase: CompactionPhase,
    mut prepared_input: BackgroundCompactionInput,
    shutdown_cancellation: &CancellationToken,
) -> CodexResult<BackgroundCompactionCandidate> {
    tokio::select! {
        _ = shutdown_cancellation.cancelled() => return Err(CodexErr::TurnAborted),
        () = replace_unresolvable_media_files(
            prepared_input.input.iter_mut(),
            sess.services.image_store.as_ref(),
        ) => {},
    }
    let prefix = prepared_input.prefix.clone();
    let metadata = CompactionTurnMetadata::new(
        CompactionTrigger::Auto,
        CompactionReason::ContextLimit,
        CompactionImplementation::ResponsesCompactionV2,
        phase,
    );
    let mut request = crate::hook_runtime::sampling::SamplingRequest::new(
        codex_hooks::SamplingKind::BackgroundCompaction,
    );
    let attempt = run_remote_compact_v2_attempt(
        &mut request,
        sess,
        &step_context,
        &CompactionTraceContext::disabled(),
        metadata,
        &mut CompactionAnalyticsDetails::default(),
        RemoteCompactV2AttemptInput::Background(Box::new(prepared_input)),
    )
    .await?;
    Ok(BackgroundCompactionCandidate {
        prefix,
        model_info: Arc::clone(&step_context.settings.model_info),
        cutoff_world_state,
        attempt,
    })
}
