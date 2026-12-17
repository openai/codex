use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crate::client::ModelClientSession;
use crate::client::SamplingOptions;
use crate::client_common::Prompt;
use crate::client_common::ResponseEvent;
use crate::client_common::SamplingStream;
use crate::compact::run_inline_auto_compact_task;
use crate::compact_remote_v2::BackgroundCompactionCandidate;
use crate::compact_remote_v2::CompactionFallback;
use crate::compact_remote_v2::run_inline_remote_auto_compact_task as run_inline_remote_auto_compact_task_v2;
use crate::connectors;
use crate::context::ContextualUserFragment;
use crate::context::UserVerificationNotice;
use crate::context::world_state::AdditionalContextState;
use crate::context_manager::rejected_audio;
use crate::cyber_access_program;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::feedback_tags;
use crate::hook_environment_executor::with_environment_hooks;
use crate::hook_runtime::drain_async_hook_results;
use crate::hook_runtime::inspect_pending_input;
use crate::hook_runtime::legacy_notify_input_messages;
use crate::hook_runtime::record_additional_contexts;
use crate::hook_runtime::record_pending_input;
use crate::hook_runtime::run_legacy_after_agent_hook;
use crate::hook_runtime::run_pending_session_start_hooks;
use crate::hook_runtime::run_turn_stop_hooks;
use crate::hook_runtime::sampling::SamplingRequest;
use crate::mcp_skill_dependencies::maybe_prompt_and_install_mcp_dependencies;
use crate::mentions::build_connector_slug_counts;
use crate::mentions::collect_explicit_app_ids;
use crate::mentions::collect_explicit_plugin_mentions;
use crate::mentions::collect_tool_mentions_from_messages;
use crate::plugins::build_plugin_injections;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::responses_metadata::CodexResponsesRequestKind;
use crate::responses_retry::ResponsesStreamRequest;
use crate::responses_retry::ResponsesStreamRetryState;
use crate::responses_retry::handle_response_stream_error;
use crate::responses_retry::is_terminal_sampling_outcome;
use crate::responses_retry::terminal_error_event;
use crate::rollout_budget::ResponseWork;
use crate::rollout_budget::TurnWork;
use crate::session::InputQueueEntry;
use crate::session::PreviousTurnSettings;
use crate::session::SubmittedAdditionalContext;
use crate::session::TurnInput;
use crate::session::daemon_recovery::RecordedTurnInput;
use crate::session::input_queue::PendingInputInFlight;
use crate::session::sampling_interrupt::SamplingInterrupt;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::skills::emit_explicit_skill_invocations;
use crate::stream_events_utils::AssistantText;
use crate::stream_events_utils::HandleOutputCtx;
use crate::stream_events_utils::TurnItemContributorPolicy;
use crate::stream_events_utils::finalize_non_tool_response_item;
use crate::stream_events_utils::handle_non_tool_response_item;
use crate::stream_events_utils::handle_output_item_done;
use crate::stream_events_utils::last_assistant_message_from_item;
use crate::stream_events_utils::mark_thread_memory_mode_polluted_if_external_context;
use crate::stream_events_utils::raw_assistant_output_text_from_item;
use crate::stream_events_utils::record_completed_response_item_with_finalized_facts;
use crate::tasks::emit_compact_metric;
use crate::tools::ToolRouter;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::registry::ToolArgumentDiffConsumer;
use crate::tools::router::ToolSuggestCandidates;
use crate::tools::router::ToolSuggestPresentation;
use crate::tools::router::record_registration_metrics;
use crate::tools::spec_plan::build_tool_router;
use crate::turn_diff_tracker::TurnDiffTracker;
use crate::turn_metadata::SampleResult;
use crate::util::error_or_panic;
use codex_analytics::AppInvocation;
use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_analytics::InvocationType;
use codex_analytics::TurnResolvedConfigFact;
use codex_analytics::build_track_events_context;
use codex_async_utils::OrCancelExt;
use codex_connectors::AppToolPolicyEvaluator;
use codex_core_plugins::RecommendedPluginCandidatesInput;
use codex_extension_api::ExtensionData;
use codex_extension_api::SessionIsolation;
use codex_extension_api::TurnInputContext;
use codex_extension_api::TurnInputEnvironment;
use codex_features::Feature;
use codex_file_system::EnvironmentAccess;
use codex_file_system::FindUpErrorPolicy;
use codex_file_system::find_nearest_ancestor_with_markers;
use codex_history::ResponseItemEnvelope;
use codex_hooks::SamplingKind;
use codex_login::CodexAuth;
use codex_model_provider::RemoteCompactionSupport;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::error::UsageLimitReachedError;
use codex_protocol::items::FunctionCallOutputItem;
use codex_protocol::items::FunctionCallOutputKind;
use codex_protocol::items::PlanItem;
use codex_protocol::items::TurnItem;
use codex_protocol::items::build_hook_prompt_message;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::protocol::AdditionalContextKind;
use codex_protocol::protocol::AgentMessageContentDeltaEvent;
use codex_protocol::protocol::AgentReasoningSectionBreakEvent;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookExecutionMode;
use codex_protocol::protocol::InternalSessionSource;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::PlanDeltaEvent;
use codex_protocol::protocol::ReasoningContentDeltaEvent;
use codex_protocol::protocol::ReasoningRawContentDeltaEvent;
use codex_protocol::protocol::SafetyBufferingEvent;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::WarningEvent;
use codex_protocol::user_input::UserInput;
use codex_skills::ToolMentionKind;
use codex_skills::app_id_from_path;
use codex_skills::build_skill_name_counts;
use codex_skills::collect_explicit_skill_mentions;
use codex_skills::tool_kind_for_path;
use codex_skills_extension::HostSkillPrompts;
use codex_skills_extension::HostSkillsSnapshot;
use codex_skills_extension::InjectedHostSkillPrompts;
use codex_skills_extension::validate_required_skills;
use codex_thread_store::PersistContext;
use codex_tools::DiscoverableTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_tools::filter_request_plugin_install_discoverable_tools_for_client;
use codex_user_input::ResolvedUserInput;
use codex_utils_output_truncation::approx_tokens_from_byte_count;
use codex_utils_path_uri::PathUri;
use codex_utils_stream_parser::AssistantTextChunk;
use codex_utils_stream_parser::AssistantTextStreamParser;
use codex_utils_stream_parser::ProposedPlanSegment;
use codex_utils_stream_parser::extract_proposed_plan_text;
use codex_utils_stream_parser::strip_citations;
use futures::prelude::*;
use futures::stream::FuturesOrdered;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::error;
use tracing::field;
use tracing::info;
use tracing::instrument;
use tracing::trace;
use tracing::trace_span;
use tracing::warn;
use uuid::Uuid;

const POST_SAMPLING_TOKEN_ESTIMATE_TARGET: &str = "codex_core::post_sampling_token_estimate";

/// Explicit MCP startup requirements retained across restarts within one user turn.
#[derive(Default)]
pub(crate) struct McpStartupRequirements {
    required_servers: Vec<String>,
    required_plugins: HashSet<String>,
}

/// Keep the initial input recoverable while a startup step can block.
async fn preserve_initial_input_during<T>(
    sess: &Session,
    turn_context: &Arc<TurnContext>,
    input: &mut Vec<TurnInput>,
    can_block: bool,
    prepare: impl Future<Output = T>,
) -> CodexResult<T> {
    // A context-only submission still needs Some([]) so suspension records its context.
    if !can_block
        || (input.is_empty()
            && turn_context
                .extension_data
                .get::<SubmittedAdditionalContext>()
                .is_none())
    {
        return Ok(prepare.await);
    }

    // Suspension can detach the task before we acquire the lock. Park the input
    // first: cleanup reads this same context after joining the task.
    turn_context.park_initial_input(std::mem::take(input));
    let lock_active_turn = async || {
        let active = sess.active_turn.lock().await;
        active
            .as_ref()
            .and_then(|turn| turn.task.as_ref())
            .filter(|task| Arc::ptr_eq(&task.turn_context, turn_context))
            .ok_or_else(|| CodexErr::new(CodexErrorDetails::TurnAborted))?;
        Ok::<_, CodexErr>(active)
    };

    drop(lock_active_turn().await?);
    let result = prepare.await;
    // Reclaim under the same lock as suspension. Only the winner records the input.
    let _active = lock_active_turn().await?;
    *input = turn_context
        .take_initial_input()
        .ok_or_else(|| CodexErr::Fatal("initial input missing after turn preparation".into()))?;
    Ok(result)
}

