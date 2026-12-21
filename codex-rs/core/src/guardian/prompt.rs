use codex_extension_api::ConversationHistorySnapshot;
use codex_guardian_context::AudioTranscript;
use codex_guardian_context::CollectedContext;
use codex_guardian_context::ContextProfile;
use codex_guardian_context::GuardianRootMessage;
use codex_guardian_context::HistoryScope;
use codex_guardian_context::SectionError;
use codex_guardian_context::SectionHistory;
use codex_guardian_context::SectionHistoryItem;
use codex_guardian_context::SectionInput;
use codex_guardian_context::SelectedExecOutputPredicate;
#[cfg(test)]
pub(crate) use codex_guardian_context::TranscriptCursor as GuardianTranscriptCursor;
pub(crate) use codex_guardian_context::TranscriptMode as GuardianPromptMode;
use codex_guardian_context::default_registry;
#[cfg(test)]
use codex_guardian_reviewer::GuardianPromptItems;
use codex_protocol::models::ResponseItem;

use crate::context::NodeReplReviewEvidence;
use crate::context::NodeReplReviewEvidenceMode;
use crate::context::is_guardian_context_message;
use crate::context::node_repl_review_evidence_mode;
use crate::session::session::Session;

use super::ApprovalRequestReasons;
use super::GUARDIAN_MAX_NODE_REPL_TOOL_RESULT_TOKENS;
use super::GUARDIAN_MAX_TOOL_ENTRY_TOKENS;
use super::GuardianApprovalRequest;
use super::GuardianReviewContext;

pub(super) use codex_guardian_reviewer::GUARDIAN_TRANSCRIPT_START;

impl GuardianReviewContext {
    pub(super) fn native_agent_history_enabled(&self) -> bool {
        let turn = self.turn();
        turn.config.guardian_native_multi_agent_history_enabled()
            && turn.multi_agent_version.uses_v2_runtime()
    }
}

