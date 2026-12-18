use codex_login::AuthOwner;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::compact_retained_tool_outputs::is_retained_tool_output;
use crate::session::FileAudioDurations;

use crate::Prompt;
use crate::client::ModelClientSession;
use crate::client::ResponsesHttpExecutor;
use crate::client::ResponsesTurnState;
use crate::client::SamplingOptions;
use crate::client_common::ResponseEvent;
use crate::client_common::SamplingEvent;
use crate::client_common::SamplingStream;
use crate::client_common::SamplingUsage;
use crate::compact::CompactedHistoryMetadata;
use crate::compact::CompactionAnalyticsAttempt;
use crate::compact::CompactionAnalyticsDetails;
use crate::compact::compaction_status_from_result;
use crate::compact_model_fallback::record_model_fallback;
use crate::compact_model_fallback::should_retry_with_current_model;
use crate::compact_pending_input::MAX_RETAINED_AGENT_MESSAGE_TOKENS;
use crate::compact_pending_input::is_retained_pending_mail;
use crate::compact_remote_history::newest_history_item_groups;
use crate::context::world_state::ActiveInputContext;
use crate::context::world_state::WorldState;
use crate::context_manager::estimate_item_token_count;
use crate::context_manager::estimate_item_token_count_with_audio;
use crate::hook_runtime::PostCompactHookOutcome;
use crate::hook_runtime::PreCompactHookOutcome;
use crate::hook_runtime::run_post_compact_hooks;
use crate::hook_runtime::run_pre_compact_hooks;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::responses_metadata::CompactionTurnMetadata;
use crate::responses_retry::ResponsesStreamRequest;
use crate::responses_retry::ResponsesStreamRetryState;
use crate::responses_retry::handle_response_stream_error;
use crate::responses_retry::terminal_error_event;
use crate::session::RequestEffortUsage;
use crate::session::SamplingInterrupt;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use codex_analytics::CompactionImplementation;
use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_analytics::CompactionTrigger;
use codex_async_utils::OrCancelExt;
use codex_context_fragments::set_annotated_content;
use codex_context_fragments::to_annotated_content;
use codex_features::Feature;
use codex_features::Features;
use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::ContextCompactionItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::AudioReference;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
#[cfg(test)]
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TruncationPolicy;
use codex_rollout_trace::InferenceTraceContext;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_output_truncation::truncate_text;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

#[path = "compact_remote_v2_attempt.rs"]
mod attempt;
pub(crate) use attempt::BackgroundCompactionCandidate;
use attempt::RemoteCompactV2Attempt;
use attempt::RemoteCompactV2AttemptInput;
pub(crate) use attempt::capture_background_input;
pub(crate) use attempt::run_background_compaction;
use attempt::run_remote_compact_v2_attempt;

#[path = "compact_remote_v2_installation.rs"]
mod installation;
use installation::run_compaction;

#[path = "compact_remote_v2_media.rs"]
mod media;
pub(crate) use media::media_range;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RetainedImageBudget {
    Disabled,
    Enabled,
}

pub(crate) const RETAINED_MESSAGE_TOKEN_BUDGET: usize = 64_000;

#[derive(Clone, Copy)]
enum CompactionRequestKind<'a> {
    Foreground(&'a CancellationToken),
    Background {
        cancellation: &'a CancellationToken,
        model: &'a str,
    },
}

enum CompactionRequestTransport<'a> {
    Foreground(&'a mut ModelClientSession, CompactionPhase),
    Background(Option<String>, Option<AuthOwner>),
}

/// The caller decides whether a declined prepared result needs a foreground request.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompactionFallback {
    Foreground,
    /// Reserve the incoming text when checking the installed history.
    BeforeInput(i64),
    Skip,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_inline_remote_auto_compact_task(
    sess: Arc<Session>,
    step_context: Arc<StepContext>,
    replacement_step_context: Arc<StepContext>,
    client_session: &mut ModelClientSession,
    world_state: Arc<WorldState>,
    reason: CompactionReason,
    phase: CompactionPhase,
    candidate: Option<Box<BackgroundCompactionCandidate>>,
    fallback: CompactionFallback,
) -> CodexResult<bool> {
    let compaction_metadata = CompactionTurnMetadata::new(
        CompactionTrigger::Auto,
        reason,
        CompactionImplementation::ResponsesCompactionV2,
        phase,
    );
    run_remote_compact_task_inner(
        &sess,
        &step_context,
        &replacement_step_context,
        Some(client_session),
        world_state,
        compaction_metadata,
        candidate,
        fallback,
    )
    .await
}