/// Takes initial turn input and runs a loop where, at each sampling request,
/// the model replies with either:
///
/// - requested function calls
/// - an assistant message
///
/// While it is possible for the model to return multiple of these items in a
/// single sampling request, in practice, we generally one item per sampling request:
///
/// - If the model requests a function call, we execute it and send the output
///   back to the model in the next sampling request.
/// - If the model sends only an assistant message, we record it in the
///   conversation history and consider the turn complete.
///
pub(crate) async fn run_turn(
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
    mut input: Vec<TurnInput>,
    mcp_startup_requirements: &mut McpStartupRequirements,
    prewarmed_client_session: Option<ModelClientSession>,
    cancellation_token: CancellationToken,
) -> CodexResult<Option<String>> {
    let model_info = turn_context.capture_current_model_info();
    if !model_info.input_modalities.contains(&InputModality::Audio)
        && input.iter().any(turn_input_has_uploaded_audio_file)
    {
        let result = run_hooks_and_record_input_entries(
            &sess,
            &turn_context,
            &model_info,
            Some(&input),
            /*pending_input*/ &[],
            PersistContext::TurnStart,
        )
        .await;
        return match result {
            Err(err) => Err(err),
            Ok(_) => Err(unsupported_uploaded_audio_error()),
        };
    }
    let auto_compaction_enabled = sess.allows_auto_compaction();
    let auto_summarization_enabled =
        auto_compaction_enabled && !turn_context.config.features.enabled(Feature::TokenBudget);
    if crate::guardian::is_basic_session_source(&turn_context.session_source) {
        crate::guardian::check_pending_guardian_input(&sess, &turn_context).await?;
    }
    // Record results from hooks that finished after the previous turn before this turn's user prompt.
    drain_async_hook_results(&sess, &turn_context, /*before_user_prompt*/ true).await;

    let mut client_session =
        prewarmed_client_session.unwrap_or_else(|| sess.services.model_client.new_session());
    let reads_host_roster = sess.host_roster_reader(&turn_context).is_some();
    // Reserve room for user text without preparing attachments or adding the input
    // to the history being summarized.
    // TODO(ccunningham): Also account for pending world-state changes and reinjection.
    let pending_tokens = if auto_summarization_enabled {
        let text_bytes = user_input_items(&input)
            .filter_map(ResolvedUserInput::as_text)
            .map(str::len)
            .sum();
        i64::try_from(approx_tokens_from_byte_count(text_bytes)).unwrap_or(i64::MAX)
    } else {
        // Token-budget resets discard history, so keep using recorded usage alone.
        0
    };
    if auto_compaction_enabled
        && let Err(err) = preserve_initial_input_during(
            &sess,
            &turn_context,
            &mut input,
            reads_host_roster,
            run_pre_sampling_compact(
                &sess,
                &turn_context,
                &mut client_session,
                &cancellation_token,
                pending_tokens,
            ),
        )
        .await?
    {
        // Compaction runs before the new input is recorded, so preserve it on every failure.
        let _ = run_hooks_and_record_input_entries(
            &sess,
            &turn_context,
            &turn_context.capture_current_model_info(),
            Some(&input),
            /*pending_input*/ &[],
            PersistContext::Standard,
        )
        .await;
        if crate::tasks::ends_turn_as_interrupted(&err) {
            return Err(err);
        }
        if matches!(err.details(), CodexErrorDetails::ToolCollision(_)) {
            return Err(err);
        }
        let error = err.to_codex_protocol_error();
        sess.emit_turn_error_lifecycle(turn_context.as_ref(), error.clone(), err.details())
            .await;
        // Publish the failure only after prompt hooks finish, so clients cannot react to
        // an error by steering follow-up input into a turn still preserving its prompt.
        let message_prefix = match turn_context.provider.capabilities().remote_compaction {
            RemoteCompactionSupport::V2 => Some("Error running remote compact task".to_string()),
            RemoteCompactionSupport::Unsupported => None,
        };
        sess.send_event(
            turn_context.as_ref(),
            EventMsg::Error(terminal_error_event(&err, message_prefix)),
        )
        .await;
        error!("Failed to run pre-sampling compact");
        return Ok(None);
    }

    let user_input = input_for_extensions(&input);
    let allow_plugin_mentions = sess.isolation != SessionIsolation::Explicit
        && !crate::guardian::is_basic_session_source(&turn_context.session_source);
    let McpStartupRequirements {
        required_servers,
        required_plugins,
    } = mcp_startup_requirements;
    if allow_plugin_mentions {
        required_plugins.extend(crate::plugins::collect_explicit_plugin_ids(&user_input));
    }
    let (input_required_servers, mentioned_plugins) =
        match required_mcp_servers_for_input(&sess, turn_context.as_ref(), &user_input)
            .or_cancel(&cancellation_token)
            .await
        {
            Ok(requirements) => requirements,
            Err(err) => {
                let _ = run_hooks_and_record_input_entries(
                    &sess,
                    &turn_context,
                    &turn_context.capture_current_model_info(),
                    Some(&input),
                    /*pending_input*/ &[],
                    PersistContext::Standard,
                )
                .await;
                return Err(err.into());
            }
        };

    required_servers.extend(input_required_servers);
    required_servers.sort_unstable();
    required_servers.dedup();

    // run_turn owns the step used to seed context and make the first sampling request.
    let first_step_context = match sess
        .capture_step_context_with_required_mcp_servers(
            Arc::clone(&turn_context),
            &cancellation_token,
            required_servers,
            required_plugins,
        )
        .await
    {
        Ok(step_context) => step_context,
        Err(err) if crate::tasks::ends_turn_as_interrupted(&err) => {
            let _ = run_hooks_and_record_input_entries(
                &sess,
                &turn_context,
                &turn_context.capture_current_model_info(),
                Some(&input),
                /*pending_input*/ &[],
                PersistContext::Standard,
            )
            .await;
            return Err(err);
        }
        Err(err) => return Err(err),
    };
    // Reopened turns can reuse the extension store after a blocked prompt.
    turn_context
        .extension_data
        .remove::<crate::context::world_state::WorldState>();
    let mut world_state = preserve_initial_input_during(
        &sess,
        &turn_context,
        &mut input,
        reads_host_roster,
        sess.record_step_context(
            first_step_context.as_ref(),
            first_step_context.loaded_agents_md.is_some()
                && !crate::guardian::is_basic_session_source(&turn_context.session_source),
        ),
    )
    .await??;

    if run_pending_session_start_hooks(&sess, &turn_context, &cancellation_token).await {
        // A queued steer can reuse this turn context after the initial input is discarded.
        turn_context
            .extension_data
            .remove::<SubmittedAdditionalContext>();
        return Ok(None);
    }
    if crate::guardian::is_basic_session_source(&turn_context.session_source)
        && let Err(error) = crate::guardian::finalize_guardian_input(
            &sess,
            &first_step_context,
            &mut input,
            codex_guardian_context::HistoryTruncation::Preserve,
        )
        .await
    {
        // Token-budget compaction resets history, which can discard the evidence
        // referenced by a pending delta review. Leave budget failures unreusable.
        if !auto_summarization_enabled
            || !matches!(error.details(), CodexErrorDetails::ContextWindowExceeded)
        {
            return Err(error);
        }
        // Incoming evidence can overflow even below the normal history
        // threshold. Keep it pending while compacting, then select once more.
        sess.services
            .thread_extension_data
            .insert(crate::guardian::ExhaustedReviewBudget::Compacting);
        run_auto_compact(
            &sess,
            Arc::clone(&first_step_context),
            Arc::clone(&first_step_context),
            &mut client_session,
            CompactionReason::ContextLimit,
            CompactionPhase::PreTurn,
            /*candidate*/ None,
            CompactionFallback::Foreground,
        )
        .await?;
        world_state = sess
            .record_step_context(first_step_context.as_ref(), /*with_input*/ false)
            .await?;
        crate::guardian::finalize_guardian_input(
            &sess,
            &first_step_context,
            &mut input,
            codex_guardian_context::HistoryTruncation::Allow,
        )
        .await?;
    }
    let mut can_drain_pending_input = input.is_empty();
    if run_hooks_and_record_input_entries(
        &sess,
        &turn_context,
        &first_step_context.settings.model_info,
        Some(&input),
        /*pending_input*/ &[],
        PersistContext::TurnStart,
    )
    .await?
    .blocked
    {
        return Ok(None);
    }

    // Guardian can replace its submitted prompt with response items during finalization.
    // Those skip UserInput telemetry above, so emit the saved prompt after acceptance.
    if crate::guardian::is_basic_session_source(&turn_context.session_source)
        && !user_input.is_empty()
        && input
            .iter()
            .all(|item| matches!(item, TurnInput::ResponseItem(_)))
    {
        turn_context.session_telemetry.user_prompt(&user_input);
    }

    // Neither extension setup nor diff path discovery should delay recording accepted input.
    let (extensions, display_roots) = tokio::join!(
        build_skills_and_plugins(
            &sess,
            first_step_context.as_ref(),
            &user_input,
            &mentioned_plugins,
            &cancellation_token,
        ),
        cancellation_token
            .run_until_cancelled(turn_diff_display_roots(first_step_context.as_ref())),
    );
    drop(user_input);
    let (Some((injection_items, explicitly_enabled_connectors)), Some(display_roots)) =
        (extensions, display_roots)
    else {
        return Ok(None);
    };

    // Only speculate after hooks accept the turn, using its finalized tools and permissions.
    {
        let mut state = sess.state.lock().await;
        if state.shell_snapshot_prewarm.is_none() {
            state.shell_snapshot_prewarm =
                sess.prewarm_shell_snapshots(first_step_context.as_ref());
        }
    }

    sess.merge_connector_selection(explicitly_enabled_connectors.clone())
        .await;
    sess.set_previous_turn_settings(Some(PreviousTurnSettings {
        model: turn_context.model_info().slug.clone(),
        cyber_access_program: turn_context.cyber_access_program,
        comp_hash: turn_context.model_info().comp_hash.clone(),
        realtime_active: Some(turn_context.realtime_active),
    }))
    .await;
    for response_item in injection_items {
        sess.record_conversation_items(
            &turn_context,
            &first_step_context.settings.model_info,
            std::slice::from_ref(&response_item),
        )
        .await;
    }

    if super::async_compaction::enabled(&sess, &turn_context) {
        let token_status = super::context_window::context_window_token_status(
            sess.as_ref(),
            turn_context.as_ref(),
        )
        .await;
        super::async_compaction::maybe_start(
            &sess,
            &first_step_context,
            &world_state,
            CompactionPhase::PreTurn,
            &cancellation_token,
            &token_status,
            client_session.turn_state_with_auth_owner(),
        )
        .await;
    }
    track_turn_resolved_config_analytics(&sess, &first_step_context, &input).await;
    // Sampling reads history, so the original input need not stay alive across model calls.
    drop(input);

    let mut last_agent_message: Option<String> = None;
    let mut work = TurnWork::new(
        &sess.services.budget_policy,
        sess.thread_id(),
        &turn_context.sub_id,
        &turn_context.session_source,
    );
    let mut completion_hooks = TurnCompletionHooks::default();
    let mut stop_hook_active = false;
    // A steer can reopen sampling within the same turn. Keep its aggregate until the turn ends.
    let turn_diff_tracker = turn_context.extension_data.get_or_init(|| {
        let subscribed = sess
            .services
            .live_thread
            .as_ref()
            .is_some_and(|thread| thread.file_edit_subscriber().is_some());
        tokio::sync::Mutex::new(if subscribed {
            TurnDiffTracker::with_file_edits()
        } else {
            TurnDiffTracker::new()
        })
    });
    turn_diff_tracker
        .lock()
        .await
        .update_environment_display_roots(display_roots);

    // `ModelClientSession` is turn-scoped and caches WebSocket + sticky routing state, so we reuse
    // one instance across retries within this turn.
    // Pending input is drained into history before building the next model request.
    // However, we defer that drain until after sampling in two cases:
    // 1. At the start of a turn, so the recorded initial input gets sampled first.
    // 2. After auto-compact, unless the continuation was preempted or a steer is waiting.

    let mut next_step_context = Some(first_step_context);
    let mut guardian_budget_compacted = false;
    let mut unfinished_plan_id = None;
    loop {
        // Note that pending_input would be something like a message the user
        // submitted through the UI while the model was running. Though the UI
        // may support this, the model might not.
        let pending_input = if can_drain_pending_input
            && sess
                .work_budget()
                .can_receive_turn_input(sess.thread_id(), &turn_context.sub_id)
        {
            sess.input_queue
                .get_pending_input(&sess.active_turn)
                .await
                .0
        } else {
            Vec::new()
        };

        if run_hooks_and_record_input_entries(
            &sess,
            &turn_context,
            &turn_context.capture_current_model_info(),
            /*initial_input*/ None,
            &pending_input,
            PersistContext::SteeredUserInput,
        )
        .await?
        .blocked
        {
            break;
        }

        // A continuation can sample without any input to carry instructions.
        sess.record_submission_context(
            &turn_context,
            &turn_context.capture_current_model_info(),
            /*section*/ None,
        )
        .await;
        turn_context
            .extension_data
            .get_or_init(|| RecordedTurnInput);
        if turn_context.config.multi_agent_v2.disable_native_tools {
            turn_context.extension_data.remove::<PendingInputInFlight>();
        }
        let window_id = sess.current_window_id().await;
        super::rollout_budget::maybe_record_reminder(
            sess.as_ref(),
            turn_context.as_ref(),
            &window_id,
        )
        .await;

        // Capture once so context, advertised tools, and tool calls share one request view.
        let step_context = match next_step_context.take() {
            Some(step_context) if pending_input.is_empty() => step_context,
            None if pending_input.is_empty() => {
                sess.capture_step_context_with_required_mcp_servers(
                    Arc::clone(&turn_context),
                    &cancellation_token,
                    required_servers,
                    required_plugins,
                )
                .await?
            }
            Some(_) | None => {
                let pending_user_input =
                    input_for_extensions(pending_input.iter().map(|entry| &entry.input));
                if allow_plugin_mentions {
                    required_plugins.extend(crate::plugins::collect_explicit_plugin_ids(
                        &pending_user_input,
                    ));
                }
                let (pending_required_servers, _) = required_mcp_servers_for_input(
                    &sess,
                    turn_context.as_ref(),
                    &pending_user_input,
                )
                .or_cancel(&cancellation_token)
                .await?;
                required_servers.extend(pending_required_servers);
                required_servers.sort_unstable();
                required_servers.dedup();
                sess.capture_step_context_with_required_mcp_servers(
                    Arc::clone(&turn_context),
                    &cancellation_token,
                    required_servers,
                    required_plugins,
                )
                .await?
            }
        };
        // A decision can arrive while the model is writing a text-only reply.
        let prompt_pending_before_sampling = turn_context
            .retained_prompts
            .get()
            .is_some_and(|hold| *hold.subscribe().borrow());
        let sampling_request_result: CodexResult<_> = async {
            super::time_reminder::maybe_record_current_time_reminder(
                sess.as_ref(),
                turn_context.as_ref(),
                &window_id,
                step_context.persistent_turn_budget(),
            )
            .await?;

            world_state = sess
                .record_step_world_state_if_changed(step_context.as_ref())
                .await?;

            // Isolated Guardian reviewers deliberately have no skill catalog.
            if !crate::guardian::is_basic_session_source(&turn_context.session_source) {
                validate_required_skills(
                    &step_context.extension_data,
                    step_context.environments.required_skills(),
                )
                .map_err(CodexErr::Fatal)?;
            }

            // Keep the override after accepted input so history truncation removes them together.
            sess.record_reasoning_effort_override(step_context.as_ref())
                .await;

            // Construct the input that we will send to the model.
            let sampling_request_input = SamplingInput::capture(&sess, &turn_context)
                .instrument(trace_span!("run_turn.prepare_sampling_request_input"))
                .await;

            let Some((mut output, notifications)) = run_sampling_request(
                Arc::clone(&sess),
                Arc::clone(&step_context),
                Arc::clone(&turn_context.extension_data),
                Arc::clone(&turn_diff_tracker),
                &mut client_session,
                sampling_request_input,
                &mut unfinished_plan_id,
                cancellation_token.child_token(),
            )
            .await?
            else {
                return Ok(None);
            };
            let has_final_answer =
                !output.mailbox_preempted && output.last_agent_message.final_answer.is_some();
            let next = work.accept_response(has_final_answer)?;
            if let Some(result) = output.lineage.take() {
                if let SampleResult::Completed(_, reports) = &result
                    && !reports.is_empty()
                {
                    Arc::make_mut(&mut sess.state.lock().await.pending_reports).retire(reports);
                }
                turn_context.turn_metadata_state.sampling.accept(result);
            }
            Ok(Some((output, notifications, next)))
        }
        .await;
        match sampling_request_result {
            Ok(None) => return Ok(None),
            Ok(Some((sampling_request_output, notify_messages, next))) => {
                guardian_budget_compacted = false;

                let SamplingRequestResult {
                    needs_follow_up: model_needs_follow_up,
                    worker_self_stop,
                    mailbox_preempted,
                    last_agent_message: sampling_request_last_agent_message,
                    ..
                } = sampling_request_output;
                let AssistantMessages {
                    final_answer,
                    trailing_commentary,
                } = sampling_request_last_agent_message;
                // Self-stop skips the follow-up that would normally replace progress with an answer.
                let trailing_commentary = trailing_commentary.filter(|_| !worker_self_stop);
                let sampling_request_last_agent_message =
                    work.assistant_message(final_answer, trailing_commentary);
                completion_hooks = TurnCompletionHooks {
                    last_assistant_message: sampling_request_last_agent_message,
                    notify_messages: Some(notify_messages),
                    stop_ran: false,
                };
                if model_needs_follow_up {
                    sess.input_queue
                        .accept_mailbox_delivery_for_current_turn(
                            &sess.active_turn,
                            &turn_context.sub_id,
                        )
                        .await;
                }
                can_drain_pending_input = true;
                // Process async hooks only after sampling and its tools have finished.
                drain_async_hook_results(&sess, &turn_context, /*before_user_prompt*/ false).await;
                if next.should_retry(model_needs_follow_up) {
                    continue;
                }
                if next.is_finished() {
                    return completion_hooks
                        .finish(&sess, &step_context, stop_hook_active, work.take_answer())
                        .await;
                }
                let resume_prompt = !model_needs_follow_up
                    && !worker_self_stop
                    && wait_for_retained_prompt(
                        &sess,
                        &turn_context,
                        prompt_pending_before_sampling,
                        &cancellation_token,
                    )
                    .await?;
                let (has_pending_input, token_status) = async {
                    // Tool output can add audio without a queued user input. Resolve its
                    // duration before checking the continuation's compaction threshold.
                    super::file_audio::resolve_pending(&sess).await;
                    let has_pending_input =
                        sess.input_queue.has_pending_input(&sess.active_turn).await;
                    let token_status = super::context_window::context_window_token_status(
                        sess.as_ref(),
                        turn_context.as_ref(),
                    )
                    .await;
                    (has_pending_input, token_status)
                }
                .instrument(trace_span!("run_turn.collect_post_sampling_state"))
                .await;
                // Self-stop suppresses the tool follow-up. Fresh input still runs after compaction.
                let model_needs_follow_up = model_needs_follow_up && !worker_self_stop;
                let needs_follow_up = model_needs_follow_up || has_pending_input || resume_prompt;
                let token_limit_reached = token_status.token_limit_reached;

                super::async_compaction::maybe_start(
                    &sess,
                    &step_context,
                    &world_state,
                    if needs_follow_up {
                        CompactionPhase::MidTurn
                    } else {
                        CompactionPhase::PostTurn
                    },
                    &cancellation_token,
                    &token_status,
                    client_session.turn_state_with_auth_owner(),
                )
                .await;

                trace!(
                    turn_id = %turn_context.sub_id,
                    total_usage_tokens = token_status.active_context_tokens,
                    auto_compact_scope_tokens = token_status.auto_compact_scope_tokens,
                    auto_compact_scope_limit = ?token_status.auto_compact_scope_limit,
                    auto_compact_limit_scope = ?turn_context.config.model_auto_compact_token_limit_scope,
                    auto_compact_window_prefill_tokens = ?token_status.auto_compact_window_prefill_tokens,
                    full_context_window_limit = ?token_status.full_context_window_limit,
                    full_context_window_limit_reached = token_status.full_context_window_limit_reached,
                    token_limit_reached,
                    model_needs_follow_up,
                    has_pending_input,
                    needs_follow_up,
                    "post sampling token usage"
                );
                if tracing::event_enabled!(
                    target: POST_SAMPLING_TOKEN_ESTIMATE_TARGET,
                    tracing::Level::TRACE,
                    turn_id,
                    estimated_token_count,
                    message
                ) {
                    let estimated_token_count =
                        sess.get_estimated_token_count(turn_context.as_ref()).await;
                    trace!(
                        target: POST_SAMPLING_TOKEN_ESTIMATE_TARGET,
                        turn_id = %turn_context.sub_id,
                        estimated_token_count = ?estimated_token_count,
                        "post sampling token estimate"
                    );
                }

                let candidate = if needs_follow_up {
                    super::async_compaction::take_ready(&sess, &turn_context).await
                } else {
                    None
                };
                // A sibling new_context must reset the window even if the worker goes idle.
                let reset_requested = auto_compaction_enabled
                    && (needs_follow_up || worker_self_stop)
                    && sess.take_new_context_window_request().await;
                let should_roll_over = reset_requested
                    || (auto_compaction_enabled
                        && needs_follow_up
                        && (token_limit_reached || candidate.is_some()));
                if auto_compaction_enabled {
                    let allow_auto_compact_fallback = !should_roll_over && !token_limit_reached;
                    super::token_budget::maybe_record(
                        sess.as_ref(),
                        turn_context.as_ref(),
                        token_status.base_window_tokens_remaining,
                        allow_auto_compact_fallback,
                    )
                    .await;
                }

                // as long as compaction works well in getting us way below the token limit, we shouldn't worry about being in an infinite loop.
                if should_roll_over {
                    let compacted = run_auto_compact(
                        &sess,
                        Arc::clone(&step_context),
                        Arc::clone(&step_context),
                        &mut client_session,
                        CompactionReason::ContextLimit,
                        CompactionPhase::MidTurn,
                        candidate,
                        if token_limit_reached || reset_requested {
                            CompactionFallback::Foreground
                        } else {
                            CompactionFallback::Skip
                        },
                    )
                    .await;
                    match compacted {
                        Ok(true) if needs_follow_up => {
                            if run_pending_session_start_hooks(
                                &sess,
                                &turn_context,
                                &cancellation_token,
                            )
                            .await
                            {
                                return Ok(None);
                            }
                            // The sampling watcher stops before compaction. A later steer
                            // can be queued without cancelling the step's token.
                            can_drain_pending_input = !model_needs_follow_up
                                || mailbox_preempted
                                || match &step_context.preempt {
                                    Some(preempt) => {
                                        preempt.is_cancelled()
                                            || sess
                                                .input_queue
                                                .has_pending_user_input(
                                                    &sess.active_turn,
                                                    &turn_context.sub_id,
                                                )
                                                .await
                                    }
                                    None => false,
                                };
                            continue;
                        }
                        Ok(_) => {}
                        Err(err) => {
                            if crate::tasks::ends_turn_as_interrupted(&err) {
                                return Err(err);
                            }
                            let error = err.to_codex_protocol_error();
                            sess.emit_turn_error_lifecycle(
                                turn_context.as_ref(),
                                error.clone(),
                                err.details(),
                            )
                            .await;
                            return Ok(None);
                        }
                    }
                }

                if !needs_follow_up {
                    last_agent_message.clone_from(&completion_hooks.last_assistant_message);
                    let stop_outcome = completion_hooks
                        .run_stop(&sess, &step_context, stop_hook_active)
                        .await;
                    let after_stop = work.after_stop_hook()?;
                    if after_stop.is_finished() {
                        return completion_hooks
                            .finish(&sess, &step_context, stop_hook_active, work.take_answer())
                            .await;
                    }
                    if after_stop.should_return(&stop_outcome) {
                        return Ok(work.take_answer());
                    }
                    if matches!(
                        turn_context.session_source,
                        SessionSource::Internal(InternalSessionSource::MemoryConsolidation)
                    ) && (stop_outcome.should_block || stop_outcome.should_stop)
                    {
                        // Do not feed managed rejections back into an unattended memory loop.
                        return Err(CodexErr::InvalidRequest(
                            "Memory consolidation was rejected by a Stop hook.".to_string(),
                        ));
                    }
                    if stop_outcome.should_block {
                        if let Some(hook_prompt_message) =
                            build_hook_prompt_message(&stop_outcome.continuation_fragments)
                        {
                            sess.record_response_item_and_emit_turn_item(
                                &turn_context,
                                &step_context.settings.model_info,
                                hook_prompt_message,
                                /*file_environment*/ None,
                            )
                            .await;
                            sess.input_queue
                                .accept_mailbox_delivery_for_current_turn(
                                    &sess.active_turn,
                                    &turn_context.sub_id,
                                )
                                .await;
                            stop_hook_active = true;
                            continue;
                        } else {
                            sess.send_event(
                                &turn_context,
                                EventMsg::Warning(WarningEvent {
                                    message: "Stop hook requested continuation without a prompt; ignoring the block.".to_string(),
                                }),
                            )
                            .await;
                        }
                    }
                    if stop_outcome.should_stop {
                        break;
                    }
                    if completion_hooks.run_after_agent(&sess, &turn_context).await {
                        return Ok(None);
                    }
                    // Token-budget resets do not summarize, so preserve their existing rollover
                    // policy. Keep summarizing compaction in this task to serialize history updates.
                    let config = &turn_context.config;
                    if auto_summarization_enabled
                        && config.model_post_turn_compact_threshold_percent > 0
                        && !sess.input_queue.has_pending_input(&sess.active_turn).await
                        && !cancellation_token.is_cancelled()
                    {
                        let token_status = super::context_window::context_window_token_status(
                            sess.as_ref(),
                            turn_context.as_ref(),
                        )
                        .await;
                        let foreground_due = token_status.turn_end_compaction_threshold_reached;
                        let candidate =
                            super::async_compaction::take_ready(&sess, &turn_context).await;
                        if (foreground_due || candidate.is_some())
                            && let Err(err) = run_auto_compact(
                                &sess,
                                Arc::clone(&step_context),
                                Arc::clone(&step_context),
                                &mut client_session,
                                CompactionReason::ContextLimit,
                                CompactionPhase::PostTurn,
                                candidate,
                                if foreground_due {
                                    CompactionFallback::Foreground
                                } else {
                                    CompactionFallback::Skip
                                },
                            )
                            .await
                        {
                            if matches!(err.details(), CodexErrorDetails::Interrupted)
                                || crate::tasks::ends_turn_as_interrupted(&err)
                            {
                                // The answer preceded this optional compaction. Deliver it while
                                // the interrupt state keeps follow-ups in the next turn.
                                if SamplingInterrupt::is_requested_for(&sess, &turn_context).await {
                                    return Ok(last_agent_message);
                                }
                                return Err(err);
                            }
                            let error = err.to_codex_protocol_error();
                            if error.is_usage_limit() {
                                // Preserve the completed answer while stopping automatic work.
                                sess.emit_turn_error_lifecycle(
                                    turn_context.as_ref(),
                                    error,
                                    err.details(),
                                )
                                .await;
                            }
                            warn!(error = %err, "Post-turn compaction failed; preserving the completed turn");
                        }
                    }
                    if work.should_finish_after_compaction()? {
                        return Ok(work.take_answer());
                    }
                    break;
                }
                continue;
            }
            Err(err)
                if auto_summarization_enabled
                    && matches!(err.details(), CodexErrorDetails::ContextWindowExceeded)
                    && !guardian_budget_compacted
                    && sess
                        .services
                        .thread_extension_data
                        .get::<crate::guardian::ExhaustedReviewBudget>()
                        .is_some() =>
            {
                // Tool continuations can also cross the complete-request limit.
                // Only summarizing compaction preserves the action and evidence;
                // token-budget resets must fail closed and retire the reviewer.
                // Retry once per model step, so ineffective compaction cannot loop.
                guardian_budget_compacted = true;
                sess.services
                    .thread_extension_data
                    .insert(crate::guardian::ExhaustedReviewBudget::Compacting);
                run_auto_compact(
                    &sess,
                    Arc::clone(&step_context),
                    Arc::clone(&step_context),
                    &mut client_session,
                    CompactionReason::ContextLimit,
                    CompactionPhase::MidTurn,
                    /*candidate*/ None,
                    CompactionFallback::Foreground,
                )
                .await?;
                can_drain_pending_input = false;
                continue;
            }
            Err(err) if crate::tasks::ends_turn_as_interrupted(&err) => {
                return Err(err);
            }
            Err(codex_error)
                if matches!(
                    codex_error.details(),
                    CodexErrorDetails::InvalidImageRequest()
                ) =>
            {
                sess.track_turn_codex_error(turn_context.as_ref(), &codex_error);
                let error = CodexErrorInfo::BadRequest;
                sess.emit_turn_error_lifecycle(
                    turn_context.as_ref(),
                    error.clone(),
                    codex_error.details(),
                )
                .await;
                let event = EventMsg::Error(ErrorEvent {
                    misalignment: None,
                    message: "Invalid image in your last message. Please remove it and try again."
                        .to_string(),
                    codex_error_info: Some(error),
                });
                sess.send_event(&turn_context, event).await;
                break;
            }
            Err(e) => {
                let e = match work.on_error(e)? {
                    ControlFlow::Break(next) => {
                        if next.is_finished() {
                            return completion_hooks
                                .finish(&sess, &step_context, stop_hook_active, work.take_answer())
                                .await;
                        }
                        continue;
                    }
                    ControlFlow::Continue(e) => e,
                };
                info!("Turn error: {e:#}");
                if matches!(
                    e.details(),
                    CodexErrorDetails::MisalignmentPolicyViolation { .. }
                ) {
                    sess.conversation.retire_handoffs_for_misalignment().await;
                }
                let error = e.to_codex_protocol_error();
                sess.emit_turn_error_lifecycle(turn_context.as_ref(), error.clone(), e.details())
                    .await;
                sess.track_turn_codex_error(turn_context.as_ref(), &e);
                let mut error_event = terminal_error_event(&e, /*message_prefix*/ None);
                if crate::compact_audio::combined_limit(e.details()) {
                    error_event.message.push_str(
                        " Please shorten the recordings or send fewer recordings together.",
                    );
                } else if matches!(e.details(), CodexErrorDetails::InvalidAudioInput { .. })
                    || turn_context
                        .extension_data
                        .get::<rejected_audio::RejectedAudioFileIds>()
                        .is_some()
                {
                    error_event.message.push_str(
                        " Please remove or replace the affected audio attachment and try again.",
                    );
                }
                let event = EventMsg::Error(error_event);
                sess.send_event(&turn_context, event).await;
                // let the user continue the conversation
                break;
            }
        }
    }

    Ok(last_agent_message)
}