/// Selects transcript evidence using the checkpoint already loaded by the reviewer.
pub(crate) enum GuardianTranscriptHistory<'a> {
    Retained(&'a dyn ConversationHistorySnapshot),
    LoadedParentCheckpoint(&'a dyn ConversationHistorySnapshot),
    Actor(&'a dyn ConversationHistorySnapshot, HistoryScope),
}

/// Builds the guardian user content items from:
/// - a compact transcript for authorization and local context
/// - the exact action JSON being proposed for approval
///
/// The fixed guardian policy lives in the review session developer message.
/// Split the variable request into separate user content items so the
/// Responses request snapshot shows clear boundaries while preserving exact
/// prompt text through trailing newlines.
#[cfg(test)]
pub(crate) async fn build_guardian_prompt_items(
    session: &Session,
    retry_reason: Option<String>,
    request: GuardianApprovalRequest,
    mode: GuardianPromptMode,
) -> anyhow::Result<GuardianPromptItems> {
    let collected = collect_guardian_prompt_items_with_parent_turn(
        session,
        GuardianTranscriptHistory::Retained(session.conversation_history_snapshot().await.as_ref()),
        /*parent_context*/ None,
        ApprovalRequestReasons {
            approval: None,
            retry: retry_reason,
        },
        request,
        /*is_selected_exec_output*/ None,
        /*reviewed_node_repl_evidence_sequence*/ 0,
    )
    .await?;
    codex_guardian_reviewer::compose_guardian_prompt(
        collected.sections,
        &collected.profile,
        mode,
        collected.history_version,
        &collected.session_id,
        collected.node_repl_evidence_sequence,
    )
}

/// Captured request sources and host cursor facts, before request-size preparation.
#[derive(Clone)]
pub(super) struct CollectedGuardianPrompt {
    pub(super) sections: CollectedContext,
    pub(super) profile: ContextProfile,
    pub(super) history_version: u64,
    pub(super) review_context_revision: u64,
    pub(super) session_id: String,
    pub(super) node_repl_evidence_sequence: u64,
}

pub(super) fn planned_action(
    request: &GuardianApprovalRequest,
    reason: Option<String>,
    context: Option<&GuardianReviewContext>,
    elastic: Option<&codex_guardian_context::ElasticBudgetConfig>,
) -> anyhow::Result<codex_guardian_context::PlannedAction> {
    use codex_guardian_context::PlannedActionKind;
    use codex_guardian_reviewer::build_guardian_planned_action;

    let Some(call) = context.and_then(|c| c.encrypted_mcp_call.as_ref()) else {
        return build_guardian_planned_action(
            request,
            reason,
            context.and_then(|c| c.enclosing_invocation_id.as_deref()),
            elastic,
        );
    };
    // Keep MCP account and permission context. Deliver arguments only on the native item.
    let mut metadata = request.clone();
    let GuardianApprovalRequest::McpToolCall { arguments, .. } = &mut metadata else {
        anyhow::bail!("Encrypted review requires an MCP action");
    };
    *arguments = None;
    let mut action = build_guardian_planned_action(
        &metadata, reason, /*enclosing_invocation_id*/ None, elastic,
    )?;
    let PlannedActionKind::Command { json } = action.kind else {
        anyhow::bail!("Missing MCP action metadata");
    };
    action.kind = PlannedActionKind::EncryptedMcp {
        call: Box::new(call.call.as_ref().clone()),
        metadata: json,
    };
    Ok(action)
}

pub(super) async fn collect_guardian_prompt_items_with_parent_turn(
    session: &Session,
    transcript_history: GuardianTranscriptHistory<'_>,
    parent_context: Option<&GuardianReviewContext>,
    reasons: ApprovalRequestReasons,
    request: GuardianApprovalRequest,
    is_selected_exec_output: Option<&SelectedExecOutputPredicate<'_>>,
    reviewed_node_repl_evidence_sequence: u64,
) -> anyhow::Result<CollectedGuardianPrompt> {
    let (history, use_parent_checkpoint, scope) = match transcript_history {
        GuardianTranscriptHistory::Retained(history) => {
            (history, false, HistoryScope::Conversation)
        }
        GuardianTranscriptHistory::LoadedParentCheckpoint(history) => {
            (history, true, HistoryScope::Conversation)
        }
        GuardianTranscriptHistory::Actor(history, scope) => (history, false, scope),
    };
    let uses_root_authorization = scope == HistoryScope::Conversation;
    let evidence_mode = parent_context
        .map(|context| {
            node_repl_review_evidence_mode(&context.turn().config.features, &context.model_info)
        })
        .unwrap_or(NodeReplReviewEvidenceMode::Disabled);
    let node_repl_transcripts_enabled = evidence_mode != NodeReplReviewEvidenceMode::Disabled;
    let node_repl_result_token_limit = if node_repl_transcripts_enabled {
        GUARDIAN_MAX_NODE_REPL_TOOL_RESULT_TOKENS
    } else {
        GUARDIAN_MAX_TOOL_ENTRY_TOKENS
    };
    let config = if uses_root_authorization {
        super::permissions::check_environment_id(request.target_environment_id())?;
        session.get_config().await
    } else {
        let context = parent_context.ok_or_else(|| anyhow::anyhow!("missing actor turn"))?;
        std::sync::Arc::clone(&context.turn().config)
    };
    let root = if uses_root_authorization
        || session.session_id() != codex_protocol::SessionId::from(session.thread_id)
    {
        session
            .guardian_root_snapshot()
            .await?
            .and_then(|snapshot| snapshot.request_candidates)
    } else {
        None
    };
    let budget_config = parent_context.map_or(&config, |context| &context.turn().config);
    let budgeting = budget_config.guardian_context_budgeting();
    let retained_context = history
        .retained_context()
        .map(|context| budgeting.retained_message_view(context));
    let trusted_user_inputs = retained_context
        .as_deref()
        .filter(|_| uses_root_authorization)
        .map(codex_guardian_context::collect_verified_answer_candidates)
        .unwrap_or_default();
    let planned_action = planned_action(
        &request,
        reasons.retry.or(reasons.approval),
        parent_context,
        budget_config.guardian_sync_elastic_budget.as_ref(),
    )?;
    let permissions = super::permissions::for_request(&request, parent_context)?;
    let node_repl_snapshot = if uses_root_authorization && node_repl_transcripts_enabled {
        session
            .services
            .thread_extension_data
            .get::<NodeReplReviewEvidence>()
            .and_then(|evidence| evidence.snapshot_since(reviewed_node_repl_evidence_sequence))
    } else {
        None
    };
    let node_repl_context = node_repl_snapshot
        .as_ref()
        .map(|snapshot| snapshot.context(evidence_mode));
    let node_repl_evidence_sequence = node_repl_snapshot
        .as_ref()
        .map_or(reviewed_node_repl_evidence_sequence, |snapshot| {
            snapshot.sequence
        });
    let mut profile = ContextProfile::synchronous();
    profile.transcript.entry_limits.node_repl_output_tokens = node_repl_result_token_limit;
    let native_agent_history_enabled =
        parent_context.is_some_and(GuardianReviewContext::native_agent_history_enabled);
    profile.transcript.options.native_multi_agent_namespace =
        native_agent_history_enabled.then(|| {
            config
                .multi_agent_v2
                .tool_namespace
                .clone()
                .filter(|namespace| !namespace.is_empty())
                .unwrap_or_else(|| "functions".to_owned())
        });
    profile.transcript.options.frame_native_agent_actions = native_agent_history_enabled;
    profile.transcript_format = match parent_context {
        Some(context) => context.turn().config.guardian_transcript_mode,
        None => config.guardian_transcript_mode,
    };
    let recorded_root = parent_context
        .filter(|_| uses_root_authorization)
        .and_then(|context| context.root_evidence.as_deref())
        .map(super::recorded_tool_call::root_messages)
        .unwrap_or_default();
    let sections = collect_guardian_context(SectionInput {
        target: profile.target,
        history: &GuardianReviewHistory {
            history,
            retained_context: retained_context.as_deref(),
            use_parent_checkpoint,
            scope,
        },
        transcript: &profile.transcript,
        is_selected_exec_output,
        root_conversation: &recorded_root,
        root_conversation_candidates: root.as_ref(),
        trusted_user_answers: &trusted_user_inputs,
        planned_action: Some(&planned_action),
        permissions: permissions.as_ref(),
        previous_reviews: None,
        trusted_tool: None,
        trusted_skill_paths: &[],
        images: None,
        node_repl: node_repl_context.as_ref(),
    })?;
    Ok(CollectedGuardianPrompt {
        sections,
        profile,
        history_version: if use_parent_checkpoint {
            history.history_version()
        } else {
            history.review_history_version()
        },
        review_context_revision: history.guardian_review_context_revision(),
        session_id: session.thread_id.to_string(),
        node_repl_evidence_sequence,
    })
}

/// Retains the human-readable conversation plus recent tool call / result
/// evidence for guardian review and skips synthetic contextual scaffolding that
/// would just add noise because the guardian reviewer already gets the normal
/// inherited top-level context from session startup.
///
/// Keep both tool calls and tool results here. The reviewer often needs the
/// agent's exact queried path / arguments as well as the returned evidence to
/// decide whether the pending approval is justified.
/// Per-entry truncation happens in sync preparation after cursor selection.
/// The cursor counts every non-empty evidence entry.
pub(super) fn collect_guardian_context(
    input: SectionInput<'_>,
) -> Result<CollectedContext, SectionError> {
    default_registry().prepare(&SectionInput {
        history: &FilteredGuardianHistory(input.history),
        ..input
    })
}

struct GuardianReviewHistory<'a> {
    history: &'a dyn ConversationHistorySnapshot,
    retained_context: Option<&'a codex_history::RetainedContext>,
    use_parent_checkpoint: bool,
    scope: HistoryScope,
}

impl SectionHistory for GuardianReviewHistory<'_> {
    fn scope(&self) -> HistoryScope {
        self.scope
    }

    fn audio_transcripts_for<'a>(
        &'a self,
        item: &'a ResponseItem,
        metadata: Option<&'a codex_history::CodexHarnessMetadata>,
    ) -> Box<dyn Iterator<Item = AudioTranscript<'a>> + Send + 'a> {
        self.history.audio_transcripts_for(item, metadata)
    }

    fn retained_context(&self) -> Option<&codex_history::RetainedContext> {
        self.retained_context
    }

    fn items(&self) -> Box<dyn Iterator<Item = &ResponseItem> + Send + '_> {
        Box::new(self.items_with_sources().map(|(item, _, _)| item))
    }

    fn items_with_sources(&self) -> Box<dyn Iterator<Item = SectionHistoryItem<'_>> + Send + '_> {
        if self.use_parent_checkpoint && !self.history.uses_parent_context_for_review() {
            // The checkpoint replaces the legacy backup. Preserve the current
            // parent window without claiming complete legacy source metadata.
            Box::new(
                self.history
                    .items_with_metadata()
                    .map(|(item, metadata)| (item, None, metadata)),
            )
        } else {
            self.history.review_items_with_sources()
        }
    }

    fn render_original_assistant(
        &self,
        message: &codex_history::RetainedUserMessage,
    ) -> Option<GuardianRootMessage> {
        crate::context::render_original_assistant_context(message)
            .map(GuardianRootMessage::Assistant)
    }

    fn render_retained_assistant(
        &self,
        message: &codex_history::RetainedUserMessage,
    ) -> Option<GuardianRootMessage> {
        crate::context::render_retained_assistant_context(message)
            .map(GuardianRootMessage::Assistant)
    }
}