pub(crate) async fn run_remote_compact_task(
    sess: Arc<Session>,
    step_context: Arc<StepContext>,
    world_state: Arc<WorldState>,
) -> CodexResult<()> {
    let compaction_metadata = CompactionTurnMetadata::new(
        CompactionTrigger::Manual,
        CompactionReason::UserRequested,
        CompactionImplementation::ResponsesCompactionV2,
        CompactionPhase::StandaloneTurn,
    );
    run_remote_compact_task_inner(
        &sess,
        &step_context,
        &step_context,
        /*client_session*/ None,
        world_state,
        compaction_metadata,
        /*candidate*/ None,
        CompactionFallback::Foreground,
    )
    .await
    .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
async fn run_remote_compact_task_inner(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    replacement_step_context: &Arc<StepContext>,
    client_session: Option<&mut ModelClientSession>,
    world_state: Arc<WorldState>,
    compaction_metadata: CompactionTurnMetadata,
    candidate: Option<Box<BackgroundCompactionCandidate>>,
    fallback: CompactionFallback,
) -> CodexResult<bool> {
    let turn_context = &step_context.turn;
    let trigger = compaction_metadata.trigger();
    let reason = compaction_metadata.reason();
    let implementation = compaction_metadata.implementation();
    let phase = compaction_metadata.phase();
    let mut analytics_details = CompactionAnalyticsDetails {
        active_context_tokens_before: Some(sess.get_total_token_usage().await),
        ..Default::default()
    };
    let attempt = CompactionAnalyticsAttempt::begin(
        sess.as_ref(),
        turn_context.as_ref(),
        trigger,
        reason,
        implementation,
        phase,
    )
    .await;
    let pre_compact_outcome = run_pre_compact_hooks(sess, turn_context, trigger).await;
    match pre_compact_outcome {
        PreCompactHookOutcome::Continue => {}
        PreCompactHookOutcome::Stopped => {
            let error = CodexErr::TurnAborted;
            attempt
                .track(
                    sess.as_ref(),
                    codex_analytics::CompactionStatus::Interrupted,
                    Some(&error),
                    analytics_details,
                )
                .await;
            return Err(error);
        }
    }
    let started_item = if candidate.is_none() && !sess.defer_compaction_start(turn_context, phase) {
        let item = TurnItem::ContextCompaction(ContextCompactionItem::new());
        sess.emit_turn_item_started(turn_context, &item).await;
        Some(item)
    } else {
        None
    };
    // Box the combined request/install future to keep it off the turn stack.
    let result = Box::pin(run_compaction(
        sess,
        step_context,
        replacement_step_context,
        client_session,
        &world_state,
        compaction_metadata,
        &mut analytics_details,
        started_item.as_ref(),
        candidate.map(|candidate| *candidate),
        fallback,
    ))
    .await;
    // Keep the registration through installation, not just through receiving the summary.
    let interrupted = SamplingInterrupt::enabled(turn_context)
        && SamplingInterrupt::unregister(sess, turn_context).await;
    if matches!(result, Ok(false)) && !interrupted {
        if let Some(item) = started_item {
            sess.emit_turn_item_completed(turn_context, item).await;
        }
        return Ok(false);
    }
    let status = compaction_status_from_result(&result);
    let codex_error = result.as_ref().err();
    if result.is_ok() && !interrupted {
        let post_compact_outcome = run_post_compact_hooks(sess, turn_context, trigger).await;
        if let PostCompactHookOutcome::Stopped = post_compact_outcome {
            attempt
                .track(sess.as_ref(), status, codex_error, analytics_details)
                .await;
            return Err(CodexErr::TurnAborted);
        }
    }
    attempt
        .track(sess.as_ref(), status, codex_error, analytics_details)
        .await;
    let result = if interrupted {
        Err(CodexErr::TurnAborted)
    } else {
        result
    };
    let result = sess.finish_compaction(turn_context, phase, result);
    match result {
        Ok(installed) => Ok(installed),
        Err(err)
            if crate::tasks::ends_turn_as_interrupted(&err)
                || matches!(phase, CompactionPhase::PostTurn) =>
        {
            Err(err)
        }
        Err(err) => {
            sess.track_turn_codex_error(turn_context, &err);
            // Pre-turn failures are reported by run_turn after preserving the incoming prompt.
            if !matches!(phase, CompactionPhase::PreTurn) {
                let event = EventMsg::Error(terminal_error_event(
                    &err,
                    Some("Error running remote compact task".to_string()),
                ));
                sess.send_event(turn_context, event).await;
            }
            Err(err)
        }
    }
}

struct RemoteCompactionV2Output {
    compaction_output: ResponseItem,
    response_id: String,
    token_usage: Option<TokenUsage>,
}

async fn run_remote_compaction_request_v2(
    request: &mut crate::hook_runtime::sampling::SamplingRequest,
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    prompt: &Arc<Prompt>,
    responses_metadata: &CodexResponsesMetadata,
    transport: &mut CompactionRequestTransport<'_>,
    submitted_audio: Option<&crate::context_manager::rejected_audio::SubmittedFileAudio>,
) -> CodexResult<RemoteCompactionV2Output> {
    let turn_context = &step_context.turn;
    let (client_session, phase) = match transport {
        CompactionRequestTransport::Background(turn_state, auth_owner) => {
            let settings = &step_context.settings;
            let cancellation = crate::session::async_compaction::shutdown_cancellation(sess).await;
            let effort = sess
                .reasoning_effort_for_request(settings, RequestEffortUsage::Compaction)
                .await;
            let trace = InferenceTraceContext::disabled();
            // Replay the routing token without letting this request change foreground routing.
            let mut turn_state = ResponsesTurnState::new(auth_owner.clone(), turn_state.clone());
            let http_executor = ResponsesHttpExecutor::new(&sess.services.model_client);
            let send = http_executor.stream_responses_http(
                &mut turn_state,
                auth_owner.clone(),
                /*event_sender*/ None,
                prompt,
                &settings.model_info,
                &step_context.session_telemetry,
                SamplingOptions {
                    reasoning_effort: effort,
                    reasoning_summary: settings.reasoning_summary,
                    service_tier: settings.service_tier.clone(),
                },
                responses_metadata,
                &trace,
            );
            let stream = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(CodexErr::TurnAborted),
                stream = request.open(sess, step_context, &settings.model_info.slug, &cancellation, send) => stream?,
            };
            return collect_compaction_output(
                sess,
                turn_context,
                stream,
                CompactionRequestKind::Background {
                    cancellation: &cancellation,
                    model: &settings.model_info.slug,
                },
            )
            .await;
        }
        CompactionRequestTransport::Foreground(client_session, phase) => (client_session, *phase),
    };
    let settings = &turn_context.initial_settings;
    let mut retry_state = ResponsesStreamRetryState::default();
    let cancellation = &step_context.turn_cancellation;
    let interrupt_request = cancellation.child_token();
    let interrupt_at_boundary = SamplingInterrupt::enabled(turn_context);
    loop {
        let trace = InferenceTraceContext::disabled();
        let send = client_session.open_model_response(
            prompt,
            &settings.model_info,
            &turn_context.session_telemetry,
            SamplingOptions {
                reasoning_effort: sess
                    .reasoning_effort_for_request(settings, RequestEffortUsage::Compaction)
                    .await,
                reasoning_summary: settings.reasoning_summary,
                service_tier: step_context.settings.service_tier.clone(),
            },
            responses_metadata,
            &trace,
        );
        let result = match request
            .open(
                sess,
                step_context,
                &settings.model_info.slug,
                cancellation,
                async {
                    if interrupt_at_boundary {
                        SamplingInterrupt::register(sess, turn_context, &interrupt_request).await?;
                    }
                    send.await
                },
            )
            .or_cancel(cancellation)
            .await?
        {
            Ok(stream) => {
                collect_compaction_output(
                    sess,
                    turn_context,
                    stream,
                    CompactionRequestKind::Foreground(cancellation),
                )
                .await
            }
            Err(err) => Err(err),
        };
        if result.is_err()
            && interrupt_at_boundary
            && SamplingInterrupt::unregister(sess, turn_context).await
        {
            return Err(CodexErr::TurnAborted);
        }
        match result {
            Ok(compaction_output) => return Ok(compaction_output),
            Err(err)
                if submitted_audio.is_some_and(|audio| audio.matches_rejection(err.details())) =>
            {
                return Err(err);
            }
            Err(err) => {
                handle_response_stream_error(
                    &mut retry_state,
                    err,
                    client_session,
                    sess,
                    step_context,
                    ResponsesStreamRequest::RemoteCompactionV2(phase),
                )
                .or_cancel(cancellation)
                .await??;
            }
        }
    }
}