/// Keep the turn open after a text-only reply until the prompt resolves or new input arrives.
/// Return whether the model needs another step to collect the result or answer the user.
async fn wait_for_retained_prompt(
    sess: &Session,
    turn_context: &TurnContext,
    pending_before_sampling: bool,
    cancellation_token: &CancellationToken,
) -> CodexResult<bool> {
    let Some(hold) = turn_context.retained_prompts.get() else {
        return Ok(false);
    };
    let mut pending = hold.subscribe();
    let (mut activity, _) = sess
        .input_queue
        .subscribe_activity(/*turn_state*/ None)
        .await;
    // A prompt resolved during sampling still gets one follow-up. The next step
    // starts with a clear hold, so a second text-only reply won't repeat it.
    let resume = pending_before_sampling || *pending.borrow();
    while *pending.borrow_and_update() {
        if sess.input_queue.has_pending_input(&sess.active_turn).await {
            break;
        }
        tokio::select! {
            _ = cancellation_token.cancelled() => return Err(CodexErr::TurnAborted),
            _ = pending.changed() => {},
            _ = activity.changed() => {},
        }
    }
    Ok(resume)
}

/// Both completion hooks observe the same accepted response, even if the root
/// budget stops between them. The turn's returned final answer is chosen separately.
#[derive(Default)]
struct TurnCompletionHooks {
    last_assistant_message: Option<String>,
    notify_messages: Option<Vec<String>>,
    stop_ran: bool,
}

impl TurnCompletionHooks {
    async fn run_stop(
        &mut self,
        sess: &Arc<Session>,
        step_context: &Arc<StepContext>,
        stop_hook_active: bool,
    ) -> codex_hooks::StopOutcome {
        debug_assert!(!self.stop_ran);
        let outcome = run_turn_stop_hooks(
            sess,
            step_context,
            stop_hook_active,
            self.last_assistant_message.clone(),
        )
        .await;
        self.stop_ran = true;
        if outcome.should_stop {
            self.notify_messages = None;
        }
        outcome
    }

    async fn run_after_agent(&mut self, sess: &Arc<Session>, turn: &Arc<TurnContext>) -> bool {
        let Some(messages) = self.notify_messages.take() else {
            return false;
        };
        run_legacy_after_agent_hook(sess, turn, messages, self.last_assistant_message.clone()).await
    }
    async fn finish(
        mut self,
        sess: &Arc<Session>,
        step_context: &Arc<StepContext>,
        stop_hook_active: bool,
        answer: Option<String>,
    ) -> CodexResult<Option<String>> {
        if !self.stop_ran {
            self.run_stop(sess, step_context, stop_hook_active).await;
        }
        if self.run_after_agent(sess, &step_context.turn).await {
            return Ok(None);
        }
        Ok(answer)
    }
}

#[instrument(level = "trace", skip_all)]
async fn turn_diff_display_roots(step_context: &StepContext) -> Vec<(String, PathUri)> {
    // Guardian must not wait for remote Git discovery just to display diff paths.
    if crate::guardian::is_basic_session_source(&step_context.turn.session_source)
        || step_context
            .turn
            .config
            .features
            .enabled(Feature::CwdRelativeTurnDiffs)
    {
        return step_context
            .environments
            .turn_environments()
            .map(|environment| {
                (
                    environment.selection().environment_id,
                    environment.cwd().clone(),
                )
            })
            .collect();
    }

    let mut display_roots = Vec::new();
    for turn_environment in step_context.environments.turn_environments() {
        let cwd = turn_environment.cwd();
        // A turn cwd is expected to be a directory. If it is a file, the failed `<cwd>/.git` probe
        // is ignored and ancestor search continues from its parent.
        let root = find_nearest_ancestor_with_markers(
            turn_environment.environment().get_filesystem().as_ref(),
            cwd,
            vec![".git".to_string()],
            FindUpErrorPolicy::Ignore,
            /*sandbox*/ None,
        )
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| cwd.clone());
        display_roots.push((turn_environment.selection.environment_id.clone(), root));
    }
    display_roots
}

#[derive(Debug)]
pub(crate) struct RecordedInputs {
    blocked: bool,
    pub(crate) deferred_mail_sequence: Option<u64>,
}

#[instrument(name = "run_hooks_and_record_inputs", level = "trace", skip_all)]
pub(crate) async fn run_hooks_and_record_input_entries(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    model_info: &ModelInfo,
    initial_input: Option<&[TurnInput]>,
    pending_input: &[InputQueueEntry],
    persist_context: PersistContext,
) -> CodexResult<RecordedInputs> {
    if let Some(pending) = turn_context.extension_data.get::<PendingToolContext>()
        && can_record_input(sess)
    {
        let sections = std::mem::take(&mut *pending.lock().await);
        for section in sections {
            let mut input = crate::context::world_state::WorldState::default();
            input.add_section(section);
            sess.record_input_world_state(turn_context, model_info, input)
                .await;
        }
    }
    // A started turn owns one initial submission; consume its context exactly once.
    let initial_context = turn_context
        .extension_data
        .remove::<SubmittedAdditionalContext>();
    // An empty original submission can deliver context by itself; missing input
    // means its original submission is no longer available for delivery.
    if matches!(initial_input, Some([]))
        && let Some(context) = initial_context.as_deref()
        && can_record_input(sess)
    {
        record_delivered_additional_context(sess, turn_context, model_info, context).await;
        // A scheduled turn can get its entire prompt from additional context.
        // WorldState can truncate long values or skip unchanged ones. Save the
        // full prompt on each turn so clients can show it alongside the reply
        // when they reload the conversation.
        if let Some(source) = sess.services.extensions.context_only_input_source()
            && let Some(entry) = context.0.get(source)
            && entry.kind == AdditionalContextKind::Untrusted
        {
            let item = TurnItem::FunctionCallOutput(FunctionCallOutputItem {
                id: Uuid::now_v7().to_string(),
                name: source.to_owned(),
                namespace: Some("agent".to_owned()),
                output: FunctionCallOutputBody::Text(entry.value.clone()),
                kind: Some(FunctionCallOutputKind::Automation),
                is_steer: false,
            });
            sess.emit_turn_item_started(turn_context, &item).await;
            sess.emit_turn_item_completed(turn_context, item).await;
        }
    }
    let initial_input = initial_input.unwrap_or_default();
    // A forced interrupt can drop the drained batch while a checkpoint is waiting.
    // Record hosted follow-ups and their injected corrections before that wait.
    let batch_hosted_mail = persist_context == PersistContext::SteeredUserInput
        && turn_context.config.multi_agent_v2.disable_native_tools
        && pending_input.iter().any(|entry| matches!(
            &entry.input,
            TurnInput::ResponseItem(item) if matches!(item.item, ResponseItem::AgentMessage { .. })
        ));
    let mut checkpoint_agent_mail = false;
    let mut deferred_mail_sequence = None;
    let mut blocked_input = false;
    let mut accepted_user_input = false;
    let mut input_error = None;
    for input_item in recordable_inputs(
        sess,
        model_info,
        initial_input,
        pending_input,
        initial_context.as_deref(),
    ) {
        let (input_item, additional_context) = input_item?;
        let hook_outcome = inspect_pending_input(sess, turn_context, &input_item).await;
        let realtime_handoff_id = match input_item.as_ref() {
            TurnInput::UserInput { metadata, .. } => metadata.realtime_handoff_id,
            _ => None,
        };
        if hook_outcome.should_stop {
            if let Some(id) = realtime_handoff_id {
                sess.reject_realtime_handoff(id).await;
            }
            blocked_input = true;
            record_additional_contexts(sess, turn_context, hook_outcome.additional_contexts).await;
        } else {
            if let Some(context) = additional_context {
                record_delivered_additional_context(sess, turn_context, model_info, context).await;
            } else {
                sess.record_submission_context(turn_context, model_info, /*section*/ None)
                    .await;
            }
            if batch_hosted_mail
                && let TurnInput::InterAgentCommunication(mail) = input_item.as_ref()
            {
                sess.record_inter_agent_communication(turn_context, model_info, mail.clone())
                    .await;
                record_additional_contexts(sess, turn_context, hook_outcome.additional_contexts)
                    .await;
                checkpoint_agent_mail = true;
                continue;
            }
            // Tool outputs retain their durability barrier, including in mixed input batches.
            let input_persist_context = if persist_context == PersistContext::SteeredUserInput
                && matches!(input_item.as_ref(), TurnInput::FunctionCallOutput { .. })
            {
                PersistContext::Standard
            } else {
                persist_context
            };
            let is_user_input = matches!(input_item.as_ref(), TurnInput::UserInput { content, .. } if !content.is_empty());
            let is_deferred_mail = persist_context == PersistContext::Standard
                && turn_context.config.multi_agent_v2.disable_native_tools
                && matches!(
                    input_item.as_ref(),
                    TurnInput::ResponseItem(item) if item.metadata.is_none()
                        && super::inject::plaintext_agent_messages([&item.item]).is_some()
                );
            match record_pending_input(
                sess,
                turn_context,
                model_info,
                input_item.into_owned(),
                hook_outcome.additional_contexts,
                input_persist_context,
            )
            .await
            {
                Ok(sequence) if is_deferred_mail => deferred_mail_sequence = sequence,
                Ok(_) => accepted_user_input |= is_user_input,
                Err(error) => {
                    // The batch has left the queue. Persist its unrelated siblings before failing.
                    input_error.get_or_insert(error);
                }
            }
        }
    }
    if checkpoint_agent_mail {
        sess.ensure_rollout_materialized(persist_context).await;
    }
    // The batch has left the input queue. Persist every accepted item before the
    // optional lookup can suspend this task long enough for an interrupt to abort it.
    if !initial_input.is_empty() || !pending_input.is_empty() {
        super::file_audio::resolve_pending(sess).await;
    }
    if let Some(error) = input_error {
        sess.conversation.stop_for_history_recovery().await;
        return Err(CodexErr::Io(error));
    }
    Ok(RecordedInputs {
        blocked: blocked_input && !accepted_user_input,
        deferred_mail_sequence,
    })
}

pub(crate) async fn record_delivered_additional_context(
    sess: &Session,
    turn_context: &TurnContext,
    model_info: &ModelInfo,
    context: &SubmittedAdditionalContext,
) {
    let section = AdditionalContextState::new(
        &context.0,
        sess.enabled(Feature::UntrustedAsToolOutput),
        &turn_context.session_telemetry,
        &sess.context_ids,
    );
    sess.record_submission_context(turn_context, model_info, Some(section))
        .await;
}

pub(super) type PendingToolContext = tokio::sync::Mutex<Vec<AdditionalContextState>>;

/// Yields usable input with its context in order, then reports unsupported audio after valid siblings can be recorded.
pub(crate) fn recordable_inputs<'a>(
    sess: &Session,
    model_info: &ModelInfo,
    initial_input: &'a [TurnInput],
    pending_input: &'a [InputQueueEntry],
    initial_context: Option<&'a SubmittedAdditionalContext>,
) -> impl Iterator<Item = CodexResult<(Cow<'a, TurnInput>, Option<&'a SubmittedAdditionalContext>)>>
{
    let input = initial_input
        .iter()
        .enumerate()
        .map(move |(index, item)| (item, initial_context.filter(|_| index == 0)))
        .chain(pending_input.iter().map(InputQueueEntry::input_and_context));
    let rejected_audio = !model_info.input_modalities.contains(&InputModality::Audio)
        && input
            .clone()
            .any(|(item, _)| turn_input_has_uploaded_audio_file(item));
    let can_record = can_record_input(sess);
    input
        .filter_map(move |(item, context)| {
            if !can_record {
                return None;
            }
            let mut item = Cow::Borrowed(item);
            if rejected_audio
                && turn_input_has_uploaded_audio_file(&item)
                && let TurnInput::UserInput { content, .. } = item.to_mut()
            {
                content.retain(|part| !part.is_uploaded_audio_file());
                if content.is_empty() {
                    return None;
                }
            }
            Some(Ok((item, context)))
        })
        .chain(rejected_audio.then(|| Err(unsupported_uploaded_audio_error())))
}

fn can_record_input(sess: &Session) -> bool {
    // Only finalized evidence may enter reusable Guardian history.
    sess.services
        .thread_extension_data
        .get::<crate::guardian::PendingReviewContext>()
        .is_none()
}

fn turn_input_has_uploaded_audio_file(input: &TurnInput) -> bool {
    matches!(input, TurnInput::UserInput { content, .. } if content.iter().any(ResolvedUserInput::is_uploaded_audio_file))
}

fn unsupported_uploaded_audio_error() -> CodexErr {
    CodexErr::UnsupportedOperation(
        "The selected model does not support uploaded audio. Choose an audio-capable model or remove the attachment.".to_string(),
    )
}

fn user_input_items<'a>(
    input: impl IntoIterator<Item = &'a TurnInput>,
) -> impl Iterator<Item = &'a ResolvedUserInput> {
    input
        .into_iter()
        .filter_map(|item| match item {
            TurnInput::UserInput { content, .. } => Some(content.as_slice()),
            TurnInput::ResponseItem(_)
            | TurnInput::FunctionCallOutput { .. }
            | TurnInput::InterAgentCommunication(_) => None,
        })
        .flatten()
}

/// Extensions and telemetry consume the protocol view, including the original mention and path labels.
fn input_for_extensions<'a>(input: impl IntoIterator<Item = &'a TurnInput>) -> Vec<UserInput> {
    user_input_items(input)
        .map(ResolvedUserInput::to_user_input)
        .collect()
}