struct FilteredGuardianHistory<'a>(&'a dyn SectionHistory);

impl SectionHistory for FilteredGuardianHistory<'_> {
    fn scope(&self) -> HistoryScope {
        self.0.scope()
    }

    fn audio_transcripts_for<'a>(
        &'a self,
        item: &'a ResponseItem,
        metadata: Option<&'a codex_history::CodexHarnessMetadata>,
    ) -> Box<dyn Iterator<Item = AudioTranscript<'a>> + Send + 'a> {
        self.0.audio_transcripts_for(item, metadata)
    }

    fn items_with_sources(&self) -> Box<dyn Iterator<Item = SectionHistoryItem<'_>> + Send + '_> {
        Box::new(
            self.0
                .items_with_sources()
                .filter(|(item, _, _)| !is_guardian_context_message(item)),
        )
    }

    fn retained_context(&self) -> Option<&codex_history::RetainedContext> {
        self.0.retained_context()
    }

    fn items(&self) -> Box<dyn Iterator<Item = &ResponseItem> + Send + '_> {
        Box::new(self.items_with_sources().map(|(item, _, _)| item))
    }

    fn render_original_assistant(
        &self,
        message: &codex_history::RetainedUserMessage,
    ) -> Option<GuardianRootMessage> {
        self.0.render_original_assistant(message)
    }

    fn render_retained_assistant(
        &self,
        message: &codex_history::RetainedUserMessage,
    ) -> Option<GuardianRootMessage> {
        self.0.render_retained_assistant(message)
    }
}