async fn collect_compaction_output(
    sess: &Session,
    turn_context: &TurnContext,
    mut stream: SamplingStream,
    request_kind: CompactionRequestKind<'_>,
) -> CodexResult<RemoteCompactionV2Output> {
    let mut output_item_count = 0usize;
    let mut compaction_count = 0usize;
    let mut compaction_output = None;
    let mut completed_response_id = None;
    let mut completed_token_usage = None;
    loop {
        let event = match request_kind {
            CompactionRequestKind::Foreground(cancellation) => {
                stream.next_for_turn(cancellation).await
            }
            CompactionRequestKind::Background { cancellation, .. } => tokio::select! {
                biased;
                // Charge completed usage even when cancellation arrives at the same time.
                event = stream.next() => event,
                _ = cancellation.cancelled() => return Err(CodexErr::TurnAborted),
            },
        };
        let Some(SamplingEvent { event, hook_output }) = event else {
            break;
        };
        let event = match event {
            Ok(event) => event,
            Err(err) => {
                if let CodexErrorDetails::ResponseIncomplete(incomplete) = err.details() {
                    match request_kind {
                        CompactionRequestKind::Background { model, .. } => {
                            if let (Some(id), Some(tokens)) =
                                (&incomplete.response_id, &incomplete.token_usage)
                            {
                                sess.forward_guardian_usage(
                                    turn_context,
                                    model,
                                    id,
                                    tokens,
                                    /*incomplete_error*/ true,
                                )
                                .await;
                            }
                            // Match completed background requests without replacing the terminal error.
                            let usage = SamplingUsage {
                                provider: incomplete.token_usage.clone(),
                                charge: hook_output,
                            };
                            let _ = sess
                                .record_rollout_budget_usage(&turn_context.sub_id, &usage)
                                .await;
                        }
                        CompactionRequestKind::Foreground(_) => {
                            sess.record_incomplete_response_usage(
                                turn_context,
                                /*sampling_settings*/ None,
                                incomplete,
                                hook_output,
                            )
                            .await;
                            sess.send_token_count_event(turn_context).await;
                        }
                    }
                }
                return Err(err);
            }
        };
        match event {
            ResponseEvent::OutputItemDone(item) => {
                output_item_count += 1;
                if let ResponseItem::Compaction { .. } = item {
                    compaction_count += 1;
                    if compaction_output.is_none() {
                        compaction_output = Some(item);
                    }
                }
            }
            ResponseEvent::Completed {
                response_id,
                token_usage,
                usage_metadata,
                ..
            } => {
                let usage = SamplingUsage {
                    provider: token_usage,
                    charge: hook_output,
                };
                match request_kind {
                    CompactionRequestKind::Foreground(_) => {
                        sess.record_observed_response_completed(
                            turn_context,
                            /*sampling_settings*/ None,
                            &response_id,
                            usage.provider.as_ref(),
                            usage_metadata.as_ref(),
                        )
                        .await;
                    }
                    CompactionRequestKind::Background { model, .. } => {
                        // Count the request even if its summary is never installed.
                        if let Some(tokens) = &usage.provider {
                            sess.forward_guardian_usage(
                                turn_context,
                                model,
                                &response_id,
                                tokens,
                                /*incomplete_error*/ false,
                            )
                            .await;
                        }
                    }
                }
                // Both callers consumed this response. Whether it contains an
                // installable summary is a separate decision below.
                sess.record_rollout_budget_usage(&turn_context.sub_id, &usage)
                    .await?;
                completed_response_id = Some(response_id);
                completed_token_usage = usage.provider;
                break;
            }
            _ => {}
        }
    }

    let Some(response_id) = completed_response_id else {
        return Err(CodexErr::Stream(
            "remote compaction v2 stream closed before response.completed".to_string(),
        ));
    };

    if compaction_count != 1 {
        return Err(CodexErr::Fatal(format!(
            "remote compaction v2 expected exactly one compaction output item, got {compaction_count} from {output_item_count} output items"
        )));
    }

    let Some(compaction_output) = compaction_output else {
        unreachable!("compaction output must exist when count is exactly one");
    };
    Ok(RemoteCompactionV2Output {
        compaction_output,
        response_id,
        token_usage: completed_token_usage,
    })
}

fn build_v2_compacted_history(
    active: &ActiveInputContext<'_>,
    (prompt_input, prompt_input_metadata): (Vec<ResponseItem>, Vec<Option<CodexHarnessMetadata>>),
    compaction_output: ResponseItem,
    quote_guardian_replies: bool,
    features: &Features,
    image_budget: RetainedImageBudget,
    audio_durations: &FileAudioDurations,
) -> (Vec<ResponseItemEnvelope>, usize) {
    debug_assert_eq!(prompt_input.len(), prompt_input_metadata.len());
    let prompt_input = prompt_input
        .into_iter()
        .zip(prompt_input_metadata)
        .map(|(item, metadata)| ResponseItemEnvelope { item, metadata })
        .collect::<Vec<_>>();
    let no_file_error_sources =
        crate::context_manager::rejected_audio::checkpoint_input_has_no_file_error_sources(
            &prompt_input,
        );
    let pending_sequence = crate::compact_pending_input::pending_mail_sequence(&prompt_input);
    let mut selected = select_retained_items(
        &prompt_input,
        |item| {
            is_retained_for_remote_compaction_v2(item, features, quote_guardian_replies)
                || pending_sequence.is_some_and(|first| is_retained_pending_mail(item, first))
        },
        ResponseItemEnvelope::is_always_retained,
        RETAINED_MESSAGE_TOKEN_BUDGET,
        image_budget,
        audio_durations,
    );
    active.retain(&prompt_input, &mut selected);
    let retained = selected.into_values().collect::<Vec<_>>();
    let retained_image_count = retained
        .iter()
        .map(|envelope| retained_input_image_count(&envelope.item))
        .sum::<usize>();
    let mut checkpoint = ResponseItemEnvelope::new(compaction_output);
    if no_file_error_sources {
        checkpoint
            .metadata
            .get_or_insert_default()
            .compaction_without_file_error_sources = true;
    }
    let retained =
        crate::compact_pending_input::insert_summary(retained, checkpoint, pending_sequence);
    (retained, retained_image_count)
}

/// Select pins for the destination, plus configured client items on a window reset.
pub(crate) fn retained_client_items(
    items: &[ResponseItemEnvelope],
    audio_durations: &FileAudioDurations,
    is_pinned: fn(&ResponseItemEnvelope) -> bool,
    window_features: Option<&Features>,
) -> BTreeMap<usize, ResponseItemEnvelope> {
    select_retained_items(
        items,
        |item| {
            is_pinned(item)
                || window_features.is_some_and(|features| should_retain_client_item(item, features))
        },
        is_pinned,
        RETAINED_MESSAGE_TOKEN_BUDGET,
        RetainedImageBudget::Disabled,
        audio_durations,
    )
}

pub(crate) fn is_client_authored_developer_message(item: &ResponseItemEnvelope) -> bool {
    item.metadata
        .as_ref()
        .is_some_and(|metadata| metadata.client_authored)
        && matches!(&item.item, ResponseItem::Message { role, .. } if role == "developer")
}

pub(crate) fn should_retain_client_item(item: &ResponseItemEnvelope, features: &Features) -> bool {
    if let Some(retain) = item.metadata.as_ref().and_then(|m| m.retain_across_windows) {
        return retain;
    }
    (features.enabled(Feature::RetainClientDeveloperMessages)
        && is_client_authored_developer_message(item))
        || (features.enabled(Feature::RetainClientToolOutputs) && is_retained_tool_output(item))
}

fn is_retained_for_remote_compaction_v2(
    envelope: &ResponseItemEnvelope,
    features: &Features,
    quote_guardian_replies: bool,
) -> bool {
    if should_retain_client_item(envelope, features) {
        return true;
    }
    let item = &envelope.item;
    if let ResponseItem::AgentMessage {
        author,
        recipient,
        content,
        ..
    } = item
    {
        let is_descendant_progress = author
            .strip_prefix(recipient)
            .is_some_and(|suffix| suffix.starts_with('/'))
            && matches!(
                content.first(),
                Some(AgentMessageInputContent::InputText { text })
                    if text.starts_with("Message Type: MESSAGE\n")
                        || text.starts_with("Message Type: CHANNEL_POST\n")
            );
        let is_completion = matches!(
            content.first(),
            Some(AgentMessageInputContent::InputText { text })
                if text.starts_with("Message Type: FINAL_ANSWER\n")
        );
        // Guardian's copy is transcript evidence. Retain it whole within both
        // the per-message cap and the shared window budget.
        let quoted_reply = quote_guardian_replies
            && codex_guardian_context::is_encrypted_subagent_reply(author, recipient, content);
        return (quoted_reply || (!is_descendant_progress && !is_completion))
            && estimate_item_token_count(item) <= MAX_RETAINED_AGENT_MESSAGE_TOKENS;
    }

    let ResponseItem::Message { role, .. } = item else {
        return false;
    };

    match role.as_str() {
        "user" => matches!(
            crate::event_mapping::parse_turn_item(item),
            Some(TurnItem::UserMessage(_) | TurnItem::HookPrompt(_))
        ),
        _ => false,
    }
}