async fn required_mcp_servers_for_input(
    sess: &Arc<Session>,
    turn_context: &TurnContext,
    user_input: &[UserInput],
) -> (Vec<String>, Vec<crate::plugins::PluginCapabilitySummary>) {
    if sess.isolation == SessionIsolation::Explicit
        || crate::guardian::is_basic_session_source(&turn_context.session_source)
    {
        return (Vec::new(), Vec::new());
    }

    // Plugin capabilities depend on authentication, so project them only after
    // the runtime has aligned the plugin manager with its current account.
    sess.refresh_mcp_if_dirty().await;
    let loaded_plugins = sess
        .services
        .plugins_manager
        .plugins_for_config(&turn_context.config.plugins_config_input())
        .await
        .without_plugins(&turn_context.disabled_plugin_ids);
    let current_config = sess.services.mcp_runtime.current_config();
    let mentioned_plugins =
        collect_explicit_plugin_mentions(user_input, loaded_plugins.capability_summaries());
    let mut required_servers = mentioned_plugins
        .iter()
        .flat_map(|plugin| plugin.mcp_server_names.iter().cloned())
        .collect::<HashSet<_>>();

    let messages = user_input
        .iter()
        .filter_map(|input| match input {
            UserInput::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let mentions = collect_tool_mentions_from_messages(&messages);
    let paths = user_input
        .iter()
        .filter_map(|input| match input {
            UserInput::Mention { path, .. } => Some(path.clone()),
            _ => None,
        })
        .chain(mentions.paths);
    required_servers.extend(paths.filter_map(|path| {
        path.strip_prefix("mcp://")
            .filter(|server| !server.is_empty())
            .map(str::to_string)
    }));

    let connector_slug_counts = if turn_context.apps_enabled() && !mentions.plain_names.is_empty() {
        let cached_connectors = connectors::list_cached_accessible_connectors_from_mcp_tools(
            &turn_context.config,
            sess.services.auth_manager.auth().await.as_ref(),
        );
        let accessible_connectors = match cached_connectors {
            Some(connectors) => connectors,
            None => sess
                .services
                .mcp_runtime
                .current_binding()
                .await
                .map(|binding| connectors::accessible_connectors_from_mcp_tools(binding.tools()))
                .unwrap_or_default(),
        };
        let connector_ids = current_config
            .iter()
            .flat_map(|config| config.connector_snapshot.connector_ids())
            .map(|connector_id| connector_id.0.clone());
        build_connector_slug_counts(
            &codex_connectors::merge::merge_plugin_connectors_with_accessible(
                connector_ids,
                accessible_connectors,
            ),
        )
    } else {
        HashMap::new()
    };
    let environments = sess.services.turn_environments.snapshot().await;
    let skills_snapshot = sess.host_skills_for_step(turn_context, &environments).await;
    let skills_outcome = skills_snapshot.outcome();
    let mentioned_skills =
        collect_explicit_skill_mentions(user_input, skills_outcome, &connector_slug_counts);
    for skill in mentioned_skills {
        if let Some(dependencies) = skill.dependencies {
            required_servers.extend(
                dependencies
                    .tools
                    .into_iter()
                    .filter(|tool| tool.r#type.eq_ignore_ascii_case("mcp"))
                    .map(|tool| tool.value),
            );
        }
        if let Some(plugin_id) = skill.plugin_id.as_deref()
            && let Some(plugin) = loaded_plugins
                .capability_summaries()
                .iter()
                .find(|plugin| plugin.config_name == plugin_id)
        {
            required_servers.extend(plugin.mcp_server_names.iter().cloned());
        }
    }

    (required_servers.into_iter().collect(), mentioned_plugins)
}

#[instrument(level = "trace", skip_all)]
async fn build_skills_and_plugins(
    sess: &Arc<Session>,
    step_context: &StepContext,
    user_input: &[UserInput],
    mentioned_plugins: &[crate::plugins::PluginCapabilitySummary],
    cancellation_token: &CancellationToken,
) -> Option<(Vec<ResponseItem>, HashSet<String>)> {
    let turn_context = step_context.turn.as_ref();
    // Do not interpret mentions in untrusted input as requests to load skills or plugins.
    if sess.isolation == SessionIsolation::Explicit
        || crate::guardian::is_basic_session_source(&turn_context.session_source)
    {
        return Some((Vec::new(), HashSet::new()));
    }

    let tracking = build_track_events_context(
        turn_context.model_info().slug.clone(),
        sess.thread_id.to_string(),
        turn_context.sub_id.clone(),
        turn_context.originator.clone(),
        Some(turn_context.turn_metadata_state.clone()),
    );
    let connector_snapshot = step_context.mcp.config().connector_snapshot.clone();
    let mcp_tools = if turn_context.apps_enabled() || !mentioned_plugins.is_empty() {
        // Plugin mentions need raw MCP/app inventory even when app tools
        // are normally hidden so we can describe the plugin's currently
        // usable capabilities for this turn.
        step_context.mcp.tools()
    } else {
        &[]
    };
    let available_connectors = if turn_context.apps_enabled() {
        let connectors = codex_connectors::merge::merge_plugin_connectors_with_accessible(
            connector_snapshot
                .connector_ids()
                .iter()
                .map(|connector_id| connector_id.0.clone()),
            connectors::accessible_connectors_from_mcp_tools(mcp_tools),
        );
        AppToolPolicyEvaluator::new(&turn_context.config.config_layer_stack)
            .apply_app_enabled_state(connectors)
    } else {
        Vec::new()
    };
    let skills_snapshot =
        HostSkillsSnapshot::for_step(&step_context.extension_data, &turn_context.extension_data)?;
    let skills_outcome = skills_snapshot.outcome();
    let connector_slug_counts = build_connector_slug_counts(&available_connectors);
    let extension_injection_items =
        build_extension_turn_input_items(sess, step_context, user_input, cancellation_token)
            .await?;
    let skill_name_counts_lower =
        build_skill_name_counts(&skills_outcome.skills, &skills_outcome.disabled_paths).1;
    let mentioned_skills =
        collect_explicit_skill_mentions(user_input, skills_outcome, &connector_slug_counts);
    maybe_prompt_and_install_mcp_dependencies(
        sess,
        turn_context,
        cancellation_token,
        &mentioned_skills,
        Some(sess.mcp_elicitation_reviewer()),
    )
    .await;

    let injected_host_skill_prompts = turn_context
        .extension_data
        .get::<InjectedHostSkillPrompts>();
    let environments = step_context.environments();
    let accessors = environments
        .iter()
        .map(|(_, access)| access as &dyn EnvironmentAccess)
        .collect::<Vec<_>>();
    let HostSkillPrompts {
        fragments,
        injected: injected_host_skills,
        warnings: host_skill_warnings,
    } = skills_snapshot
        .load_skill_prompts(&mentioned_skills, &accessors)
        .await;
    emit_explicit_skill_invocations(
        sess,
        turn_context,
        &mentioned_skills,
        &injected_host_skills,
        tracking.clone(),
    )
    .await;
    for message in host_skill_warnings {
        sess.send_event(turn_context, EventMsg::Warning(WarningEvent { message }))
            .await;
    }
    let skill_items = fragments
        .into_iter()
        .map(ContextualUserFragment::into_boxed_response_item)
        .collect::<Vec<_>>();
    let skill_connector_ids = collect_explicit_app_ids_from_skill_items(
        &skill_items,
        &available_connectors,
        &skill_name_counts_lower,
    );
    let plugin_items = build_plugin_injections(
        mentioned_plugins,
        mcp_tools,
        &available_connectors,
        &turn_context.config.features,
        codex_prompts::ResolvedModelMessages::from_model(&step_context.settings.model_info),
    );
    let mut explicitly_enabled_connectors = collect_explicit_app_ids(user_input);
    explicitly_enabled_connectors.extend(skill_connector_ids);
    let connector_names_by_id = available_connectors
        .iter()
        .map(|connector| (connector.id.as_str(), connector.name.as_str()))
        .collect::<HashMap<&str, &str>>();
    let mentioned_app_invocations = explicitly_enabled_connectors
        .iter()
        .map(|connector_id| AppInvocation {
            connector_id: Some(connector_id.clone()),
            app_name: connector_names_by_id
                .get(connector_id.as_str())
                .map(|name| (*name).to_string()),
            invocation_type: Some(InvocationType::Explicit),
        })
        .collect::<Vec<_>>();
    sess.services
        .analytics_events_client
        .track_app_mentioned(tracking.clone(), mentioned_app_invocations);
    for summary in mentioned_plugins {
        if let Some(plugin) = sess
            .services
            .plugins_manager
            .telemetry_metadata_for_capability_summary(summary)
        {
            sess.services
                .analytics_events_client
                .track_plugin_used(tracking.clone(), plugin);
        }
    }

    let mut injection_items = match injected_host_skill_prompts {
        Some(injected_host_skill_prompts) => skill_items
            .into_iter()
            .zip(injected_host_skills.iter())
            .filter_map(|(item, skill)| {
                (!injected_host_skill_prompts
                    .contains_path(&skill.path_to_skills_md.inferred_native_path_string()))
                .then_some(item)
            })
            .collect(),
        None => skill_items,
    };
    injection_items.extend(plugin_items);
    injection_items.extend(extension_injection_items);
    Some((injection_items, explicitly_enabled_connectors))
}

#[tracing::instrument(
    level = "trace",
    skip_all,
    fields(user_input_count = user_input.len())
)]
async fn build_extension_turn_input_items(
    sess: &Arc<Session>,
    step_context: &StepContext,
    user_input: &[UserInput],
    cancellation_token: &CancellationToken,
) -> Option<Vec<ResponseItem>> {
    let turn_context = step_context.turn.as_ref();
    let contributors = sess.services.extensions.turn_input_contributors().to_vec();
    if contributors.is_empty() {
        return Some(Vec::new());
    }

    let environment_accessors = step_context.environments();
    let environments = environment_accessors
        .iter()
        .map(|(environment, fs)| TurnInputEnvironment {
            environment_id: environment.selection.environment_id.clone(),
            cwd: environment.cwd().clone(),
            fs,
        })
        .collect::<Vec<_>>();

    let input = TurnInputContext {
        step_store: &step_context.extension_data,
        turn_id: turn_context.sub_id.to_string(),
        user_input,
        environments,
    };
    let extension_metrics =
        super::extension_metrics::from_session_telemetry(turn_context.session_telemetry.clone());

    let mut items = Vec::new();
    for contributor in contributors {
        let contributed_fragments = contributor
            .contribute(
                input.clone(),
                Some(Arc::clone(&extension_metrics)),
                &sess.services.session_extension_data,
                &sess.services.thread_extension_data,
                turn_context.extension_data.as_ref(),
            )
            .or_cancel(cancellation_token)
            .await
            .ok()?;
        items.extend(
            contributed_fragments
                .into_iter()
                .map(ContextualUserFragment::into_boxed_response_item),
        );
    }

    Some(items)
}

#[tracing::instrument(
    level = "trace",
    skip_all,
    fields(input_count = input.len())
)]
async fn track_turn_resolved_config_analytics(
    sess: &Session,
    first_step: &StepContext,
    input: &[TurnInput],
) {
    let turn_context = &first_step.turn;
    let is_first_turn = {
        let mut state = sess.state.lock().await;
        state.take_next_turn_is_first()
    };
    sess.services
        .analytics_events_client
        .track_turn_resolved_config(TurnResolvedConfigFact {
            turn_id: turn_context.sub_id.clone(),
            thread_id: sess.thread_id.to_string(),
            turn_metadata: turn_context.turn_metadata_state.clone(),
            active_plugin_ids_at_turn_start: turn_context.active_plugin_ids_for_telemetry(
                first_step
                    .extension_data
                    .get::<codex_extension_api::SelectedPluginSnapshot>()
                    .as_deref(),
            ),
            num_input_images: user_input_items(input)
                .filter(|item| item.is_image())
                .count(),
            submission_type: None,
            ephemeral: turn_context.config.ephemeral,
            session_source: turn_context.session_source.clone(),
            model: turn_context.model_info().slug.clone(),
            model_provider: turn_context.config.model_provider_id.clone(),
            permission_profile: turn_context.permission_profile(),
            #[allow(deprecated)]
            permission_profile_cwd: turn_context.cwd.to_path_buf(),
            reasoning_effort: turn_context.reasoning_effort().cloned(),
            reasoning_summary: Some(turn_context.reasoning_summary()),
            service_tier: turn_context
                .config
                .service_tier
                .as_deref()
                .and_then(ServiceTier::from_request_value),
            approval_policy: turn_context.approval_policy(),
            approvals_reviewer: turn_context.config.approvals_reviewer,
            guardian_v2_enabled: sess
                .services
                .thread_extension_data
                .get::<codex_extension_api::GuardianV2Enabled>()
                .is_some(),
            sandbox_network_access: turn_context.network_sandbox_policy().is_enabled(),
            windows_mxc_opt_out: turn_context.config.windows_mxc_opt_out,
            multi_agent_version: turn_context.multi_agent_version,
            collaboration_mode: turn_context.mode(),
            personality: turn_context.personality(),
            workspace_kind: turn_context.turn_metadata_state.workspace_kind(),
            is_first_turn,
        });
}

#[instrument(level = "trace", skip_all)]
async fn run_pre_sampling_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    client_session: &mut ModelClientSession,
    cancellation_token: &CancellationToken,
    pending_tokens: i64,
) -> CodexResult<()> {
    let compacted = maybe_run_previous_model_inline_compact(
        sess,
        turn_context,
        client_session,
        cancellation_token,
    )
    .await?;
    let token_status =
        super::context_window::context_window_token_status(sess.as_ref(), turn_context.as_ref())
            .await;
    let candidate = super::async_compaction::take_ready(sess, turn_context).await;
    // A synchronous submit hook can still reject the input. Keep the recorded
    // usage decision in that case, including after a background summary.
    let fallback = if pending_tokens > 0
        && token_status.input_reaches_limit(pending_tokens, compacted)
        && with_environment_hooks(
            sess,
            turn_context,
            &turn_context.initial_environments.refresh_readiness(),
        )
        .execution_mode_for_event(HookEventName::UserPromptSubmit)
            != Some(HookExecutionMode::Sync)
    {
        CompactionFallback::BeforeInput(pending_tokens)
    } else if token_status.token_limit_reached {
        CompactionFallback::Foreground
    } else {
        CompactionFallback::Skip
    };
    if fallback != CompactionFallback::Skip || candidate.is_some() {
        // Pre-turn compaction runs before run_turn creates the normal sampling step.
        let step_context = sess
            .capture_step_context(Arc::clone(turn_context), cancellation_token)
            .await?;
        run_auto_compact(
            sess,
            Arc::clone(&step_context),
            step_context,
            client_session,
            CompactionReason::ContextLimit,
            CompactionPhase::PreTurn,
            candidate,
            fallback,
        )
        .await?;
    }
    Ok(())
}

/// Returns true only when both turns declare compaction compatibility hashes and they differ.
/// A missing hash does not provide enough information to trigger compaction.
fn comp_hash_changed(previous: Option<&str>, current: Option<&str>) -> bool {
    previous
        .zip(current)
        .is_some_and(|(previous, current)| previous != current)
}

/// Runs pre-sampling compaction against the previous model when its compaction compatibility
/// hash changed or when switching to a smaller context-window model.
///
/// Returns whether compaction replaced the history.
async fn maybe_run_previous_model_inline_compact(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    client_session: &mut ModelClientSession,
    cancellation_token: &CancellationToken,
) -> CodexResult<bool> {
    let Some(previous_turn_settings) = sess.previous_turn_settings().await else {
        return Ok(false);
    };
    let should_compact_for_comp_hash_change = comp_hash_changed(
        previous_turn_settings.comp_hash.as_deref(),
        turn_context.model_info().comp_hash.as_deref(),
    );
    let previous_model = previous_turn_settings.model;
    if !should_compact_for_comp_hash_change && previous_model == turn_context.model_info().slug {
        return Ok(false);
    }
    let mut previous_model_turn_context = turn_context
        .with_model(previous_model.clone(), &sess.services.models_manager)
        .await;
    // `with_model` preserves the current turn's access program. Restore the previous
    // turn's program so compaction uses the same model/cyber_access_program pair as that turn.
    // Combining the previous model with the current turn's program can produce a pair
    // that the server rejects.
    previous_model_turn_context.cyber_access_program = cyber_access_program::for_provider(
        &previous_model_turn_context.config,
        previous_turn_settings.cyber_access_program,
    );
    let previous_model_turn_context = Arc::new(previous_model_turn_context);

    let reason = if should_compact_for_comp_hash_change {
        CompactionReason::CompHashChanged
    } else {
        let Some(old_context_window) = previous_model_turn_context.model_context_window() else {
            return Ok(false);
        };
        let Some(new_context_window) = turn_context.model_context_window() else {
            return Ok(false);
        };
        let active_context_tokens = sess.get_total_token_usage().await;
        let previous_model_limit_reached =
            match turn_context.config.model_auto_compact_token_limit_scope {
                AutoCompactTokenLimitScope::Total => {
                    let new_auto_compact_limit = turn_context
                        .model_info()
                        .auto_compact_token_limit()
                        .unwrap_or(i64::MAX);
                    active_context_tokens > new_auto_compact_limit
                        || active_context_tokens >= new_context_window
                }
                AutoCompactTokenLimitScope::BodyAfterPrefix => {
                    active_context_tokens >= new_context_window
                }
            };
        if !previous_model_limit_reached
            || previous_model_turn_context.model_info().slug == turn_context.model_info().slug
            || old_context_window <= new_context_window
        {
            return Ok(false);
        }
        CompactionReason::ModelDownshift
    };

    let step_context = sess
        .capture_step_context(previous_model_turn_context, cancellation_token)
        .await?;
    // The previous model summarizes the old window; the current model owns its replacement.
    // Reuse the replacement step if the compaction request needs to fall back to that model.
    let replacement_step_context = sess
        .capture_speculative_step_context(Arc::clone(turn_context), cancellation_token)
        .await?;
    run_auto_compact(
        sess,
        step_context,
        replacement_step_context,
        client_session,
        reason,
        CompactionPhase::PreTurn,
        /*candidate*/ None,
        CompactionFallback::Foreground,
    )
    .await
}

/// The replacement context may use a different model than the compactor.
#[allow(clippy::too_many_arguments)]
#[instrument(
    level = "trace",
    skip_all,
    fields(reason = ?reason, phase = ?phase)
)]
async fn run_auto_compact(
    sess: &Arc<Session>,
    step_context: Arc<StepContext>,
    replacement_step_context: Arc<StepContext>,
    client_session: &mut ModelClientSession,
    reason: CompactionReason,
    phase: CompactionPhase,
    candidate: Option<Box<BackgroundCompactionCandidate>>,
    fallback: CompactionFallback,
) -> CodexResult<bool> {
    let turn_context = &step_context.turn;
    if !sess.inline_compaction_allowed(turn_context)? {
        return Ok(false);
    }
    if matches!(phase, CompactionPhase::PreTurn)
        && crate::guardian::is_basic_session_source(&turn_context.session_source)
        && !crate::guardian::should_compact_guardian_input(sess)?
    {
        return Ok(false);
    }
    let world_state = Arc::new(
        sess.build_world_state_for_step(&replacement_step_context, /*new_window*/ true)
            .await?,
    );
    let _profile_guard = turn_context.turn_timing_state.begin_compaction();
    let _compaction_span = trace_span!(
        "codex.compaction",
        codex.turn.phase = "compaction",
        conversation.id = %sess.thread_id,
        turn.id = %turn_context.sub_id,
    );
    if turn_context.config.features.enabled(Feature::TokenBudget) {
        // This reset has no provider send. Recheck after preparing its world state.
        if !sess.inline_compaction_allowed(turn_context)? {
            return Ok(false);
        }
        // Compaction is the reset request, so force a new context window
        // instead of consuming a pending `new_context` tool request.
        crate::compact_token_budget::run_inline_auto_compact_task(
            Arc::clone(sess),
            replacement_step_context,
            world_state,
        )
        .await?;
        return Ok(true);
    }

    match turn_context.provider.capabilities().remote_compaction {
        RemoteCompactionSupport::V2 => {
            let has_candidate = candidate.is_some();
            if !has_candidate {
                emit_compact_metric(
                    &sess.services.session_telemetry,
                    "remote_v2",
                    /*manual*/ false,
                );
            }
            let installed = run_inline_remote_auto_compact_task_v2(
                Arc::clone(sess),
                step_context,
                replacement_step_context,
                client_session,
                world_state,
                reason,
                phase,
                candidate,
                fallback,
            )
            .await?;
            if has_candidate && installed {
                emit_compact_metric(
                    &sess.services.session_telemetry,
                    "remote_v2",
                    /*manual*/ false,
                );
            }
            Ok(installed)
        }
        RemoteCompactionSupport::Unsupported => {
            emit_compact_metric(
                &sess.services.session_telemetry,
                "local",
                /*manual*/ false,
            );
            run_inline_auto_compact_task(
                Arc::clone(sess),
                step_context,
                replacement_step_context,
                world_state,
                reason,
                phase,
            )
            .await
        }
    }
}

pub(super) fn collect_explicit_app_ids_from_skill_items(
    skill_items: &[ResponseItem],
    connectors: &[connectors::AppInfo],
    skill_name_counts_lower: &HashMap<String, usize>,
) -> HashSet<String> {
    if skill_items.is_empty() || connectors.is_empty() {
        return HashSet::new();
    }

    let skill_messages = skill_items
        .iter()
        .filter_map(|item| match item {
            ResponseItem::Message { content, .. } => {
                content.iter().find_map(|content_item| match content_item {
                    ContentItem::InputText { text } => Some(text.clone()),
                    _ => None,
                })
            }
            _ => None,
        })
        .collect::<Vec<String>>();
    if skill_messages.is_empty() {
        return HashSet::new();
    }

    let mentions = collect_tool_mentions_from_messages(&skill_messages);
    let mention_names_lower = mentions
        .plain_names
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect::<HashSet<String>>();
    let mut connector_ids = mentions
        .paths
        .iter()
        .filter(|path| tool_kind_for_path(path) == ToolMentionKind::App)
        .filter_map(|path| app_id_from_path(path).map(str::to_string))
        .collect::<HashSet<String>>();

    let connector_slug_counts = build_connector_slug_counts(connectors);
    for connector in connectors {
        let slug = codex_connectors::metadata::connector_mention_slug(connector);
        let connector_count = connector_slug_counts.get(&slug).copied().unwrap_or(0);
        let skill_count = skill_name_counts_lower.get(&slug).copied().unwrap_or(0);
        if connector_count == 1 && skill_count == 0 && mention_names_lower.contains(&slug) {
            connector_ids.insert(connector.id.clone());
        }
    }

    connector_ids
}

#[instrument(level = "trace", skip_all)]
pub(crate) fn build_prompt(
    input: Vec<ResponseItem>,
    step_context: &StepContext,
    top_level_instructions: Option<BaseInstructions>,
) -> Prompt {
    let turn_context = &step_context.turn;
    Prompt {
        input,
        tools: if top_level_instructions.is_none() {
            // Hosted tools still require top-level Responses configuration.
            step_context
                .tool_router
                .model_visible_specs()
                .iter()
                .filter(|tool| matches!(tool, ToolSpec::WebSearch { .. }))
                .cloned()
                .collect()
        } else {
            step_context.tool_router.model_visible_specs()
        },
        parallel_tool_calls: true,
        base_instructions: top_level_instructions.unwrap_or_else(|| BaseInstructions {
            text: String::new(),
            provenance: None,
        }),
        output_schema: turn_context.final_output_json_schema.clone(),
        output_schema_strict: !crate::guardian::is_basic_session_source(
            &turn_context.session_source,
        ),
        prompt_cache_ttl: turn_context.prompt_cache_ttl,
        cyber_access_program: turn_context.cyber_access_program,
        saved_program: turn_context.extension_data.get(),
    }
}

/// Keep each attempt's tool attribution tied to the history that produced it.
struct SamplingInput {
    pending_reports: Arc<crate::turn_metadata::PendingReports>,
    history: crate::context_manager::ContextManager,
    native_realtime_origin: codex_extension_api::NativeRealtimeOrigin,
}

impl SamplingInput {
    async fn capture(session: &Session, turn: &TurnContext) -> Self {
        let state = session.state.lock().await;
        Self {
            history: state.clone_history(),
            pending_reports: Arc::clone(&state.pending_reports),
            native_realtime_origin: super::InputOrigin::for_tools(turn),
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[allow(deprecated)]
#[instrument(level = "trace",
    skip_all,
    fields(
        turn_id = %step_context.turn.sub_id,
        model = %step_context.settings.model_info.slug,
        cwd = %step_context.turn.cwd.display()
    )
)]
async fn run_sampling_request(
    sess: Arc<Session>,
    step_context: Arc<StepContext>,
    turn_store: Arc<codex_extension_api::ExtensionData>,
    turn_diff_tracker: SharedTurnDiffTracker,
    client_session: &mut ModelClientSession,
    input: SamplingInput,
    unfinished_plan_id: &mut Option<String>,
    cancellation_token: CancellationToken,
) -> CodexResult<Option<(SamplingRequestResult, Vec<String>)>> {
    let turn_context = Arc::clone(&step_context.turn);
    let preempt = step_context.preempt.clone().unwrap_or_default();
    let _input_watch = if let Some(preempt) = &step_context.preempt {
        sess.input_queue
            .watch_user_input(&sess.active_turn, &turn_context.sub_id, preempt.clone())
            .await
    } else {
        None
    };

    let mut tool_runtime = ToolCallRuntime::new(
        Arc::clone(&sess),
        Arc::clone(&step_context),
        Arc::clone(&turn_diff_tracker),
    );
    let _code_mode_worker = sess.services.code_mode_service.start_turn_worker(
        &sess,
        Arc::clone(&step_context),
        turn_diff_tracker,
    );
    let top_level_instructions = sess.top_level_instructions(&step_context).await;
    record_registration_metrics(
        &step_context.tool_router,
        &step_context.session_telemetry,
        top_level_instructions.is_none(),
    );
    let mut retry_state = ResponsesStreamRetryState::default();
    let mut initial_input = Some(input);
    let mut audio_recovery = crate::compact_audio::Recovery::default();
    let mut notify_messages = Vec::new();
    let mut executed_tool_calls_by_output = HashMap::new();
    let mut sampling_request = SamplingRequest::new(SamplingKind::Sampling);
    let lineage = &turn_context.turn_metadata_state.sampling;
    let mut previous = None;
    loop {
        // Running code-mode cells can request review while this response is in flight.
        // Keep the latest received ID until response.created replaces it.
        let first_attempt = initial_input.is_some();
        let mut input = if let Some(input) = initial_input.take() {
            input
        } else {
            SamplingInput::capture(&sess, &turn_context).await
        };
        let modalities = &step_context.settings.model_info.input_modalities;
        let mut ran_pre_compact = false;
        let (projected, has_audio) = loop {
            let prompt = input
                .history
                .clone()
                .for_prompt_annotated(modalities, sess.services.image_store.as_ref())
                .await;
            if !crate::compact_audio::applies(&turn_context, modalities)
                || !crate::compact_audio::has_audio(&prompt)
            {
                break (prompt, false);
            }
            let Some(plan) = crate::compact_audio::AudioTrim::plan(
                &input.history,
                &prompt,
                turn_context.history_sequence_at_start,
            ) else {
                break (prompt, true);
            };
            drop(prompt);
            if plan
                .install(&sess, &step_context, &input.history, &mut ran_pre_compact)
                .await?
            {
                if run_pending_session_start_hooks(&sess, &turn_context, &cancellation_token).await
                {
                    return Ok(None);
                }
                ran_pre_compact = false;
            }
            // Both a racing append and a successful checkpoint require a fresh
            // history/origin pair, including any context injected by hooks.
            input = SamplingInput::capture(&sess, &turn_context).await;
        };
        let guardian = crate::guardian::is_basic_session_source(&turn_context.session_source);
        // Guardian may add evidence after the request projection.
        if has_audio && !guardian {
            audio_recovery.prepare(&input.history, &projected);
        }
        let mut responses_metadata = sess
            .responses_metadata(step_context.as_ref(), CodexResponsesRequestKind::Turn)
            .await;
        let generating = true;
        // The normalized projection still has history sequences. Only an outer retry
        // rebuilds it. Guardian resampling reuses the same prompt.
        let mut reports = Vec::new();
        if generating && !sess.services.executed_tool_calls.captures_result_bodies() {
            let source = previous.get_or_insert_with(|| lineage.begin_step());
            responses_metadata.sampling_request_id = Some(sampling_request.id);
            (responses_metadata.predecessor_response_ids, reports) =
                input.pending_reports.prepare(source, &projected);
        }
        let mut prompt_input = projected
            .into_iter()
            .map(ResponseItemEnvelope::into_item)
            .collect::<Vec<_>>();
        let SamplingInput {
            history,
            native_realtime_origin,
            ..
        } = input;
        let input_item_count = history.raw_items().len();
        // A yielded cell retains its issuing attempt, even when the stream retries
        // with the same step extension data.
        let sampling_step_context = Arc::new(StepContext {
            sampled_through_sequence: Some(history.input_sequence()),
            native_realtime_origin,
            worker_self_stop: (turn_context.multi_agent_version == MultiAgentVersion::V3)
                .then(Arc::default),
            ..step_context.as_ref().clone()
        });
        tool_runtime.step_context = Arc::clone(&sampling_step_context);
        sess.services
            .executed_tool_calls
            .attach_to_prompt(&mut prompt_input, &mut executed_tool_calls_by_output);
        let mut prompt = build_prompt(
            prompt_input,
            step_context.as_ref(),
            top_level_instructions.clone(),
        );
        if guardian {
            crate::guardian::prepare_guardian_prompt(
                &sess,
                &mut prompt,
                step_context.as_ref(),
                &responses_metadata,
            )
            .await?;
        }
        if first_attempt && turn_context.config.notify.is_some() {
            notify_messages = legacy_notify_input_messages(&prompt.input);
        }
        let (submitted_audio, pending_audio) = {
            let model = &step_context.settings.model_info.slug;
            let provider = &turn_context.config.model_provider_id;
            let accepted = history
                .retained_context()
                .accepted_file_audio(model, provider);
            let pending = rejected_audio::pending_audio_confirmation(
                accepted,
                &turn_context.sub_id,
                model,
                provider,
                &prompt.input,
            );
            let clear_checkpoints = history.annotated_items().iter().filter_map(|envelope| {
                rejected_audio::clear_checkpoint(&envelope.item, envelope.metadata.as_ref())
            });
            let submitted = rejected_audio::SubmittedFileAudio::from_request(
                &prompt.input,
                accepted,
                clear_checkpoints,
            );
            (submitted, pending)
        };
        drop(history);
        let mut draining_for_mailbox = false;
        let mut saw_output = false;
        let tool_cancellation = cancellation_token.child_token();
        let result = try_run_sampling_request(
            &mut sampling_request,
            tool_runtime.clone(),
            Arc::clone(&sess),
            sampling_step_context,
            Arc::clone(&turn_store),
            client_session,
            &responses_metadata,
            reports,
            prompt,
            &mut audio_recovery,
            pending_audio,
            input_item_count,
            unfinished_plan_id,
            cancellation_token.child_token(),
            &mut draining_for_mailbox,
            &tool_cancellation,
            &mut saw_output,
        )
        .await;
        // Output can enter history before the stream completes. A retry or
        // continuation must not claim the old predecessor list is complete.
        if saw_output {
            lineage.mark_unknown();
            previous = None;
        }
        if SamplingInterrupt::enabled(&turn_context) && tool_cancellation.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }
        let err = match result {
            Ok(output) => {
                return Ok(Some((output, notify_messages)));
            }
            Err(err) => match err.details() {
                CodexErrorDetails::ContextWindowExceeded => {
                    sess.set_total_tokens_full(&turn_context).await;
                    return Err(err);
                }
                CodexErrorDetails::UsageLimitReached(UsageLimitReachedError {
                    rate_limits,
                    ..
                })
                | CodexErrorDetails::GatewaySpendLimitExceeded { rate_limits, .. } => {
                    if let Some(snapshot) = rate_limits.as_deref() {
                        sess.update_rate_limits(&turn_context, snapshot.clone())
                            .await;
                    }
                    return Err(err);
                }
                CodexErrorDetails::Fatal(_) => return Err(err),
                _ if is_terminal_sampling_outcome(&err) => return Err(err),
                _ => err,
            },
        };

        if audio_recovery.output_started()
            && matches!(err.details(), CodexErrorDetails::InvalidAudioInput { .. })
        {
            return Err(err);
        }
        let can_retry = !preempt.is_cancelled() && !draining_for_mailbox;
        if audio_recovery
            .handle_rejection(
                err.details(),
                &sess,
                &step_context,
                can_retry,
                &cancellation_token,
            )
            .await?
        {
            client_session.discard_websocket_continuation("audio_retry");
            if run_pending_session_start_hooks(&sess, &turn_context, &cancellation_token).await {
                return Ok(None);
            }
            turn_context.turn_timing_state.record_sampling_retry();
            continue;
        }

        // A steer can preempt retry handling. Finish this terminal failure with the
        // identity from the submitted request before draining any new recordings.
        let ids = if let Some(audio) = submitted_audio {
            audio
                .rejected_file_ids(err.details(), sess.services.image_store.as_ref())
                .await
        } else {
            Vec::new()
        };
        if !ids.is_empty() {
            turn_context
                .extension_data
                .insert(rejected_audio::RejectedAudioFileIds(ids));
            return Err(err);
        }
        let retry = handle_response_stream_error(
            &mut retry_state,
            err,
            client_session,
            &sess,
            &step_context,
            ResponsesStreamRequest::Sampling,
        )
        .or_cancel(&preempt)
        .or_cancel(&cancellation_token)
        .await?;
        if cancellation_token.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }
        // Recover typed errors (including filter guidance) before handing queued mail back
        // to the turn loop. Terminal errors and exhausted retries must still propagate.
        if preempt.is_cancelled() || (draining_for_mailbox && matches!(retry, Ok(Ok(())))) {
            return Ok(Some((
                SamplingRequestResult {
                    lineage: None,
                    needs_follow_up: true,
                    worker_self_stop: false,
                    mailbox_preempted: draining_for_mailbox,
                    last_agent_message: AssistantMessages::default(),
                },
                notify_messages,
            )));
        }
        retry??;
        turn_context.turn_timing_state.record_sampling_retry();
    }
}

pub(super) enum PreparedToolRecommendations {
    Endpoint(Vec<DiscoverableTool>),
    Legacy(Option<CodexAuth>),
}

impl PreparedToolRecommendations {
    #[instrument(name = "plugins.recommendations.load", level = "info", skip_all)]
    pub(super) async fn load(sess: &Session, turn_context: &TurnContext) -> Self {
        let auth = sess.services.auth_manager.auth().await;
        let endpoint_candidates = sess
            .services
            .plugins_manager
            .recommended_plugin_candidates_for_config(RecommendedPluginCandidatesInput {
                plugins_config: &turn_context.config.plugins_config_input(),
                auth: auth.as_ref(),
                disabled_tools: &turn_context.config.tool_suggest.disabled_tools,
                app_server_client_name: turn_context.app_server_client_name.as_deref(),
            })
            .await;
        match endpoint_candidates {
            Some(tools) => Self::Endpoint(tools),
            None => Self::Legacy(auth),
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[instrument(level = "trace",
    skip_all,
    fields(
        turn_id = %turn_context.sub_id,
        model = %model_info.slug,
        apps_enabled = turn_context.apps_enabled()
    )
)]
pub(super) async fn built_tools(
    sess: &Session,
    turn_context: &TurnContext,
    model_info: &codex_protocol::openai_models::ModelInfo,
    environments: &TurnEnvironmentSnapshot,
    mcp: &Arc<codex_mcp::McpBinding>,
    step_store: &ExtensionData,
    prepared_recommendations: Option<PreparedToolRecommendations>,
    dynamic_tools: &[codex_protocol::dynamic_tools::DynamicToolSpec],
) -> CodexResult<Arc<ToolRouter>> {
    let apps_enabled = turn_context.apps_enabled();
    let tool_suggest_candidates = match prepared_recommendations {
        Some(PreparedToolRecommendations::Endpoint(tools)) => Some(ToolSuggestCandidates {
            tools,
            presentation: ToolSuggestPresentation::RecommendationContext,
        }),
        Some(PreparedToolRecommendations::Legacy(auth)) if apps_enabled => {
            let accessible_connectors =
                connectors::accessible_connectors_from_mcp_tools(mcp.tools());
            let loaded_plugin_app_connector_ids = mcp
                .config()
                .connector_snapshot
                .connector_ids()
                .iter()
                .map(|connector_id| connector_id.0.clone())
                .collect::<Vec<_>>();
            match connectors::list_tool_suggest_discoverable_tools_with_auth(
                &turn_context.config,
                sess.services.plugins_manager.as_ref(),
                auth.as_ref(),
                &accessible_connectors,
                &loaded_plugin_app_connector_ids,
            )
            .instrument(trace_span!("built_tools.load_discoverable_tools"))
            .await
            {
                Ok(tools) => {
                    let tools = filter_request_plugin_install_discoverable_tools_for_client(
                        tools,
                        turn_context.app_server_client_name.as_deref(),
                    );
                    (!tools.is_empty()).then_some(ToolSuggestCandidates {
                        tools,
                        presentation: ToolSuggestPresentation::ListTool,
                    })
                }
                Err(err) => {
                    warn!("failed to load discoverable tool suggestions: {err:#}");
                    None
                }
            }
        }
        Some(PreparedToolRecommendations::Legacy(_)) | None => None,
    };
    let router = build_tool_router(
        sess,
        turn_context,
        model_info,
        environments,
        mcp,
        apps_enabled,
        step_store,
        tool_suggest_candidates.as_ref(),
        dynamic_tools,
    )?;
    if let Some(candidates) = tool_suggest_candidates
        && candidates.presentation == ToolSuggestPresentation::RecommendationContext
    {
        step_store.insert(candidates);
    }
    Ok(Arc::new(router))
}

/// Keep the ordinary last message and the last accepted final distinguishable:
/// commentary after a final must not replace the answer to a stopped root turn.
#[derive(Debug, Default)]
struct AssistantMessages {
    final_answer: Option<String>,
    trailing_commentary: Option<String>,
}

impl AssistantMessages {
    fn record(&mut self, message: AssistantText) {
        if message.is_final_answer {
            self.final_answer = Some(message.text);
            self.trailing_commentary = None;
        } else {
            self.trailing_commentary = Some(message.text);
        }
    }
}

#[derive(Debug)]
struct SamplingRequestResult {
    lineage: Option<SampleResult>,
    needs_follow_up: bool,
    worker_self_stop: bool,
    /// Queued mail interrupted sampling and must be drained before the next request.
    mailbox_preempted: bool,
    last_agent_message: AssistantMessages,
}

/// The client carries IDs from added to done, so deferred items only need to suppress deltas.
#[allow(
    clippy::large_enum_variant,
    reason = "Keep the single streaming item inline"
)]
enum ActiveItem {
    Streaming(TurnItem),
    Deferred,
}

fn streaming_item_for_delta<'a>(
    active: Option<&'a ActiveItem>,
    event: &str,
) -> Option<&'a TurnItem> {
    match active {
        Some(ActiveItem::Streaming(item)) => Some(item),
        Some(ActiveItem::Deferred) => None,
        None => {
            error_or_panic(format!("{event} without active item"));
            None
        }
    }
}

/// Ephemeral per-response state for streaming a single proposed plan.
/// This is intentionally not persisted or stored in session/state since it
/// only exists while a response is actively streaming. The final plan text
/// is extracted from the completed assistant message.
/// Tracks a single proposed plan item across a streaming response.
struct ProposedPlanItemState {
    item_id: String,
    started: bool,
    completed: bool,
}

/// Aggregated state used only while streaming a plan-mode response.
/// Includes per-item parsers, deferred agent message bookkeeping, and the plan item lifecycle.
struct PlanModeStreamState {
    /// Agent message items started by the model but deferred until we see non-plan text.
    pending_agent_message_items: HashMap<String, TurnItem>,
    /// Agent message items whose start notification has been emitted.
    started_agent_message_items: HashSet<String>,
    /// Leading whitespace buffered until we see non-whitespace text for an item.
    leading_whitespace_by_item: HashMap<String, String>,
    /// Tracks plan item lifecycle while streaming plan output.
    plan_item_state: ProposedPlanItemState,
}