fn retained_input_image_count(item: &ResponseItem) -> usize {
    if let ResponseItem::FunctionCallOutput { output, .. } = item
        && let FunctionCallOutputBody::ContentItems(content) = &output.body
    {
        return content
            .iter()
            .filter(|item| matches!(item, FunctionCallOutputContentItem::InputImage { .. }))
            .count();
    }
    let ResponseItem::Message { content, .. } = item else {
        return 0;
    };

    content
        .iter()
        .filter(|item| matches!(item, ContentItem::InputImage { .. }))
        .count()
}

pub(crate) fn truncate_retained_messages_for_remote_compaction(
    active: &ActiveInputContext<'_>,
    items: Vec<ResponseItemEnvelope>,
    max_tokens: usize,
    audio_durations: &FileAudioDurations,
) -> Vec<ResponseItemEnvelope> {
    truncate_retained_messages(
        active,
        items,
        max_tokens,
        RetainedImageBudget::Disabled,
        audio_durations,
    )
}

fn truncate_retained_messages(
    active: &ActiveInputContext<'_>,
    items: Vec<ResponseItemEnvelope>,
    max_tokens: usize,
    image_budget: RetainedImageBudget,
    audio_durations: &FileAudioDurations,
) -> Vec<ResponseItemEnvelope> {
    let mut selected = select_retained_items(
        &items,
        |item| !active.contains(item),
        ResponseItemEnvelope::is_always_retained,
        max_tokens,
        image_budget,
        audio_durations,
    );
    active.retain(&items, &mut selected);
    selected.into_values().collect()
}

/// Keep explicit pins whole, spend the carryover budget newest first, and restore source order.
fn select_retained_items(
    items: &[ResponseItemEnvelope],
    should_retain: impl Fn(&ResponseItemEnvelope) -> bool,
    is_pinned: fn(&ResponseItemEnvelope) -> bool,
    max_tokens: usize,
    image_budget: RetainedImageBudget,
    audio_durations: &FileAudioDurations,
) -> BTreeMap<usize, ResponseItemEnvelope> {
    let mut remaining = max_tokens;
    let mut selected = BTreeMap::new();
    for group in newest_history_item_groups(items, is_pinned) {
        if is_pinned(group.source)
            && group.source.has_explicit_retention_pin()
            && should_retain(group.source)
        {
            group.keep(&mut selected, group.source.clone());
        }
    }
    for group in newest_history_item_groups(items, is_pinned) {
        if remaining == 0 {
            break;
        }
        if selected.contains_key(&group.source_position) || !should_retain(group.source) {
            continue;
        }

        let charge_full_item =
            is_pinned(group.source) || is_client_authored_developer_message(group.source);
        let image_budget = if charge_full_item {
            RetainedImageBudget::Disabled
        } else {
            image_budget
        };
        let has_budgeted_image = image_budget == RetainedImageBudget::Enabled
            && retained_input_image_count(&group.source.item) > 0;
        let has_file_audio = matches!(&group.source.item, ResponseItem::Message { content, .. }
        if content.iter().any(|part| matches!(part, ContentItem::InputAudio {
            audio: AudioReference::File { .. }
        })));
        // Charged media is truncated newest-first as a message boundary. Each
        // modality still defines its own grouping and token cost in `media`.
        let requires_media_boundary_truncation = has_budgeted_image || has_file_audio;
        let notice_tokens = group.attached_notice.map_or(0, |notice| {
            retained_message_token_count(
                &notice.item,
                RetainedImageBudget::Disabled,
                audio_durations,
            )
            .max(1)
        });
        // Feature-retained client items pay for their media.
        let content_tokens =
            retained_message_token_count(&group.source.item, image_budget, audio_durations);
        let source_tokens = if charge_full_item {
            usize::try_from(estimate_item_token_count_with_audio(
                &group.source.item,
                audio_durations,
            ))
            .unwrap_or(usize::MAX)
        } else {
            content_tokens.max(1)
        };
        let token_count = if group.tool_call.is_some() {
            usize::try_from(group.estimated_token_count(audio_durations)).unwrap_or(usize::MAX)
        } else {
            source_tokens.saturating_add(notice_tokens)
        };
        let source = if token_count <= remaining {
            remaining = remaining.saturating_sub(token_count);
            group.source.clone()
        } else if is_retained_tool_output(group.source)
            || (is_pinned(group.source)
                && !matches!(group.source.item, ResponseItem::Message { .. }))
        {
            // Structured items such as tool results must stay whole.
            break;
        } else if remaining > notice_tokens {
            let available_tokens = remaining - notice_tokens;
            let content_budget = if charge_full_item {
                available_tokens.saturating_sub(source_tokens.saturating_sub(content_tokens))
            } else {
                available_tokens
            };
            if requires_media_boundary_truncation {
                // Oversized media can leave no boundary content. Do not backfill
                // the remaining budget with older messages in that case.
                remaining = 0;
            }
            let truncated_item = if requires_media_boundary_truncation {
                media::truncate_message_to_token_budget(
                    group.source.clone(),
                    content_budget,
                    image_budget,
                    audio_durations,
                )
            } else {
                truncate_message_text_to_token_budget(group.source.clone(), content_budget)
            };
            let Some(mut truncated_item) = truncated_item else {
                continue;
            };
            if charge_full_item {
                let item_tokens = usize::try_from(estimate_item_token_count_with_audio(
                    &truncated_item.item,
                    audio_durations,
                ))
                .unwrap_or(usize::MAX);
                if item_tokens > available_tokens {
                    let adjusted_budget = content_budget
                        .saturating_sub(item_tokens - available_tokens)
                        .saturating_sub(1);
                    let adjusted = if requires_media_boundary_truncation {
                        media::truncate_message_to_token_budget(
                            truncated_item,
                            adjusted_budget,
                            image_budget,
                            audio_durations,
                        )
                    } else {
                        truncate_message_text_to_token_budget(truncated_item, adjusted_budget)
                    };
                    let Some(adjusted) = adjusted else {
                        continue;
                    };
                    if usize::try_from(estimate_item_token_count_with_audio(
                        &adjusted.item,
                        audio_durations,
                    ))
                    .unwrap_or(usize::MAX)
                        > available_tokens
                    {
                        continue;
                    }
                    truncated_item = adjusted;
                }
            }
            remaining = 0;
            truncated_item
        } else if requires_media_boundary_truncation {
            break;
        } else {
            continue;
        };
        group.keep(&mut selected, source);
    }
    selected
}

fn retained_message_token_count(
    item: &ResponseItem,
    image_budget: RetainedImageBudget,
    audio_durations: &FileAudioDurations,
) -> usize {
    let ResponseItem::Message { content, .. } = item else {
        return usize::try_from(estimate_item_token_count_with_audio(item, audio_durations))
            .unwrap_or(usize::MAX);
    };

    content
        .iter()
        .map(|part| media::content_item_token_count(part, image_budget, audio_durations))
        .fold(0, usize::saturating_add)
}