impl PlanModeStreamState {
    fn new(unfinished_plan_id: Option<String>) -> Self {
        Self {
            pending_agent_message_items: HashMap::new(),
            started_agent_message_items: HashSet::new(),
            leading_whitespace_by_item: HashMap::new(),
            plan_item_state: ProposedPlanItemState {
                item_id: unfinished_plan_id.unwrap_or_else(|| Uuid::now_v7().to_string()),
                started: false,
                completed: false,
            },
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct AssistantMessageStreamParsers {
    plan_mode: bool,
    parsers_by_item: HashMap<String, AssistantTextStreamParser>,
}

type ParsedAssistantTextDelta = AssistantTextChunk;

impl AssistantMessageStreamParsers {
    pub(super) fn new(plan_mode: bool) -> Self {
        Self {
            plan_mode,
            parsers_by_item: HashMap::new(),
        }
    }

    fn parser_mut(&mut self, item_id: &str) -> &mut AssistantTextStreamParser {
        let plan_mode = self.plan_mode;
        self.parsers_by_item
            .entry(item_id.to_string())
            .or_insert_with(|| AssistantTextStreamParser::new(plan_mode))
    }

    pub(super) fn seed_item_text(&mut self, item_id: &str, text: &str) -> ParsedAssistantTextDelta {
        if text.is_empty() {
            return ParsedAssistantTextDelta::default();
        }
        self.parser_mut(item_id).push_str(text)
    }

    pub(super) fn parse_delta(&mut self, item_id: &str, delta: &str) -> ParsedAssistantTextDelta {
        self.parser_mut(item_id).push_str(delta)
    }

    pub(super) fn finish_item(&mut self, item_id: &str) -> ParsedAssistantTextDelta {
        let Some(mut parser) = self.parsers_by_item.remove(item_id) else {
            return ParsedAssistantTextDelta::default();
        };
        parser.finish()
    }

    fn drain_finished(&mut self) -> Vec<(String, ParsedAssistantTextDelta)> {
        let parsers_by_item = std::mem::take(&mut self.parsers_by_item);
        parsers_by_item
            .into_iter()
            .map(|(item_id, mut parser)| (item_id, parser.finish()))
            .collect()
    }
}

impl ProposedPlanItemState {
    /// Keep the ID across model requests until a completion claims it.
    fn unfinished_id(self) -> Option<String> {
        (!self.completed).then_some(self.item_id)
    }

    async fn start(&mut self, sess: &Session, turn_context: &TurnContext) {
        if self.started || self.completed {
            return;
        }
        self.started = true;
        let item = TurnItem::Plan(PlanItem {
            id: self.item_id.clone(),
            text: String::new(),
        });
        sess.emit_turn_item_started(turn_context, &item).await;
    }

    async fn push_delta(&mut self, sess: &Session, turn_context: &TurnContext, delta: &str) {
        if self.completed {
            return;
        }
        if delta.is_empty() {
            return;
        }
        let event = PlanDeltaEvent {
            thread_id: sess.thread_id.to_string(),
            turn_id: turn_context.sub_id.clone(),
            item_id: self.item_id.clone(),
            delta: delta.to_string(),
        };
        sess.send_event(turn_context, EventMsg::PlanDelta(event))
            .await;
    }

    async fn complete_with_text(
        &mut self,
        sess: &Session,
        turn_context: &TurnContext,
        text: String,
    ) {
        if self.completed || !self.started {
            return;
        }
        self.completed = true;
        let item = TurnItem::Plan(PlanItem {
            id: self.item_id.clone(),
            text,
        });
        sess.emit_turn_item_completed(turn_context, item).await;
    }
}

/// In plan mode we defer agent message starts until the parser emits non-plan
/// text. The parser buffers each line until it can rule out a tag prefix, so
/// plan-only outputs never show up as empty assistant messages.
async fn maybe_emit_pending_agent_message_start(
    sess: &Session,
    turn_context: &TurnContext,
    state: &mut PlanModeStreamState,
    item_id: &str,
) {
    if state.started_agent_message_items.contains(item_id) {
        return;
    }
    if let Some(item) = state.pending_agent_message_items.remove(item_id) {
        sess.emit_turn_item_started(turn_context, &item).await;
        state
            .started_agent_message_items
            .insert(item_id.to_string());
    }
}

/// Agent messages are text-only today; concatenate all text entries.
pub(crate) fn agent_message_text(item: &codex_protocol::items::AgentMessageItem) -> String {
    item.content
        .iter()
        .map(|entry| match entry {
            codex_protocol::items::AgentMessageContent::Text { text } => text.as_str(),
        })
        .collect()
}

#[derive(Debug, PartialEq)]
pub(super) enum RealtimeEventText {
    Handoff(String, Option<MessagePhase>),
    QuietReasoning(String),
}

pub(super) fn realtime_text_for_event(msg: &EventMsg) -> Option<RealtimeEventText> {
    match msg {
        EventMsg::ElicitationRequest(request)
            if matches!(
                &request.request,
                codex_protocol::approvals::ElicitationRequest::UserVerification { .. }
            ) =>
        {
            Some(RealtimeEventText::Handoff(
                UserVerificationNotice
                    .render()
                    .into_text()
                    .unwrap_or_default(),
                None,
            ))
        }
        EventMsg::AgentMessage(event) => Some(RealtimeEventText::Handoff(
            event.message.clone(),
            event.phase.clone(),
        )),
        EventMsg::ItemCompleted(event) => match &event.item {
            TurnItem::AgentMessage(item) => Some(RealtimeEventText::Handoff(
                agent_message_text(item),
                item.phase.clone(),
            )),
            TurnItem::Reasoning(item) => item
                .summary_text
                .iter()
                .rev()
                .map(|summary| summary.trim())
                .find(|summary| !summary.is_empty())
                .map(|summary| RealtimeEventText::QuietReasoning(summary.to_owned())),
            _ => None,
        },
        EventMsg::ExecApprovalRequest(_)
        | EventMsg::RequestPermissions(_)
        | EventMsg::ApplyPatchApprovalRequest(_)
        | EventMsg::RequestUserInput(_)
        | EventMsg::ElicitationRequest(_) => {
            let message = if matches!(
                msg,
                EventMsg::RequestUserInput(_) | EventMsg::ElicitationRequest(_)
            ) {
                "I need your input. Please respond in the app."
            } else {
                "I need your approval to continue. Please review the request in the app."
            };
            serde_json::to_string(msg)
                .ok()
                .map(|request| RealtimeEventText::Handoff(format!("{message}\n\n{request}"), None))
        }
        EventMsg::Error(_)
        | EventMsg::Warning(_)
        | EventMsg::AuthRecoveryStarted(_)
        | EventMsg::AuthRecoveryCompleted(_)
        | EventMsg::GuardianWarning(_)
        | EventMsg::RealtimeConversationStarted(_)
        | EventMsg::RealtimeConversationSdp(_)
        | EventMsg::RealtimeConversationRealtime(_)
        | EventMsg::RealtimeConversationClosed(_)
        | EventMsg::ModelReroute(_)
        | EventMsg::ModelVerification(_)
        | EventMsg::TurnModerationMetadata(_)
        | EventMsg::SafetyBuffering(_)
        | EventMsg::ContextCompacted(_)
        | EventMsg::ThreadRolledBack(_)
        | EventMsg::TurnStarted(_)
        | EventMsg::ThreadSettingsApplied(_)
        | EventMsg::TurnComplete(_)
        | EventMsg::TokenCount(_)
        | EventMsg::UserMessage(_)
        | EventMsg::AgentReasoning(_)
        | EventMsg::AgentReasoningRawContent(_)
        | EventMsg::AgentReasoningSectionBreak(_)
        | EventMsg::SessionConfigured(_)
        | EventMsg::EnvironmentConnected(_)
        | EventMsg::EnvironmentDisconnected(_)
        | EventMsg::ThreadGoalUpdated(_)
        | EventMsg::ThreadQueueChanged(_)
        | EventMsg::McpStartupUpdate(_)
        | EventMsg::McpStartupComplete(_)
        | EventMsg::McpToolCallBegin(_)
        | EventMsg::McpToolCallEnd(_)
        | EventMsg::ElicitationAbandoned(_)
        | EventMsg::NetworkApprovalResolved { .. }
        | EventMsg::PermissionReplyError { .. }
        | EventMsg::WebSearchBegin(_)
        | EventMsg::WebSearchEnd(_)
        | EventMsg::ExecCommandBegin(_)
        | EventMsg::ExecCommandOutputDelta(_)
        | EventMsg::TerminalInteraction(_)
        | EventMsg::ExecCommandEnd(_)
        | EventMsg::PatchApplyBegin(_)
        | EventMsg::PatchApplyUpdated(_)
        | EventMsg::PatchApplyEnd(_)
        | EventMsg::ImageGenerationBegin(_)
        | EventMsg::ImageGenerationEnd(_)
        | EventMsg::ViewImageToolCall(_)
        | EventMsg::DynamicToolCallRequest(_)
        | EventMsg::DynamicToolCallResponse(_)
        | EventMsg::GuardianAssessment(_)
        | EventMsg::DeprecationNotice(_)
        | EventMsg::StreamError(_)
        | EventMsg::TurnDiff(_)
        | EventMsg::RealtimeConversationListVoicesResponse(_)
        | EventMsg::PlanUpdate(_)
        | EventMsg::TurnAborted(_)
        | EventMsg::ShutdownComplete
        | EventMsg::EnteredReviewMode(_)
        | EventMsg::ExitedReviewMode(_)
        | EventMsg::RawResponseItem(_)
        | EventMsg::PrivateSessionEvent(_)
        | EventMsg::RawResponseCompleted(_)
        | EventMsg::ItemStarted(_)
        | EventMsg::HookStarted(_)
        | EventMsg::HookCompleted(_)
        | EventMsg::AgentMessageContentDelta(_)
        | EventMsg::PlanDelta(_)
        | EventMsg::ReasoningContentDelta(_)
        | EventMsg::ReasoningRawContentDelta(_)
        | EventMsg::CollabAgentSpawnBegin(_)
        | EventMsg::CollabAgentSpawnEnd(_)
        | EventMsg::CollabAgentInteractionBegin(_)
        | EventMsg::CollabAgentInteractionEnd(_)
        | EventMsg::CollabWaitingBegin(_)
        | EventMsg::CollabWaitingEnd(_)
        | EventMsg::CollabCloseBegin(_)
        | EventMsg::CollabCloseEnd(_)
        | EventMsg::CollabResumeBegin(_)
        | EventMsg::CollabResumeEnd(_)
        | EventMsg::SubAgentActivity(_) => None,
    }
}

/// Split the stream into normal assistant text vs. proposed plan content.
/// Normal text becomes AgentMessage deltas; plan content becomes PlanDelta +
/// TurnItem::Plan.
async fn handle_plan_segments(
    sess: &Session,
    turn_context: &TurnContext,
    state: &mut PlanModeStreamState,
    item_id: &str,
    segments: Vec<ProposedPlanSegment>,
) {
    for segment in segments {
        match segment {
            ProposedPlanSegment::Normal(delta) => {
                if delta.is_empty() {
                    continue;
                }
                let has_non_whitespace = delta.chars().any(|ch| !ch.is_whitespace());
                if !has_non_whitespace && !state.started_agent_message_items.contains(item_id) {
                    let entry = state
                        .leading_whitespace_by_item
                        .entry(item_id.to_string())
                        .or_default();
                    entry.push_str(&delta);
                    continue;
                }
                let delta = if !state.started_agent_message_items.contains(item_id) {
                    if let Some(prefix) = state.leading_whitespace_by_item.remove(item_id) {
                        format!("{prefix}{delta}")
                    } else {
                        delta
                    }
                } else {
                    delta
                };
                maybe_emit_pending_agent_message_start(sess, turn_context, state, item_id).await;

                let event = AgentMessageContentDeltaEvent {
                    thread_id: sess.thread_id.to_string(),
                    turn_id: turn_context.sub_id.clone(),
                    item_id: item_id.to_string(),
                    delta,
                };
                sess.send_event(turn_context, EventMsg::AgentMessageContentDelta(event))
                    .await;
            }
            ProposedPlanSegment::ProposedPlanStart => {
                if !state.plan_item_state.completed {
                    state.plan_item_state.start(sess, turn_context).await;
                }
            }
            ProposedPlanSegment::ProposedPlanDelta(delta) => {
                if !state.plan_item_state.completed {
                    if !state.plan_item_state.started {
                        state.plan_item_state.start(sess, turn_context).await;
                    }
                    state
                        .plan_item_state
                        .push_delta(sess, turn_context, &delta)
                        .await;
                }
            }
            ProposedPlanSegment::ProposedPlanEnd => {}
        }
    }
}

async fn emit_streamed_assistant_text_delta(
    sess: &Session,
    turn_context: &TurnContext,
    plan_mode_state: Option<&mut PlanModeStreamState>,
    item_id: &str,
    parsed: ParsedAssistantTextDelta,
) {
    if parsed.is_empty() {
        return;
    }
    if !parsed.citations.is_empty() {
        // Citation extraction is intentionally local for now; we strip citations from display text
        // but do not yet surface them in protocol events.
        let _citations = parsed.citations;
    }
    if let Some(state) = plan_mode_state {
        if !parsed.plan_segments.is_empty() {
            handle_plan_segments(sess, turn_context, state, item_id, parsed.plan_segments).await;
        }
        return;
    }
    if parsed.visible_text.is_empty() {
        return;
    }
    let event = AgentMessageContentDeltaEvent {
        thread_id: sess.thread_id.to_string(),
        turn_id: turn_context.sub_id.clone(),
        item_id: item_id.to_string(),
        delta: parsed.visible_text,
    };
    sess.send_event(turn_context, EventMsg::AgentMessageContentDelta(event))
        .await;
}

/// Flush buffered assistant text parser state when an assistant message item ends.
#[instrument(level = "trace", skip_all)]
async fn flush_assistant_text_segments_for_item(
    sess: &Session,
    turn_context: &TurnContext,
    plan_mode_state: Option<&mut PlanModeStreamState>,
    parsers: &mut AssistantMessageStreamParsers,
    item_id: &str,
) {
    let parsed = parsers.finish_item(item_id);
    emit_streamed_assistant_text_delta(sess, turn_context, plan_mode_state, item_id, parsed).await;
}

/// Flush any remaining buffered assistant text parser state at response completion.
#[instrument(level = "trace", skip_all)]
async fn flush_assistant_text_segments_all(
    sess: &Session,
    turn_context: &TurnContext,
    mut plan_mode_state: Option<&mut PlanModeStreamState>,
    parsers: &mut AssistantMessageStreamParsers,
) {
    for (item_id, parsed) in parsers.drain_finished() {
        emit_streamed_assistant_text_delta(
            sess,
            turn_context,
            plan_mode_state.as_deref_mut(),
            &item_id,
            parsed,
        )
        .await;
    }
}

/// Emit completion for plan items by parsing the finalized assistant message.
async fn maybe_complete_plan_item_from_message(
    sess: &Session,
    turn_context: &TurnContext,
    state: &mut PlanModeStreamState,
    item: &ResponseItem,
) {
    if let ResponseItem::Message { role, content, .. } = item
        && role == "assistant"
    {
        let mut text = String::new();
        for entry in content {
            if let ContentItem::OutputText { text: chunk, .. } = entry {
                text.push_str(chunk);
            }
        }
        if let Some(plan_text) = extract_proposed_plan_text(&text) {
            let (plan_text, _citations) = strip_citations(&plan_text);
            if !state.plan_item_state.started {
                state.plan_item_state.start(sess, turn_context).await;
            }
            state
                .plan_item_state
                .complete_with_text(sess, turn_context, plan_text)
                .await;
        }
    }
}

/// Emit a completed agent message in plan mode, respecting deferred starts.
async fn emit_agent_message_in_plan_mode(
    sess: &Session,
    turn_context: &TurnContext,
    agent_message: codex_protocol::items::AgentMessageItem,
    content_token_count: Option<u64>,
    state: &mut PlanModeStreamState,
) {
    let agent_message_id = agent_message.id.clone();
    let text = agent_message_text(&agent_message);
    if text.trim().is_empty() {
        state.pending_agent_message_items.remove(&agent_message_id);
        state.started_agent_message_items.remove(&agent_message_id);
        return;
    }

    maybe_emit_pending_agent_message_start(sess, turn_context, state, &agent_message_id).await;

    if !state
        .started_agent_message_items
        .contains(&agent_message_id)
    {
        let start_item = state
            .pending_agent_message_items
            .remove(&agent_message_id)
            .unwrap_or_else(|| {
                TurnItem::AgentMessage(codex_protocol::items::AgentMessageItem {
                    file_environment: agent_message.file_environment.clone(),
                    moderation: None,
                    id: agent_message_id.clone(),
                    content: Vec::new(),
                    phase: None,
                    memory_citation: None,
                    delivery: None,
                    questions: None,
                })
            });
        sess.emit_turn_item_started(turn_context, &start_item).await;
        state
            .started_agent_message_items
            .insert(agent_message_id.clone());
    }

    sess.emit_turn_item_completed_with_metadata(
        turn_context,
        TurnItem::AgentMessage(agent_message),
        content_token_count,
        /*user_input_extension_data*/ None,
    )
    .await;
    state.started_agent_message_items.remove(&agent_message_id);
}

/// Emit completion for a plan-mode turn item, handling agent messages specially.
async fn emit_turn_item_in_plan_mode(
    sess: &Session,
    turn_context: &TurnContext,
    turn_item: TurnItem,
    content_token_count: Option<u64>,
    previously_active_item: Option<&TurnItem>,
    state: &mut PlanModeStreamState,
) {
    match turn_item {
        TurnItem::AgentMessage(agent_message) => {
            emit_agent_message_in_plan_mode(
                sess,
                turn_context,
                agent_message,
                content_token_count,
                state,
            )
            .await;
        }
        _ => {
            if previously_active_item.is_none() {
                sess.emit_turn_item_started(turn_context, &turn_item).await;
            }
            sess.emit_turn_item_completed(turn_context, turn_item).await;
        }
    }
}

/// Handle a completed assistant response item in plan mode, returning true if handled.
#[allow(clippy::too_many_arguments)]
async fn handle_assistant_item_done_in_plan_mode(
    sess: &Session,
    step_context: &StepContext,
    turn_store: &codex_extension_api::ExtensionData,
    item: &ResponseItem,
    state: &mut PlanModeStreamState,
    previously_active_item: Option<&TurnItem>,
    last_agent_message: &mut AssistantMessages,
    moderation: Option<&codex_protocol::protocol::TargetedAnswerModeration>,
) -> bool {
    let turn_context = &step_context.turn;
    if let ResponseItem::Message { role, .. } = item
        && role == "assistant"
    {
        maybe_complete_plan_item_from_message(sess, turn_context, state, item).await;

        let mut finalized_facts = None;
        if let Some(mut finalized_turn_item) = finalize_non_tool_response_item(
            sess,
            &step_context.environments,
            TurnItemContributorPolicy::Run(turn_store),
            item,
            /*plan_mode*/ true,
        )
        .await
        {
            crate::stream_events_utils::apply_answer_moderation(
                &mut finalized_turn_item.turn_item,
                moderation,
            );
            finalized_facts = Some(finalized_turn_item.facts.clone());
            turn_context
                .turn_timing_state
                .remember_sampled_assistant_item(&finalized_turn_item.turn_item);
            emit_turn_item_in_plan_mode(
                sess,
                turn_context,
                finalized_turn_item.turn_item,
                finalized_turn_item.content_token_count,
                previously_active_item,
                state,
            )
            .await;
        }
        let final_last_agent_message = finalized_facts
            .as_ref()
            .and_then(|facts| facts.last_agent_message.clone());

        record_completed_response_item_with_finalized_facts(
            sess,
            step_context,
            item,
            finalized_facts.as_ref(),
        )
        .await;
        if let Some(agent_message) = final_last_agent_message {
            last_agent_message.record(agent_message);
        }
        return true;
    }
    false
}

#[instrument(level = "trace", skip_all)]
async fn drain_in_flight(
    in_flight: &mut (impl Stream<Item = CodexResult<ResponseItemEnvelope>> + Unpin),
    sess: Arc<Session>,
    step_context: &StepContext,
    tool_cancellation: &CancellationToken,
) {
    let turn_context = &step_context.turn;
    while let Some(res) = in_flight.next().await {
        match res {
            Ok(envelope) => {
                mark_thread_memory_mode_polluted_if_external_context(
                    sess.as_ref(),
                    turn_context.as_ref(),
                    &envelope.item,
                )
                .await;
                sess.record_step_items(step_context, vec![envelope], tool_cancellation)
                    .await;
            }
            Err(err) => {
                error_or_panic(format!("in-flight tool future failed during drain: {err}"));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[instrument(level = "trace",
    skip_all,
    fields(
        turn_id = %step_context.turn.sub_id,
        model = %step_context.settings.model_info.slug
    )
)]
async fn try_run_sampling_request(
    sampling_request: &mut SamplingRequest,
    tool_runtime: ToolCallRuntime,
    sess: Arc<Session>,
    step_context: Arc<StepContext>,
    turn_store: Arc<codex_extension_api::ExtensionData>,
    client_session: &mut ModelClientSession,
    responses_metadata: &CodexResponsesMetadata,
    reports: Vec<u64>,
    prompt: Prompt,
    audio_recovery: &mut crate::compact_audio::Recovery,
    mut pending_audio: Option<codex_history::AcceptedFileAudio>,
    input_item_count: usize,
    unfinished_plan_id: &mut Option<String>,
    cancellation_token: CancellationToken,
    draining_for_mailbox: &mut bool,
    tool_cancellation: &CancellationToken,
    saw_output: &mut bool,
) -> CodexResult<SamplingRequestResult> {
    let turn_context = Arc::clone(&step_context.turn);
    #[expect(deprecated, reason = "Classify feedback using the initial turn cwd.")]
    let diagnostic_cwd = &turn_context.cwd;
    feedback_tags!(
        model = step_context.settings.model_info.slug.clone(),
        approval_policy = turn_context.approval_policy(),
        sandbox_policy = tracing::field::display(
            turn_context
                .permission_profile()
                .legacy_sandbox_policy_label(diagnostic_cwd)
        ),
        effort = step_context.settings.reasoning_effort(),
        auth_mode = sess.services.auth_manager.auth_mode(),
        tags_json = tracing::field::display(serde_json::json!(crate::feedback_config::usage_tags(
            &turn_context.config,
            &sess.features,
            &step_context.settings.model_info,
            step_context.settings.service_tier.as_deref(),
        ))),
    );
    let inference_trace = sess.services.rollout_thread_trace.inference_trace_context(
        turn_context.sub_id.as_str(),
        step_context.settings.model_info.slug.as_str(),
        turn_context.provider.info().name.as_str(),
    );
    if client_session.inference_tools_changed(&step_context.tool_router.model_visible_specs()) {
        turn_context.turn_timing_state.record_tools_change();
    }
    // Do not enter this span: overlapping tools must not retain it past sampling.
    let sampling_span = trace_span!(
        "codex.sampling",
        codex.turn.phase = "sampling",
        conversation.id = %sess.thread_id,
        turn.id = %turn_context.sub_id,
    );
    let uses_sequential_cutoff_reasoning_summaries = turn_context
        .config
        .features
        .enabled(Feature::ConcurrentReasoningSummaries)
        && turn_context.provider.info().is_openai();
    let mut preempt = step_context.preempt.clone().unwrap_or_default();
    let effort = sess
        .reasoning_effort_for_request(&step_context.settings, super::RequestEffortUsage::Sampling)
        .await;
    let mut sampling_timing_guard = turn_context
        .turn_timing_state
        .begin_sampling(&step_context.session_telemetry);
    let mut response_id_for_assessment = None;
    let mut answer_moderation: Option<codex_protocol::protocol::TargetedAnswerModeration> = None;
    let mut pending_assessment: Option<codex_api::GuardianAssessment> = None;
    let mut response_completed = false;
    let mut terminal_response = None;
    let mut requested_drain = false;
    let mut includes_reasoning = step_context.settings.model_info.use_responses_lite;
    let accept_actor_assessments = turn_context.config.guardian_model_provider.is_none();
    let prompt = Arc::new(prompt);
    let mut resampling = crate::guardian::ResponseResampling::new(&sess, &prompt);
    let interrupt_at_boundary = SamplingInterrupt::enabled(&turn_context);
    let wait_for_output = audio_recovery.wait_for_output();
    let mut stream_request = async |prompt: Arc<Prompt>| {
        let send = client_session
            .open_model_response(
                &prompt,
                &step_context.settings.model_info,
                &step_context.session_telemetry,
                SamplingOptions {
                    reasoning_effort: effort.clone(),
                    reasoning_summary: step_context.settings.reasoning_summary,
                    service_tier: step_context.settings.service_tier.clone(),
                },
                responses_metadata,
                &inference_trace,
            )
            .instrument(trace_span!("stream_request"));
        let send = async {
            if interrupt_at_boundary {
                SamplingInterrupt::register(&sess, &turn_context, tool_cancellation).await?;
            }
            let mut opened = send.await?;
            opened.wait_for_output = wait_for_output;
            Ok(opened)
        };
        sampling_request
            .open(
                &sess,
                &step_context,
                &step_context.settings.model_info.slug,
                &cancellation_token,
                send,
            )
            .await
    };
    let mut stream = match stream_request(prompt)
        .or_cancel(&cancellation_token)
        .await?
    {
        Ok(stream) => stream,
        Err(error) => {
            if interrupt_at_boundary {
                SamplingInterrupt::unregister(&sess, &turn_context).await;
            }
            return Err(error);
        }
    };
    let can_interrupt = turn_context
        .config
        .features
        .enabled(Feature::InterruptOnCancel)
        && step_context.settings.model_info.use_responses_lite
        && stream.interrupt.is_some();
    if cancellation_token.is_cancelled() && !can_interrupt {
        return Err(CodexErr::TurnAborted);
    }
    let streaming = turn_context.config.response_process_mode
        == codex_config::config_toml::ResponseProcessMode::Streaming;
    let mut wait_for_bill_only = false;
    let mut in_flight = FuturesOrdered::new();
    let mut response_work = ResponseWork::default();
    let mut needs_follow_up = false;
    let mut last_agent_message = AssistantMessages::default();
    let mut active_item = None;
    let mut active_tool_argument_diff_consumer: Option<(
        String,
        Box<dyn ToolArgumentDiffConsumer>,
    )> = None;
    let mut should_emit_token_count = false;
    const MAX_ANALYTICS_TOOL_CALL_IDS_PER_RESPONSE: usize = 256;
    let mut analytics_tool_call_ids = Vec::new();
    let reasoning_effort = step_context
        .settings
        .reasoning_effort()
        .or(step_context
            .settings
            .model_info
            .default_reasoning_level
            .as_ref())
        .map(std::string::ToString::to_string)
        .unwrap_or_else(|| "default".to_string());
    let plan_mode = turn_context.mode() == ModeKind::Plan;
    let sampled_text = turn_context
        .turn_timing_state
        .track_sampled_text(&cancellation_token);
    let mut assistant_message_stream_parsers = AssistantMessageStreamParsers::new(plan_mode);
    let mut plan_mode_state =
        plan_mode.then(|| PlanModeStreamState::new(unfinished_plan_id.clone()));
    let defer_streamed_turn_items_for_contributors =
        !sess.services.extensions.turn_item_contributors().is_empty();
    let receiving_span = trace_span!("receiving_stream");
    // Sending the request starts the first item, even before the first stream event arrives.
    let mut between_items = false;
    let mut stopping_tools = false;
    let mut completed_tools = Vec::new();
    let outcome: CodexResult<SamplingRequestResult> = loop {
        if response_completed && resampling.accepted_output.is_empty() {
            if resampling.update_usage_boundary {
                sess.state.lock().await.history.reset_last_usage_boundary();
            }
            // A completed final retained during the drain can defer queue-only mail.
            // Recheck that boundary instead of reopening it solely because we interrupted.
            let mailbox_preempted = *draining_for_mailbox
                && sess
                    .input_queue
                    .should_preempt_sampling_for_mail(&sess.active_turn, &turn_context.sub_id)
                    .await;
            let needs_follow_up = needs_follow_up || mailbox_preempted;
            let lineage = match terminal_response {
                Some((id, false)) => Some(SampleResult::Completed(id, reports)),
                Some((id, true)) if requested_drain && needs_follow_up => {
                    Some(SampleResult::InterruptedContinuation(id))
                }
                Some((_, true)) | None => None,
            };
            break Ok(SamplingRequestResult {
                lineage,
                needs_follow_up,
                worker_self_stop: false,
                mailbox_preempted,
                last_agent_message,
            });
        }
        let handle_responses = trace_span!(
            parent: &receiving_span,
            "handle_responses",
            otel.name = field::Empty,
            tool_name = field::Empty,
            from = field::Empty,
            codex.request.reasoning_effort = %reasoning_effort,
            gen_ai.usage.input_tokens = field::Empty,
            gen_ai.usage.cache_read.input_tokens = field::Empty,
            gen_ai.usage.cache_write.input_tokens = field::Empty,
            gen_ai.usage.output_tokens = field::Empty,
            codex.usage.reasoning_output_tokens = field::Empty,
            codex.usage.total_tokens = field::Empty,
            codex.response.receive_wait_ms = field::Empty,
        );

        let receive_started = Instant::now();
        let receive = resampling
            .next(&mut stream)
            .instrument(trace_span!(parent: &handle_responses, "receiving"))
            .or_cancel(&preempt)
            .or_cancel(&cancellation_token);
        let event = tokio::select! {
            biased;
            () = tool_cancellation.cancelled(), if interrupt_at_boundary && between_items => break Err(CodexErr::TurnAborted),
            () = tool_cancellation.cancelled(), if interrupt_at_boundary && !stopping_tools => {
                stopping_tools = true;
                continue;
            }
            Some(output) = in_flight.next(), if stopping_tools && !in_flight.is_empty() => {
                // Drive cancellation now and record the outputs after the retained item.
                completed_tools.push(output);
                continue;
            }
            event = receive => event,
        };
        // Split the existing iteration span without adding another span per streamed delta.
        handle_responses.record(
            "codex.response.receive_wait_ms",
            receive_started.elapsed().as_secs_f64() * 1000.0,
        );
        let event = match event {
            Ok(Ok(event)) => event,
            Ok(Err(_)) => {
                if *draining_for_mailbox
                    || (interrupt_at_boundary && tool_cancellation.is_cancelled())
                {
                    preempt = CancellationToken::new();
                    continue;
                }
                if stream.interrupt.is_none() {
                    // Stop upstream polling, but keep receiving until any completion already
                    // observed by the mapper has finished accounting.
                    wait_for_bill_only =
                        streaming || !stream.settlement_started.load(Ordering::Acquire);
                    stream.consumer_dropped.cancel();
                } else if !stream.settlement_started.load(Ordering::Acquire)
                    && let Some(interrupt) = stream.interrupt.take()
                    && step_context.settings.model_info.use_responses_lite
                {
                    requested_drain = interrupt.send(codex_api::ResponseInterrupt::Drain).is_ok();
                }
                // A steer cannot start another request before the accounting owner returns its decision.
                preempt = CancellationToken::new();
                needs_follow_up = true;
                continue;
            }
            Err(_) => break Err(CodexErr::TurnAborted),
        };

        let event = SamplingStream::accept_for_turn(event, &cancellation_token);
        let Some(crate::client_common::SamplingEvent { event, hook_output }) = event else {
            if stream.consumer_dropped.is_cancelled() {
                break Ok(SamplingRequestResult {
                    lineage: None,
                    needs_follow_up: true,
                    worker_self_stop: false,
                    mailbox_preempted: *draining_for_mailbox,
                    last_agent_message,
                });
            }
            break Err(CodexErr::Stream(
                "stream closed before response.completed".into(),
            ));
        };
        let event = match event {
            Ok(event) => event,
            Err(err) => {
                if let CodexErrorDetails::ResponseIncomplete(incomplete) = err.details() {
                    sess.record_incomplete_response_usage(
                        &turn_context,
                        Some(&step_context.settings),
                        incomplete,
                        hook_output,
                    )
                    .await;
                    should_emit_token_count |= incomplete.token_usage.is_some();
                }
                if *draining_for_mailbox
                    && (matches!(err.details(), CodexErrorDetails::Stream(_))
                        || err.requires_http_fallback())
                {
                    // Mail already requires a follow-up, even if the producer exited before
                    // receiving the interrupt. Do not retry without that pending input.
                    break Ok(SamplingRequestResult {
                        lineage: None,
                        needs_follow_up: true,
                        worker_self_stop: false,
                        mailbox_preempted: true,
                        last_agent_message,
                    });
                }
                break Err(err);
            }
        };

        audio_recovery.observe(&event);
        // A steer can cut off unread items on an HTTP stream while the owner posts its bill.
        // Consume the terminal accounting decision before opening the follow-up request.
        if wait_for_bill_only && !matches!(event, ResponseEvent::Completed { .. }) {
            continue;
        }

        let Some(event) = resampling.filter(event, &step_context.tool_router) else {
            continue;
        };
        step_context
            .session_telemetry
            .record_responses(&handle_responses, &event);

        match event {
            ResponseEvent::Created { response_id } => {
                answer_moderation = None;
                pending_assessment = None;
                response_id_for_assessment.clone_from(&response_id);
                if let Some(sampled_text) = &sampled_text {
                    sampled_text.set_response_id(response_id.as_deref());
                }
                if let Some(response_id) = response_id {
                    turn_context
                        .extension_data
                        .insert(crate::guardian::ParentResponse {
                            id: response_id.clone(),
                            routing_affinity: stream.routing_affinity.clone(),
                        });
                    turn_context
                        .extension_data
                        .insert(codex_api::ResponseId(response_id));
                }
            }
            ResponseEvent::OutputItemDone(item) => {
                *saw_output |= responses_metadata.sampling_request_id.is_some();
                between_items = true;
                // Serving emits one final value immediately before this item's completion.
                // After this handoff, the invocation/cell owns it independently of the stream.
                let guardian_probe = pending_assessment
                    .take()
                    .filter(|value| item.id().is_some_and(|id| id.as_str() == value.item_id))
                    .map(|value| value.requires_review);
                sess.reserve_assistant_message_order(&turn_context, &item)
                    .await;
                if analytics_tool_call_ids.len() < MAX_ANALYTICS_TOOL_CALL_IDS_PER_RESPONSE {
                    let call_id = match &item {
                        ResponseItem::FunctionCall { call_id, .. }
                        | ResponseItem::CustomToolCall { call_id, .. } => Some(call_id.as_str()),
                        ResponseItem::ToolSearchCall { call_id, .. }
                        | ResponseItem::LocalShellCall { call_id, .. } => call_id.as_deref(),
                        ResponseItem::WebSearchCall { id, .. }
                        | ResponseItem::ImageGenerationCall { id, .. } => {
                            id.as_ref().map(codex_protocol::ResponseItemId::as_str)
                        }
                        _ => None,
                    };
                    if let Some(call_id) = call_id {
                        analytics_tool_call_ids.push(call_id.to_string());
                    }
                }
                if let Some((_, mut consumer)) = active_tool_argument_diff_consumer.take()
                    && let Ok(Some(event)) = consumer.finish()
                {
                    sess.send_event(&turn_context, event).await;
                }
                let previously_streamed_item = match active_item.take() {
                    Some(ActiveItem::Streaming(item)) => Some(item),
                    Some(ActiveItem::Deferred) | None => None,
                };
                if let Some(previous) = previously_streamed_item.as_ref()
                    && matches!(previous, TurnItem::AgentMessage(_))
                {
                    let item_id = previous.id();
                    flush_assistant_text_segments_for_item(
                        &sess,
                        &turn_context,
                        plan_mode_state.as_mut(),
                        &mut assistant_message_stream_parsers,
                        &item_id,
                    )
                    .await;
                }
                if let Some(state) = plan_mode_state.as_mut()
                    && handle_assistant_item_done_in_plan_mode(
                        &sess,
                        &step_context,
                        turn_store.as_ref(),
                        &item,
                        state,
                        previously_streamed_item.as_ref(),
                        &mut last_agent_message,
                        answer_moderation.as_ref(),
                    )
                    .await
                {
                    continue;
                }

                if responses_metadata.sampling_request_id.is_some()
                    && let Some(id) = &response_id_for_assessment
                    && matches!(
                        item,
                        ResponseItem::FunctionCall { .. } | ResponseItem::CustomToolCall { .. }
                    )
                    && crate::turn_metadata::supported_response_id(id)
                {
                    let source = &tool_runtime.step_context.source_response_id;
                    source.get_or_init(|| id.clone());
                }
                let mut tool_runtime = tool_runtime.clone();
                if guardian_probe.is_some() {
                    let tool_step = Arc::make_mut(&mut tool_runtime.step_context);
                    // Probe results are observations; async Guardian remains authoritative.
                    tool_step.serving_assessment = None;
                    tool_step.guardian_probe = guardian_probe;
                }
                let mut ctx = HandleOutputCtx {
                    sess: sess.clone(),
                    step_context: Arc::clone(&step_context),
                    turn_store: Arc::clone(&turn_store),
                    tool_runtime,
                    cancellation_token: tool_cancellation.child_token(),
                };
                if *draining_for_mailbox {
                    // Retain buffered calls in history, but use the existing pre-dispatch
                    // cancellation path so they cannot run ahead of the queued mail.
                    ctx.cancellation_token.cancel();
                }

                let preempt_for_mailbox_mail = match &item {
                    ResponseItem::Message { role, phase, .. } => {
                        role == "assistant"
                            && matches!(
                                phase,
                                Some(MessagePhase::Commentary | MessagePhase::PartialAnswer)
                            )
                    }
                    ResponseItem::Reasoning { .. } => true,
                    ResponseItem::AgentMessage { .. } => false,
                    ResponseItem::AdditionalTools { .. }
                    | ResponseItem::LocalShellCall { .. }
                    | ResponseItem::FunctionCall { .. }
                    | ResponseItem::ToolSearchCall { .. }
                    | ResponseItem::FunctionCallOutput { .. }
                    | ResponseItem::CustomToolCall { .. }
                    | ResponseItem::CustomToolCallOutput { .. }
                    | ResponseItem::ToolSearchOutput { .. }
                    | ResponseItem::WebSearchCall { .. }
                    | ResponseItem::ImageGenerationCall { .. }
                    | ResponseItem::Compaction { .. }
                    | ResponseItem::ConfigurationUpdate { .. }
                    | ResponseItem::CompactionTrigger { .. }
                    | ResponseItem::ContextCompaction { .. }
                    | ResponseItem::Other => false,
                };

                let output_result = match handle_output_item_done(
                    &mut ctx,
                    item,
                    previously_streamed_item,
                    answer_moderation.as_ref(),
                )
                .instrument(handle_responses)
                .await
                {
                    Ok(output_result) => output_result,
                    Err(err) => break Err(err),
                };
                if let Some(tool) = output_result.tool_future {
                    in_flight.push_back(tool);
                }
                if let Some(agent_message) = output_result.last_agent_message {
                    last_agent_message.record(agent_message);
                }
                needs_follow_up |= output_result.needs_follow_up;
                // Hosts can keep the current response intact and deliver mail before the next
                // model request instead of cutting off its remaining tool calls.
                if preempt_for_mailbox_mail
                    && !(interrupt_at_boundary && tool_cancellation.is_cancelled())
                    && !*draining_for_mailbox
                    && !turn_context
                        .config
                        .features
                        .enabled(Feature::DeferMailboxPreemption)
                    && sess
                        .input_queue
                        .should_preempt_sampling_for_mail(&sess.active_turn, &turn_context.sub_id)
                        .await
                {
                    tracing::event!(
                        name: "codex.mailbox_preemption",
                        target: "codex_otel.trace_safe",
                        tracing::Level::INFO,
                        event.name = "codex.mailbox_preemption",
                        conversation.id = %sess.thread_id,
                        turn.id = %turn_context.sub_id,
                    );
                    if step_context.settings.model_info.use_responses_lite
                        && stream.interrupt.is_some()
                    {
                        if !stream.settlement_started.load(Ordering::Acquire)
                            && let Some(interrupt) = stream.interrupt.take()
                        {
                            // Completion can already be buffered when the interrupt receiver closes.
                            requested_drain =
                                interrupt.send(codex_api::ResponseInterrupt::Drain).is_ok();
                        }
                    } else {
                        wait_for_bill_only =
                            streaming || !stream.settlement_started.load(Ordering::Acquire);
                        stream.consumer_dropped.cancel();
                    }
                    // Keep the response ID and terminal decision. Later tools receive a denial.
                    *draining_for_mailbox = true;
                    continue;
                }
            }
            ResponseEvent::OutputItemAdded(item) => {
                between_items = false;
                sess.reserve_assistant_message_order(&turn_context, &item)
                    .await;
                if !*draining_for_mailbox
                    && let ResponseItem::CustomToolCall {
                        call_id,
                        name,
                        namespace,
                        ..
                    } = &item
                {
                    let tool_name = ToolName::new(namespace.clone(), name.as_str());
                    active_tool_argument_diff_consumer = tool_runtime
                        .create_diff_consumer(&tool_name)
                        .map(|consumer| (call_id.clone(), consumer));
                } else if matches!(&item, ResponseItem::FunctionCall { .. }) {
                    active_tool_argument_diff_consumer = None;
                }
                // A drain may discard the partial item, and contributors may rewrite it.
                // Wait for OutputItemDone before parsing or exposing it in either case.
                if *draining_for_mailbox || defer_streamed_turn_items_for_contributors {
                    active_item = Some(ActiveItem::Deferred);
                    continue;
                }
                if let Some(mut turn_item) = handle_non_tool_response_item(
                    sess.as_ref(),
                    &step_context.environments,
                    TurnItemContributorPolicy::Skip,
                    &item,
                    plan_mode,
                )
                .await
                {
                    let mut seeded_parsed: Option<ParsedAssistantTextDelta> = None;
                    let mut seeded_item_id: Option<String> = None;
                    if matches!(turn_item, TurnItem::AgentMessage(_))
                        && let Some(raw_text) = raw_assistant_output_text_from_item(&item)
                    {
                        let item_id = turn_item.id();
                        let mut seeded =
                            assistant_message_stream_parsers.seed_item_text(&item_id, &raw_text);
                        if let TurnItem::AgentMessage(agent_message) = &mut turn_item {
                            agent_message.content =
                                vec![codex_protocol::items::AgentMessageContent::Text {
                                    text: if plan_mode {
                                        String::new()
                                    } else {
                                        std::mem::take(&mut seeded.visible_text)
                                    },
                                }];
                        }
                        seeded_parsed = plan_mode.then_some(seeded);
                        seeded_item_id = Some(item_id);
                    }
                    turn_context
                        .turn_timing_state
                        .remember_sampled_assistant_item(&turn_item);
                    if let Some(state) = plan_mode_state.as_mut()
                        && matches!(turn_item, TurnItem::AgentMessage(_))
                    {
                        let item_id = turn_item.id();
                        state
                            .pending_agent_message_items
                            .insert(item_id, turn_item.clone());
                    } else {
                        sess.emit_turn_item_started(&turn_context, &turn_item).await;
                    }
                    if let (Some(state), Some(item_id), Some(parsed)) = (
                        plan_mode_state.as_mut(),
                        seeded_item_id.as_deref(),
                        seeded_parsed,
                    ) {
                        emit_streamed_assistant_text_delta(
                            &sess,
                            &turn_context,
                            Some(state),
                            item_id,
                            parsed,
                        )
                        .await;
                    }
                    active_item = Some(ActiveItem::Streaming(turn_item));
                }
            }
            ResponseEvent::ServerModel(server_model) => {
                if !turn_context
                    .server_model_warning_emitted
                    .load(Ordering::Relaxed)
                    && sess
                        .maybe_warn_on_server_model_mismatch(&step_context, server_model)
                        .await
                {
                    turn_context
                        .server_model_warning_emitted
                        .store(true, Ordering::Relaxed);
                }
            }
            ResponseEvent::ModelVerifications(verifications) => {
                if !turn_context
                    .model_verification_emitted
                    .swap(true, Ordering::Relaxed)
                {
                    sess.emit_model_verification(&turn_context, verifications)
                        .await;
                }
            }
            ResponseEvent::TurnModerationMetadata(metadata) => {
                answer_moderation = metadata
                    .metadata
                    .get("final_answer_moderation")
                    .and_then(|marker| serde::Deserialize::deserialize(marker).ok());
                sess.emit_turn_moderation_metadata(&turn_context, metadata)
                    .await;
            }
            ResponseEvent::GuardianAssessment(assessment) => {
                if accept_actor_assessments
                    && response_id_for_assessment.as_deref()
                        == Some(assessment.response_id.as_str())
                {
                    pending_assessment = Some(assessment);
                }
            }
            ResponseEvent::SafetyBuffering(buffering) => {
                sess.send_event(
                    &turn_context,
                    EventMsg::SafetyBuffering(SafetyBufferingEvent {
                        model: step_context.settings.model_info.slug.clone(),
                        use_cases: buffering.use_cases,
                        reasons: buffering.reasons,
                        show_buffering_ui: buffering.show_buffering_ui,
                        faster_model: buffering.faster_model,
                    }),
                )
                .await;
            }
            ResponseEvent::ServerReasoningIncluded(included) => {
                includes_reasoning = included;
            }
            ResponseEvent::RateLimits(snapshot) => {
                // Update internal state with latest rate limits, but defer sending until
                // token usage is available to avoid duplicate TokenCount events.
                sess.record_rate_limits_info(snapshot).await;
                should_emit_token_count = true;
            }
            ResponseEvent::ModelsEtag(etag) => {
                // Update internal state with latest models etag
                sess.services
                    .models_manager
                    .refresh_if_new_etag(etag, turn_context.config.http_client_factory())
                    .await;
            }
            ResponseEvent::Completed {
                interrupted,
                response_id,
                token_usage,
                usage_metadata,
                reasoning_removals,
                end_turn,
                engine_timing,
            } => {
                let retry_prompt = resampling.finish_response(
                    end_turn,
                    token_usage.is_some(),
                    stream.upstream_request_id.as_deref(),
                    &response_id,
                );
                if let Some(accepted) = pending_audio.take() {
                    sess.record_retained_context(
                        codex_history::RetainedContextEvent::AcceptedFileAudio {
                            evidence: Arc::new(accepted),
                        },
                    )
                    .await;
                }
                sess.state.lock().await.last_sampling_cot_removed =
                    reasoning_removals.as_ref().map(|counts| !counts.is_empty());
                sampling_timing_guard
                    .set_engine_timing(engine_timing.and_then(|timing| timing.completed));
                response_completed = true;
                sess.services
                    .analytics_events_client
                    .track_code_mode_tool_call(
                        codex_analytics::CodeModeToolCallFact::SamplingResponseCompleted {
                            thread_id: sess.thread_id.to_string(),
                            turn_id: turn_context.sub_id.clone(),
                            response_id: response_id.clone(),
                            tool_call_ids: std::mem::take(&mut analytics_tool_call_ids),
                        },
                    );
                if let Some(sampled_text) = &sampled_text {
                    sampled_text.fill_response_id(&response_id);
                }
                flush_assistant_text_segments_all(
                    &sess,
                    &turn_context,
                    plan_mode_state.as_mut(),
                    &mut assistant_message_stream_parsers,
                )
                .await;
                sess.record_observed_response_completed(
                    &turn_context,
                    Some(&step_context.settings),
                    &response_id,
                    token_usage.as_ref(),
                    usage_metadata.as_ref(),
                )
                .await;
                let mut hook_output = hook_output;
                response_work.accept_charge(&mut hook_output);
                let budget_result = sess
                    .record_token_usage_info(
                        &turn_context,
                        &step_context.settings,
                        crate::client_common::SamplingUsage {
                            provider: token_usage,
                            charge: hook_output,
                        },
                        if retry_prompt.is_some() {
                            super::TokenUsageContext::SpendingOnly
                        } else {
                            super::TokenUsageContext::Sampling {
                                includes_reasoning,
                                input_item_count,
                            }
                        },
                    )
                    .await;
                should_emit_token_count = true;
                if let Err(err) = budget_result {
                    break Err(err);
                }
                if wait_for_bill_only {
                    break Ok(SamplingRequestResult {
                        lineage: None,
                        needs_follow_up: true,
                        worker_self_stop: false,
                        mailbox_preempted: *draining_for_mailbox,
                        last_agent_message,
                    });
                }
                if let Some(prompt) = retry_prompt {
                    sampling_timing_guard.mark_resampled();
                    requested_drain = false;
                    response_completed = false;
                    response_id_for_assessment = None;
                    if let Some(sampled_text) = &sampled_text {
                        sampled_text.reset_for_retry();
                    }
                    pending_assessment = None;
                    includes_reasoning = step_context.settings.model_info.use_responses_lite;
                    stream = match stream_request(prompt).or_cancel(&cancellation_token).await {
                        Ok(Ok(stream)) => stream,
                        Ok(Err(error)) => break Err(error),
                        Err(error) => break Err(error.into()),
                    };
                    continue;
                }
                if let Some(false) = end_turn {
                    needs_follow_up = true;
                }
                if responses_metadata.sampling_request_id.is_some() {
                    terminal_response = Some((response_id, interrupted));
                }
            }
            ResponseEvent::OutputTextDelta(delta) => {
                // In review child threads, suppress assistant text deltas; the
                // UI will show a selection popup from the final ReviewOutput.
                if let Some(active) =
                    streaming_item_for_delta(active_item.as_ref(), "OutputTextDelta")
                {
                    let item_id = active.id();
                    if matches!(active, TurnItem::AgentMessage(_)) {
                        let parsed = assistant_message_stream_parsers.parse_delta(&item_id, &delta);
                        emit_streamed_assistant_text_delta(
                            &sess,
                            &turn_context,
                            plan_mode_state.as_mut(),
                            &item_id,
                            parsed,
                        )
                        .await;
                    } else {
                        let event = AgentMessageContentDeltaEvent {
                            thread_id: sess.thread_id.to_string(),
                            turn_id: turn_context.sub_id.clone(),
                            item_id,
                            delta,
                        };
                        sess.send_event(&turn_context, EventMsg::AgentMessageContentDelta(event))
                            .await;
                    }
                }
            }
            ResponseEvent::ToolCallInputDelta {
                item_id: _,
                call_id,
                delta,
            } => {
                let Some((active_call_id, consumer)) = active_tool_argument_diff_consumer.as_mut()
                else {
                    continue;
                };
                let call_id = match call_id {
                    Some(call_id) if call_id.as_str() != active_call_id.as_str() => continue,
                    Some(call_id) => call_id,
                    None => active_call_id.clone(),
                };
                if let Some(event) = consumer.consume_diff(turn_context.as_ref(), call_id, &delta) {
                    sess.send_event(&turn_context, event).await;
                }
            }
            ResponseEvent::ReasoningSummaryDelta {
                delta,
                summary_index,
            } => {
                if uses_sequential_cutoff_reasoning_summaries {
                    continue;
                }
                if let Some(active) =
                    streaming_item_for_delta(active_item.as_ref(), "ReasoningSummaryDelta")
                {
                    let event = ReasoningContentDeltaEvent {
                        thread_id: sess.thread_id.to_string(),
                        turn_id: turn_context.sub_id.clone(),
                        item_id: active.id(),
                        delta,
                        summary_index,
                    };
                    sess.send_event(&turn_context, EventMsg::ReasoningContentDelta(event))
                        .await;
                }
            }
            ResponseEvent::ReasoningSummaryPartAdded { summary_index } => {
                if uses_sequential_cutoff_reasoning_summaries {
                    continue;
                }
                if let Some(active) =
                    streaming_item_for_delta(active_item.as_ref(), "ReasoningSummaryPartAdded")
                {
                    let event =
                        EventMsg::AgentReasoningSectionBreak(AgentReasoningSectionBreakEvent {
                            item_id: active.id(),
                            summary_index,
                        });
                    sess.send_event(&turn_context, event).await;
                }
            }
            ResponseEvent::ReasoningSummaryDone {
                item_id,
                text,
                summary_index,
            } => {
                if !uses_sequential_cutoff_reasoning_summaries {
                    continue;
                }
                let Some(ActiveItem::Streaming(active)) = &active_item else {
                    continue;
                };
                if active.id() != item_id {
                    continue;
                }
                if summary_index > 0 {
                    sess.send_event(
                        &turn_context,
                        EventMsg::AgentReasoningSectionBreak(AgentReasoningSectionBreakEvent {
                            item_id: item_id.clone(),
                            summary_index,
                        }),
                    )
                    .await;
                }
                let event = ReasoningContentDeltaEvent {
                    thread_id: sess.thread_id.to_string(),
                    turn_id: turn_context.sub_id.clone(),
                    item_id,
                    delta: text,
                    summary_index,
                };
                sess.send_event(&turn_context, EventMsg::ReasoningContentDelta(event))
                    .await;
            }
            ResponseEvent::ReasoningContentDelta {
                delta,
                content_index,
            } => {
                if let Some(active) =
                    streaming_item_for_delta(active_item.as_ref(), "ReasoningRawContentDelta")
                {
                    let event = ReasoningRawContentDeltaEvent {
                        thread_id: sess.thread_id.to_string(),
                        turn_id: turn_context.sub_id.clone(),
                        item_id: active.id(),
                        delta,
                        content_index,
                    };
                    sess.send_event(&turn_context, EventMsg::ReasoningRawContentDelta(event))
                        .await;
                }
            }
        }
    };
    if interrupt_at_boundary {
        SamplingInterrupt::unregister(&sess, &turn_context).await;
    }
    if tool_cancellation.is_cancelled() && !response_completed && can_interrupt {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        if let Some(interrupt) = stream.interrupt.take() {
            let _ = interrupt.send(codex_api::ResponseInterrupt::Cancel { deadline });
        }
    }
    drop(stream);
    drop(sampling_span);
    drop(sampling_timing_guard);
    flush_assistant_text_segments_all(
        &sess,
        &turn_context,
        plan_mode_state.as_mut(),
        &mut assistant_message_stream_parsers,
    )
    .await;
    if let Some(state) = plan_mode_state {
        *unfinished_plan_id = state.plan_item_state.unfinished_id();
    }

    if !in_flight.is_empty() || !completed_tools.is_empty() {
        let _tool_blocking_timing_guard = turn_context
            .turn_timing_state
            .begin_tool_blocking(tool_runtime.batch_timing());
        let _tool_blocking_span = trace_span!(
            "codex.tool_blocking",
            codex.turn.phase = "tool_blocking",
            conversation.id = %sess.thread_id,
            turn.id = %turn_context.sub_id,
        );
        let mut outputs = futures::stream::iter(completed_tools).chain(in_flight);
        drain_in_flight(
            &mut outputs,
            Arc::clone(&sess),
            &step_context,
            tool_cancellation,
        )
        .await;
    }

    if should_emit_token_count {
        // A tool call such as request_user_input can intentionally pause the turn. Emit token
        // counts only after pending tools resolve so clients do not see progress events while the
        // turn is waiting on the user. This also needs to happen before returning cancellation so
        // token usage already recorded from the completed response is still persisted.
        sess.send_token_count_event(&turn_context).await;
    }

    if cancellation_token.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }

    response_work.finish(&sess.services.budget_policy)?;
    let mut output = outcome?;
    if let Some(stop) = &step_context.worker_self_stop {
        output.worker_self_stop =
            stop.requested.get().is_some() && stop.send_failed.get().is_none();
    }
    Ok(output)
}

pub(crate) fn get_last_assistant_message_from_turn<'a>(
    responses: impl DoubleEndedIterator<Item = &'a ResponseItem>,
) -> Option<String> {
    for item in responses.rev() {
        if let Some(message) = last_assistant_message_from_item(item, /*plan_mode*/ false) {
            return Some(message);
        }
    }
    None
}

#[cfg(test)]
#[path = "turn_tests.rs"]
mod tests;