fn truncate_message_text_to_token_budget(
    mut envelope: ResponseItemEnvelope,
    max_tokens: usize,
) -> Option<ResponseItemEnvelope> {
    let content = to_annotated_content(&mut envelope.item)?;

    let mut remaining = max_tokens;
    let mut truncated_content = Vec::with_capacity(content.len());
    for mut content_item in content {
        match content_item.content_mut() {
            ContentItem::InputText { text } | ContentItem::OutputText { text, .. } => {
                if remaining == 0 {
                    continue;
                }

                let token_count = approx_token_count(text);
                if token_count <= remaining {
                    remaining = remaining.saturating_sub(token_count);
                } else {
                    *text = truncate_text(text, TruncationPolicy::Tokens(remaining));
                    remaining = 0;
                }
                if !text.is_empty() {
                    truncated_content.push(content_item);
                }
            }
            ContentItem::InputImage { .. } | ContentItem::InputAudio { .. } => {
                truncated_content.push(content_item);
            }
        }
    }

    if truncated_content.is_empty() {
        return None;
    }

    set_annotated_content(&mut envelope.item, truncated_content)?;
    if let Some(metadata) = &mut envelope.metadata {
        metadata.mark_retained_sources_incomplete();
    }
    Some(envelope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::host::AgentUsageAccounting;
    use crate::agent::host::AgentUsageReport;
    use crate::agent::host::UsageAccountingDecision;
    use codex_protocol::models::ContentItem;
    use codex_protocol::models::ContentItemKind;
    use codex_protocol::models::InternalChatMessageMetadataPassthrough;
    use codex_protocol::models::MessagePhase;
    use pretty_assertions::assert_eq;
    use std::sync::Mutex;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    struct UsageRecorder {
        reports: Mutex<Vec<AgentUsageReport>>,
        decision: UsageAccountingDecision,
    }

    impl crate::AgentTurnAdmission for UsageRecorder {
        fn admit_turn(
            &self,
            _: crate::AgentTurnAdmissionRequest,
        ) -> futures::future::BoxFuture<'_, CodexResult<crate::AgentExecutionGuard>> {
            Box::pin(async { Ok(crate::AgentExecutionGuard::new(())) })
        }
    }

    impl UsageRecorder {
        fn install(self: &Arc<Self>, session: &mut Arc<Session>) {
            let data = &session.services.thread_extension_data;
            data.insert(crate::AgentRuntimeOwnership::Host);
            data.insert(self.clone() as Arc<dyn crate::AgentTurnAdmission>);
            data.insert(self.clone() as Arc<dyn AgentUsageAccounting>);
            let runtime = crate::agent::host::AgentRuntimeServices::from_extensions(data)
                .expect("valid host providers");
            Arc::get_mut(session).expect("unique session").agent_runtime = runtime;
        }
    }

    impl AgentUsageAccounting for UsageRecorder {
        fn report_usage(
            &self,
            report: AgentUsageReport,
        ) -> futures::future::BoxFuture<'_, CodexResult<UsageAccountingDecision>> {
            self.reports.lock().unwrap().push(report);
            Box::pin(async { Ok(self.decision) })
        }
    }

    fn message(role: &str, text: &str, phase: Option<MessagePhase>) -> ResponseItem {
        ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: role.to_string(),
            content: vec![ContentItem::InputText {
                text: text.to_string(),
            }],
            phase,
            internal_chat_message_metadata_passthrough: None,
        }
    }

    fn build_without_metadata(
        input: Vec<ResponseItem>,
        output: ResponseItem,
    ) -> (Vec<ResponseItemEnvelope>, usize) {
        let metadata = vec![None; input.len()];
        build_v2_compacted_history(
            &Default::default(),
            (input, metadata),
            output,
            /*quote_guardian_replies*/ false,
            &Features::with_defaults(),
            RetainedImageBudget::Disabled,
            &FileAudioDurations::default(),
        )
    }

    fn annotated(items: Vec<ResponseItem>) -> Vec<ResponseItemEnvelope> {
        items.into_iter().map(ResponseItemEnvelope::new).collect()
    }

    fn raw(items: Vec<ResponseItemEnvelope>) -> Vec<ResponseItem> {
        items
            .into_iter()
            .map(ResponseItemEnvelope::into_item)
            .collect()
    }

    fn truncate_without_metadata(items: Vec<ResponseItem>, max_tokens: usize) -> Vec<ResponseItem> {
        raw(truncate_retained_messages_for_remote_compaction(
            &Default::default(),
            annotated(items),
            max_tokens,
            &FileAudioDurations::default(),
        ))
    }

    fn response_stream(events: Vec<impl Into<SamplingEvent>>) -> SamplingStream {
        let (tx_event, rx_event) = mpsc::channel(events.len().max(1));
        for event in events {
            tx_event
                .try_send(event.into())
                .expect("response stream test channel should have capacity");
        }
        drop(tx_event);
        SamplingStream {
            upstream_request_id: None,
            routing_affinity: None,
            rx_event,
            interrupt: None,
            consumer_dropped: CancellationToken::new(),
            settlement_started: Default::default(),
        }
    }

    #[test]
    fn active_context_stays_between_repeated_user_ids_and_before_pending_mail() {
        let identified = |role: &str, text: &str, suffix: &str| {
            let mut item = message(role, text, /*phase*/ None);
            item.set_id(Some(codex_protocol::ResponseItemId::with_suffix(
                "msg", suffix,
            )));
            item
        };
        let old = identified("user", "old question", "client");
        let new = identified("user", "new question", "client");
        let context = identified("developer", "full context", "context");
        let heartbeat = identified("developer", "heartbeat", "heartbeat");
        let mail = ResponseItem::AgentMessage {
            id: None,
            author: "/root/child".into(),
            recipient: "/root".into(),
            content: vec![AgentMessageInputContent::InputText {
                text: "Message Type: FINAL_ANSWER\nDone".into(),
            }],
            internal_chat_message_metadata_passthrough: None,
        };
        let checkpoint = ResponseItem::Compaction {
            id: None,
            encrypted_content: "checkpoint".into(),
            internal_chat_message_metadata_passthrough: None,
        };
        let mut input = vec![
            identified("developer", "superseded", "previous"),
            old.clone(),
            context.clone(),
            new.clone(),
            heartbeat.clone(),
            mail.clone(),
        ];
        let mut history = crate::context_manager::ContextManager::default();
        history.replace(input.clone());
        let snapshot = serde_json::json!({"additional_context": {
            "source": ["hash", context.id()],
            "heartbeat": ["hash", heartbeat.id()],
        }});
        history.set_world_state_baseline(snapshot.as_object().unwrap().into());
        let mut metadata: Vec<_> = history
            .annotated_items()
            .iter()
            .map(|item| item.metadata.clone())
            .collect();
        let sampled = metadata[4].as_ref().unwrap().history_sequence;
        metadata[5].as_mut().unwrap().sampled_through_sequence = sampled;
        input[2] = identified("developer", "shortened", "context");
        let (retained, _) = build_v2_compacted_history(
            &ActiveInputContext::from_history(&history),
            (input, metadata),
            checkpoint.clone(),
            /*quote_guardian_replies*/ false,
            &Features::with_defaults(),
            RetainedImageBudget::Disabled,
            &FileAudioDurations::default(),
        );
        assert_eq!(
            raw(retained),
            vec![old, context, new, heartbeat, checkpoint, mail]
        );
    }

    #[test]
    fn build_v2_compacted_history_filters_to_installed_retention_shape() {
        let hook = codex_protocol::items::build_hook_prompt_message(&[
            codex_protocol::items::HookPromptFragment::from_single_hook("hook", "hook-run"),
        ])
        .expect("hook prompt");
        let input = vec![
            message("developer", "dev", /*phase*/ None),
            message("system", "sys", /*phase*/ None),
            message("user", "user", /*phase*/ None),
            hook.clone(),
            message("assistant", "commentary", Some(MessagePhase::Commentary)),
            message("assistant", "final", Some(MessagePhase::FinalAnswer)),
            ResponseItem::FunctionCall {
                status: None,
                encrypted_content: None,
                id: None,
                name: "shell_command".to_string(),
                namespace: None,
                arguments: "{}".to_string(),
                call_id: "call_1".to_string(),
                encrypted_function_args: None,
                internal_chat_message_metadata_passthrough: None,
            },
            ResponseItem::Compaction {
                id: None,
                encrypted_content: "old".to_string(),
                internal_chat_message_metadata_passthrough: None,
            },
        ];
        let output = ResponseItem::Compaction {
            id: None,
            encrypted_content: "new".to_string(),
            internal_chat_message_metadata_passthrough: None,
        };

        let (history, _) = build_without_metadata(input, output.clone());

        assert_eq!(
            raw(history),
            vec![message("user", "user", /*phase*/ None), hook, output]
        );
    }

    #[test]
    fn build_v2_compacted_history_preserves_retained_metadata_sidecar() {
        let retained = message("user", "keep", /*phase*/ None);
        let generated_notice = message(
            "developer",
            "<image_resize_notice>generated</image_resize_notice>",
            /*phase*/ None,
        );
        let harness = message("developer", "drop", /*phase*/ None);
        let client = message(
            "developer",
            "<image_resize_notice>client</image_resize_notice>",
            /*phase*/ None,
        );
        let output = ResponseItem::Compaction {
            id: None,
            encrypted_content: "new".to_string(),
            internal_chat_message_metadata_passthrough: None,
        };

        for enabled in [false, true] {
            let mut features = Features::with_defaults();
            if enabled {
                features.enable(Feature::RetainClientDeveloperMessages);
            }
            let (history, _) = build_v2_compacted_history(
                &Default::default(),
                (
                    vec![
                        harness.clone(),
                        client.clone(),
                        retained.clone(),
                        generated_notice.clone(),
                    ],
                    vec![
                        None,
                        Some(CodexHarnessMetadata {
                            client_authored: true,
                            ..Default::default()
                        }),
                        Some(CodexHarnessMetadata::default()),
                        None,
                    ],
                ),
                output.clone(),
                /*quote_guardian_replies*/ false,
                &features,
                RetainedImageBudget::Disabled,
                &FileAudioDurations::default(),
            );
            let mut expected = vec![
                ResponseItemEnvelope {
                    item: retained.clone(),
                    metadata: Some(CodexHarnessMetadata::default()),
                },
                ResponseItemEnvelope::new(generated_notice.clone()),
                ResponseItemEnvelope {
                    item: output.clone(),
                    metadata: Some(CodexHarnessMetadata {
                        compaction_without_file_error_sources: true,
                        ..Default::default()
                    }),
                },
            ];
            if enabled {
                expected.insert(
                    0,
                    ResponseItemEnvelope {
                        item: client.clone(),
                        metadata: Some(CodexHarnessMetadata {
                            client_authored: true,
                            ..Default::default()
                        }),
                    },
                );
            }
            assert_eq!(history, expected);
        }
    }

    #[test]
    fn explicit_pins_survive_an_exhausted_budget_only_in_their_destination() {
        use codex_protocol::turn_input::InjectedResponseItem;
        use codex_protocol::turn_input::ItemRetention;

        let pin = |text, retention| {
            ResponseItemEnvelope::from(InjectedResponseItem {
                item: message("developer", text, /*phase*/ None),
                retention,
            })
        };
        let shared = pin("shared", ItemRetention::Always);
        let thread = pin("thread", ItemRetention::AlwaysInThread);
        let child = pin("child", ItemRetention::AlwaysInChildren);
        let mut configured = pin("feature-retained developer log", ItemRetention::Unspecified);
        configured
            .metadata
            .get_or_insert_default()
            .retain_across_windows = Some(true);
        let items = [shared.clone(), thread.clone(), child.clone(), configured];
        let in_child: fn(&ResponseItemEnvelope) -> bool =
            |item| item.child_retention() == Some(true);
        for (destination, expected) in [
            (in_child, [shared.clone(), child]),
            (ResponseItemEnvelope::is_always_retained, [shared, thread]),
        ] {
            let selected = select_retained_items(
                &items,
                destination,
                destination,
                /*max_tokens*/ 0,
                RetainedImageBudget::Disabled,
                &FileAudioDurations::default(),
            );
            assert_eq!(selected.into_values().collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn retained_history_truncation_preserves_metadata() {
        let item = ResponseItemEnvelope {
            item: message("user", "word ".repeat(200).as_str(), /*phase*/ None),
            metadata: Some(CodexHarnessMetadata::default()),
        };

        let truncated = truncate_retained_messages_for_remote_compaction(
            &Default::default(),
            vec![item],
            /*max_tokens*/ 4,
            &FileAudioDurations::default(),
        );

        assert_eq!(truncated.len(), 1);
        assert_eq!(truncated[0].metadata, Some(CodexHarnessMetadata::default()));
    }

    #[test]
    fn build_v2_compacted_history_discards_messages_before_truncating() {
        let old = message("user", "old", /*phase*/ None);
        let new = message("user", "new", /*phase*/ None);
        let huge_developer_message = "d".repeat((RETAINED_MESSAGE_TOKEN_BUDGET + 1) * 4);
        let huge_contextual_message = format!(
            "<environment_context>\n{}\n</environment_context>",
            "c".repeat((RETAINED_MESSAGE_TOKEN_BUDGET + 1) * 4)
        );
        let input = vec![
            old.clone(),
            message("developer", &huge_developer_message, /*phase*/ None),
            message("user", &huge_contextual_message, /*phase*/ None),
            new.clone(),
        ];
        let output = ResponseItem::Compaction {
            id: None,
            encrypted_content: "new".to_string(),
            internal_chat_message_metadata_passthrough: None,
        };

        let (history, _) = build_without_metadata(input, output.clone());

        assert_eq!(raw(history), vec![old, new, output]);
    }

    #[test]
    fn build_v2_compacted_history_counts_retained_input_images() {
        let input = vec![ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: vec![
                ContentItem::InputText {
                    text: "user".to_string(),
                },
                ContentItem::InputImage {
                    image: ImageReference::Inline {
                        image_url: Arc::from("data:image/png;base64,abc"),
                    },
                    detail: None,
                },
                ContentItem::InputImage {
                    image: ImageReference::Inline {
                        image_url: Arc::from("data:image/png;base64,def"),
                    },
                    detail: None,
                },
            ],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }];
        let output = ResponseItem::Compaction {
            id: None,
            encrypted_content: "new".to_string(),
            internal_chat_message_metadata_passthrough: None,
        };

        let (_, retained_image_count) = build_without_metadata(input, output);

        assert_eq!(retained_image_count, 2);
    }

    #[test]
    fn retained_history_truncation_keeps_newest_messages_first() {
        let middle = message("user", "middle1234", /*phase*/ None);
        let new = message("user", "new", /*phase*/ None);
        let retained = vec![
            message("user", "old-old", /*phase*/ None),
            middle,
            new.clone(),
        ];

        let truncated = truncate_without_metadata(retained, /*max_tokens*/ 3);

        assert_eq!(
            truncated,
            vec![
                ResponseItem::Message {
                    encrypted_content: None,
                    status: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "midd…1 tokens truncated…1234".to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: Some(
                        InternalChatMessageMetadataPassthrough {
                            content_item_kinds: Some(vec![ContentItemKind("unknown".to_string())]),
                            ..Default::default()
                        },
                    ),
                },
                new,
            ]
        );
    }

    #[test]
    fn retained_history_truncation_preserves_images_and_truncates_later_text_parts() {
        let item = ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: vec![
                ContentItem::InputText {
                    text: "abcdef".to_string(),
                },
                ContentItem::InputImage {
                    image: ImageReference::Inline {
                        image_url: Arc::from("data:image/png;base64,abc"),
                    },
                    detail: None,
                },
                ContentItem::OutputText {
                    annotations: None,
                    logprobs: None,
                    text: "uvwxyz".to_string(),
                },
                ContentItem::InputText {
                    text: "discarded after the text budget is exhausted".to_string(),
                },
                ContentItem::InputImage {
                    image: ImageReference::Inline {
                        image_url: Arc::from("data:image/png;base64,def"),
                    },
                    detail: None,
                },
            ],
            phase: None,
            internal_chat_message_metadata_passthrough: Some(
                InternalChatMessageMetadataPassthrough {
                    turn_id: Some("turn-1".to_string()),
                    content_item_kinds: Some(vec![
                        ContentItemKind("user.text".to_string()),
                        ContentItemKind("user.image".to_string()),
                        ContentItemKind("user.text".to_string()),
                        ContentItemKind("user.text".to_string()),
                        ContentItemKind("user.image".to_string()),
                    ]),
                    ..Default::default()
                },
            ),
        };

        let source = codex_history::RetainedSource {
            id: codex_history::RetainedSourceId {
                message_id: "original".to_owned(),
                turn_id: "parent".to_owned(),
                role: codex_history::RetainedSourceRole::User,
            },
            revision: codex_protocol::ResponseItemId::from_server("revision-1".to_owned()),
            complete: true,
        };
        let mut metadata = CodexHarnessMetadata {
            retained_source: Some(source.clone()),
            guardian_sources: vec![source],
            ..Default::default()
        };
        let truncated = truncate_message_text_to_token_budget(
            ResponseItemEnvelope {
                item,
                metadata: Some(metadata.clone()),
            },
            /*max_tokens*/ 3,
        )
        .unwrap();
        metadata.mark_retained_sources_incomplete();
        assert_eq!(truncated.metadata, Some(metadata));
        let truncated = vec![truncated.item];

        assert_eq!(
            truncated,
            vec![ResponseItem::Message {
                encrypted_content: None,
                status: None,
                id: None,
                role: "user".to_string(),
                content: vec![
                    ContentItem::InputText {
                        text: "abcdef".to_string(),
                    },
                    ContentItem::InputImage {
                        image: ImageReference::Inline {
                            image_url: Arc::from("data:image/png;base64,abc")
                        },
                        detail: None,
                    },
                    ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "uv…1 tokens truncated…yz".to_string(),
                    },
                    ContentItem::InputImage {
                        image: ImageReference::Inline {
                            image_url: Arc::from("data:image/png;base64,def")
                        },
                        detail: None,
                    },
                ],
                phase: None,
                internal_chat_message_metadata_passthrough: Some(
                    InternalChatMessageMetadataPassthrough {
                        turn_id: Some("turn-1".to_string()),
                        content_item_kinds: Some(vec![
                            ContentItemKind("user.text".to_string()),
                            ContentItemKind("user.image".to_string()),
                            ContentItemKind("user.text".to_string()),
                            ContentItemKind("user.image".to_string()),
                        ]),
                        ..Default::default()
                    },
                ),
            }]
        );
    }

    #[test]
    fn retained_history_truncation_charges_image_only_messages() {
        let image_only_message = ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputImage {
                image: ImageReference::Inline {
                    image_url: Arc::from("data:image/png;base64,abc"),
                },
                detail: None,
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        };
        let newest = message("user", "new", /*phase*/ None);
        let retained = vec![
            message("user", "old", /*phase*/ None),
            image_only_message.clone(),
            newest.clone(),
        ];

        let truncated = truncate_without_metadata(retained, /*max_tokens*/ 2);

        assert_eq!(truncated, vec![image_only_message, newest]);
    }

    #[test]
    fn retained_history_truncation_drops_image_only_messages_after_budget_is_spent() {
        let image_only_message = ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputImage {
                image: ImageReference::Inline {
                    image_url: Arc::from("data:image/png;base64,abc"),
                },
                detail: None,
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        };
        let newest = message("user", "new", /*phase*/ None);
        let retained = vec![image_only_message, newest.clone()];

        let truncated = truncate_without_metadata(retained, /*max_tokens*/ 1);

        assert_eq!(truncated, vec![newest]);
    }

    #[test_case::test_case(false; "completed without an installable summary")]
    #[test_case::test_case(true; "incomplete with reported tokens")]
    #[tokio::test]
    async fn background_compaction_forwards_guardian_usage(incomplete: bool) {
        let (mut parent, _) = crate::session::tests::make_session_and_context().await;
        let path = crate::session::tests::attach_thread_persistence(&mut parent).await;
        let parent = Arc::new(parent);
        let (reviewer, turn) = crate::session::tests::make_session_and_context().await;
        reviewer
            .services
            .thread_extension_data
            .insert(crate::guardian_review::GuardianParent(Arc::downgrade(
                &parent,
            )));
        turn.turn_metadata_state
            .set_parent_turn_id("owner-turn".into());

        let usage = TokenUsage {
            input_tokens: 30,
            output_tokens: 12,
            total_tokens: 42,
            ..Default::default()
        };
        let terminal = if incomplete {
            Err(CodexErr::new(CodexErrorDetails::ResponseIncomplete(
                Box::new(codex_protocol::error::ResponseIncompleteError {
                    partial_output: Vec::new(),
                    reason: "max_output_tokens".into(),
                    response_id: Some("compact".into()),
                    token_usage: Some(usage.clone()),
                }),
            )))
        } else {
            Ok(ResponseEvent::Completed {
                interrupted: false,
                response_id: "compact".into(),
                cyber_access_program: None,
                token_usage: Some(usage.clone()),
                usage_metadata: None,
                reasoning_removals: None,
                end_turn: Some(true),
                engine_timing: None,
            })
        };
        // Neither response produces a usable summary. Both consumed tokens.
        let result = collect_compaction_output(
            &reviewer,
            &turn,
            response_stream(vec![terminal]),
            CompactionRequestKind::Background {
                cancellation: &CancellationToken::new(),
                model: "background-reviewer",
            },
        )
        .await;
        assert!(result.is_err());
        let history = crate::session::tests::read_review_history(&parent, &path).await;
        let records = history
            .get_rollout_items()
            .iter()
            .filter_map(|item| match item.event_msg()? {
                EventMsg::RawResponseCompleted(event) => Some(event),
                _ => None,
            })
            .collect::<Vec<_>>();
        let [record] = records.as_slice() else {
            panic!("expected exactly one forwarded response, got {records:?}");
        };
        assert_eq!(record.response_id, "compact");
        assert_eq!(record.token_usage.as_ref(), Some(&usage));
        let owner = record.guardian.as_ref().expect("Guardian attribution");
        assert_eq!(owner.parent_turn_id, "owner-turn");
        assert_eq!(owner.model, "background-reviewer");
        assert_eq!(owner.incomplete_error, incomplete);
        assert_eq!(parent.token_usage_info().await, None);
        assert_eq!(reviewer.token_usage_info().await, None);
    }

    #[test_case::test_case(false; "turn interrupt discards queued incomplete usage")]
    #[test_case::test_case(true; "session shutdown preserves queued incomplete usage without foreground updates")]
    #[tokio::test]
    async fn collect_queued_incomplete_usage_on_cancellation(background: bool) {
        let usage = TokenUsage {
            input_tokens: 100,
            output_tokens: 20,
            total_tokens: 120,
            ..Default::default()
        };
        let stream = response_stream(vec![SamplingEvent {
            event: Err(CodexErr::new(CodexErrorDetails::ResponseIncomplete(
                Box::new(codex_protocol::error::ResponseIncompleteError {
                    partial_output: vec![],
                    reason: "max_output_tokens".to_string(),
                    response_id: Some("resp-background".to_string()),
                    token_usage: Some(usage.clone()),
                }),
            ))),
            hook_output: crate::client_common::SamplingCharge {
                hooks: codex_hooks::ModelRequestHookOutcome {
                    charge: codex_hooks::HookCharge::Units(3.0),
                    invalid_price: Some("negative sibling price".into()),
                },
                ..Default::default()
            },
        }]);
        let (mut sess, turn_context, rx) =
            crate::session::tests::make_session_and_context_with_rx().await;
        let accounting = Arc::new(UsageRecorder {
            reports: Mutex::new(Vec::new()),
            decision: UsageAccountingDecision::Exhausted,
        });
        accounting.install(&mut sess);
        let cancellation = CancellationToken::new();
        cancellation.cancel();

        let result = collect_compaction_output(
            &sess,
            &turn_context,
            stream,
            if background {
                CompactionRequestKind::Background {
                    cancellation: &cancellation,
                    model: &turn_context.model_info().slug,
                }
            } else {
                CompactionRequestKind::Foreground(&cancellation)
            },
        )
        .await;

        assert_eq!(sess.token_usage_info().await, None);
        assert!(rx.is_empty());
        if !background {
            assert!(
                matches!(result, Err(ref err) if matches!(err.details(), CodexErrorDetails::TurnAborted))
            );
            assert!(!sess.work_budget().is_exhausted());
            assert!(accounting.reports.lock().unwrap().is_empty());
            return;
        }
        assert!(matches!(result, Err(ref err)
            if matches!(err.details(), CodexErrorDetails::ResponseIncomplete(_))));
        assert!(sess.work_budget().is_exhausted());
        assert_eq!(
            *accounting.reports.lock().unwrap(),
            vec![AgentUsageReport {
                thread_id: sess.thread_id(),
                turn_id: turn_context.sub_id.clone(),
                usage: Some(usage),
                additional_budget_units: 3.0,
            }]
        );
    }

    #[test_case::test_case(false, false, false, None; "foreground bills a complete response even without a summary")]
    #[test_case::test_case(true, false, false, None; "background bills a complete response even without a summary")]
    #[test_case::test_case(false, true, false, None; "turn interrupt discards a queued complete response")]
    #[test_case::test_case(true, true, false, None; "session shutdown bills a queued complete response even without a summary")]
    #[test_case::test_case(false, false, true, None; "a malformed sibling is still reported when valid spending exhausts the account")]
    #[tokio::test]
    async fn collect_queued_complete_response(
        background: bool,
        interrupted: bool,
        bad_sibling: bool,
        host_total: Option<f64>,
    ) {
        let (mut sess, turn, _events) =
            crate::session::tests::make_session_and_context_with_rx().await;
        let accounting = Arc::new(UsageRecorder {
            reports: Mutex::new(Vec::new()),
            decision: if bad_sibling || host_total.is_some() {
                UsageAccountingDecision::Exhausted
            } else {
                UsageAccountingDecision::Continue
            },
        });
        accounting.install(&mut sess);
        let provider_usage = interrupted.then(|| TokenUsage {
            output_tokens: 42,
            ..Default::default()
        });
        let stream = response_stream(vec![SamplingEvent {
            event: Ok(ResponseEvent::Completed {
                interrupted: false,
                response_id: "resp-compact".into(),
                cyber_access_program: None,
                token_usage: provider_usage.clone(),
                usage_metadata: None,
                reasoning_removals: None,
                end_turn: Some(true),
                engine_timing: None,
            }),
            hook_output: crate::client_common::SamplingCharge {
                hooks: codex_hooks::ModelRequestHookOutcome {
                    charge: codex_hooks::HookCharge::Units(42.0),
                    invalid_price: bad_sibling.then(|| "negative sibling price".into()),
                },
                ..Default::default()
            },
        }]);
        let cancellation = CancellationToken::new();
        if interrupted {
            cancellation.cancel();
        }
        let kind = if background {
            CompactionRequestKind::Background {
                cancellation: &cancellation,
                model: &turn.model_info().slug,
            }
        } else {
            CompactionRequestKind::Foreground(&cancellation)
        };
        let result = collect_compaction_output(&sess, &turn, stream, kind).await;
        let error = result.err().expect("no installable summary");
        if interrupted && !background {
            assert!(matches!(error.details(), CodexErrorDetails::TurnAborted));
            assert!(accounting.reports.lock().unwrap().is_empty());
            return;
        }
        if bad_sibling {
            assert!(
                matches!(error.details(), CodexErrorDetails::UsageAccountingFailed(message) if message.contains("negative sibling price"))
            );
        } else {
            assert!(
                matches!(error.details(), CodexErrorDetails::Fatal(message) if message.contains("exactly one compaction output"))
            );
        }
        assert_eq!(
            *accounting.reports.lock().unwrap(),
            [AgentUsageReport {
                thread_id: sess.thread_id(),
                turn_id: turn.sub_id.clone(),
                usage: provider_usage,
                additional_budget_units: 42.0,
            }]
        );
    }

    #[tokio::test]
    async fn collect_compaction_output_accepts_additional_output_items() {
        let compaction = ResponseItem::Compaction {
            id: None,
            encrypted_content: "encrypted".to_string(),
            internal_chat_message_metadata_passthrough: None,
        };
        let stream = response_stream(vec![
            Ok(ResponseEvent::OutputItemDone(message(
                "assistant",
                "IGNORED_COMPACT_REPLY",
                Some(MessagePhase::FinalAnswer),
            ))),
            Ok(ResponseEvent::OutputItemDone(compaction.clone())),
            Ok(ResponseEvent::Completed {
                interrupted: false,
                response_id: "resp-compact".to_string(),
                cyber_access_program: None,
                token_usage: Some(TokenUsage {
                    input_tokens: 123_456,
                    cached_input_tokens: 7_890,
                    cache_write_input_tokens: 0,
                    output_tokens: 42,
                    reasoning_output_tokens: 5,
                    total_tokens: 123_498,
                    codex_rollout_budget_units: None,
                }),
                usage_metadata: Some(codex_protocol::ResponseUsageMetadata {
                    amount: Some("0.125".to_string()),
                    metadata: Some(serde_json::json!({ "extra": { "label": "example" } })),
                }),
                reasoning_removals: None,
                end_turn: Some(true),
                engine_timing: None,
            }),
        ]);

        let (sess, turn_context, rx) =
            crate::session::tests::make_session_and_context_with_rx().await;
        let output = collect_compaction_output(
            &sess,
            &turn_context,
            stream,
            CompactionRequestKind::Foreground(&CancellationToken::new()),
        )
        .await
        .expect("compaction should be collected");

        assert_eq!(output.compaction_output, compaction);
        assert_eq!(output.response_id, "resp-compact");
        let event = rx.recv().await.expect("raw response completion");
        let EventMsg::RawResponseCompleted(completed) = event.msg else {
            panic!("expected raw response completion, got {:?}", event.msg);
        };
        assert_eq!(completed.response_id, "resp-compact");
        assert_eq!(
            completed.usage_metadata,
            Some(codex_protocol::ResponseUsageMetadata {
                amount: Some("0.125".to_string()),
                metadata: Some(serde_json::json!({ "extra": { "label": "example" } })),
            })
        );
        assert_eq!(
            output.token_usage,
            Some(TokenUsage {
                input_tokens: 123_456,
                cached_input_tokens: 7_890,
                cache_write_input_tokens: 0,
                output_tokens: 42,
                reasoning_output_tokens: 5,
                total_tokens: 123_498,
                codex_rollout_budget_units: None,
            })
        );
    }
}

#[cfg(test)]
#[path = "compact_remote_v2_media_budget_tests.rs"]
mod media_budget_tests;
