use codex_extension_api::ConversationHistorySnapshot;
use codex_extension_api::ResponseItem;
pub(crate) use codex_features::GuardianV2TranscriptSource as TranscriptSource;
use codex_guardian_context::CollectedContext;
use codex_guardian_context::ComposedContext;
use codex_guardian_context::ContextPresentation;
use codex_guardian_context::ContextProfile;
use codex_guardian_context::ContextTarget;
use codex_guardian_context::ConversationTranscriptConfig;
use codex_guardian_context::ConversationTranscriptOptions;
use codex_guardian_context::ElasticBudgetConfig;
use codex_guardian_context::GuardianRootMessage;
#[cfg(test)]
use codex_guardian_context::MANUAL_APPROVAL_DEVELOPER_PREFIX;
use codex_guardian_context::PlannedAction;
use codex_guardian_context::PreviousReviews;
use codex_guardian_context::SectionError;
use codex_guardian_context::SectionHistory;
use codex_guardian_context::SectionHistoryItem;
use codex_guardian_context::SectionInput;
use codex_guardian_context::TranscriptCursor;
use codex_guardian_context::TranscriptEntryLimits;
use codex_guardian_context::TranscriptFormat;
use codex_guardian_context::TranscriptImageInput;
use codex_guardian_context::TranscriptMode;
use codex_guardian_context::TranscriptRetentionConfig;
use codex_guardian_context::TranscriptSelection;
use codex_guardian_context::TrustedTool;
use codex_guardian_context::default_registry;
use codex_guardian_context::prepare_async_context;
use codex_history::RetainedContext;

const DEFAULT_PROFILE: &ContextProfile = &ContextProfile::asynchronous();
pub(crate) const MAX_MESSAGE_ENTRY_TOKENS: usize =
    DEFAULT_PROFILE.transcript.entry_limits.message_tokens;
pub(crate) const MAX_TOOL_ENTRY_TOKENS: usize = DEFAULT_PROFILE.transcript.entry_limits.tool_tokens;
pub(crate) const MAX_MESSAGE_TRANSCRIPT_TOKENS: usize =
    DEFAULT_PROFILE.retention.max_message_transcript_tokens;
pub(crate) const MAX_TOOL_TRANSCRIPT_TOKENS: usize =
    DEFAULT_PROFILE.retention.max_tool_transcript_tokens;
pub(crate) const MAX_RECENT_NON_USER_ENTRIES: usize =
    DEFAULT_PROFILE.retention.max_recent_non_user_entries;
/// Host snapshot and evidence borrowed for a single section collection.
pub(crate) struct ContextInput<'a> {
    pub(crate) target: ContextTarget,
    pub(crate) history: &'a dyn ConversationHistorySnapshot,
    pub(crate) root_conversation: &'a [GuardianRootMessage],
    pub(crate) root_conversation_candidates:
        Option<&'a codex_guardian_context::RootConversationInput>,
    pub(crate) trusted_user_answers: &'a [codex_guardian_context::TrustedUserAnswer],
    pub(crate) planned_action: Option<&'a PlannedAction>,
    pub(crate) permissions: Option<&'a codex_guardian_context::PermissionContext>,
    pub(crate) previous_reviews: Option<&'a PreviousReviews>,
    pub(crate) trusted_tool: Option<&'a TrustedTool>,
    pub(crate) trusted_skill_paths: &'a [String],
    pub(crate) node_repl_images: Option<&'a [codex_protocol::models::ContentItem]>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TranscriptConfig {
    pub(crate) format: TranscriptFormat,
    pub(crate) elastic: Option<ElasticBudgetConfig>,
    pub(crate) sources: Vec<TranscriptSource>,
    pub(crate) include_images: bool,
    pub(crate) max_message_entry_tokens: usize,
    pub(crate) max_tool_entry_tokens: usize,
    pub(crate) max_message_transcript_tokens: usize,
    pub(crate) max_tool_transcript_tokens: usize,
    pub(crate) max_recent_non_user_entries: usize,
}

impl Default for TranscriptConfig {
    fn default() -> Self {
        Self {
            format: TranscriptFormat::Line,
            elastic: None,
            sources: vec![TranscriptSource::ToolCalls, TranscriptSource::ToolOutputs],
            include_images: ContextProfile::asynchronous().include_images,
            max_message_entry_tokens: MAX_MESSAGE_ENTRY_TOKENS,
            max_tool_entry_tokens: MAX_TOOL_ENTRY_TOKENS,
            max_message_transcript_tokens: MAX_MESSAGE_TRANSCRIPT_TOKENS,
            max_tool_transcript_tokens: MAX_TOOL_TRANSCRIPT_TOKENS,
            max_recent_non_user_entries: MAX_RECENT_NON_USER_ENTRIES,
        }
    }
}

impl TranscriptConfig {
    pub(super) fn collect_with_retained(
        &self,
        input: ContextInput<'_>,
        retained_context: Option<&RetainedContext>,
        exec_output_matches: impl Fn(&ResponseItem, &[String]) -> bool + Sync,
    ) -> Result<CollectedTranscript, SectionError> {
        let ContextInput {
            target,
            history,
            root_conversation,
            root_conversation_candidates,
            trusted_user_answers,
            planned_action,
            permissions,
            previous_reviews,
            trusted_tool,
            trusted_skill_paths,
            node_repl_images,
        } = input;
        let history_version = history.review_history_version();
        let history = SnapshotHistory(history, retained_context);
        let profile = ContextProfile {
            target: ContextTarget::Async,
            transcript_format: self.format,
            include_images: self.include_images,
            retention: TranscriptRetentionConfig {
                max_message_transcript_tokens: self.max_message_transcript_tokens,
                max_tool_transcript_tokens: self.max_tool_transcript_tokens,
                max_recent_non_user_entries: self.max_recent_non_user_entries,
            },
            transcript: ConversationTranscriptConfig {
                options: ConversationTranscriptOptions {
                    include_tool_calls: self.sources.contains(&TranscriptSource::ToolCalls),
                    include_tool_outputs: self.sources.contains(&TranscriptSource::ToolOutputs),
                    include_reasoning: self.sources.contains(&TranscriptSource::Reasoning),
                    ..Default::default()
                },
                entry_limits: TranscriptEntryLimits {
                    message_tokens: self.max_message_entry_tokens,
                    tool_tokens: self.max_tool_entry_tokens,
                    node_repl_output_tokens: self.max_tool_entry_tokens,
                },
            },
        };
        let selected_tools = self
            .elastic
            .as_ref()
            .map_or(&[][..], ElasticBudgetConfig::selected_exec_tools);
        let select_exec_output =
            |output: &ResponseItem| exec_output_matches(output, selected_tools);
        let context = default_registry().prepare(&SectionInput {
            target,
            history: &history,
            transcript: &profile.transcript,
            is_selected_exec_output: (!selected_tools.is_empty()).then_some(&select_exec_output),
            root_conversation,
            root_conversation_candidates,
            trusted_user_answers,
            planned_action,
            permissions,
            previous_reviews,
            trusted_tool,
            trusted_skill_paths,
            images: node_repl_images.map(|node_repl_images| TranscriptImageInput {
                enabled: profile.include_images,
                include_tool_outputs: profile.transcript.options.include_tool_outputs,
                node_repl_images,
            }),
            node_repl: None,
        })?;
        Ok(CollectedTranscript {
            context,
            profile,
            history_version,
            elastic: self.elastic.clone(),
        })
    }
}

/// Captured evidence stays typed until the owning conversation selects its delta.
pub(super) struct CollectedTranscript {
    context: CollectedContext,
    pub(super) profile: ContextProfile,
    history_version: u64,
    pub(super) elastic: Option<ElasticBudgetConfig>,
}

impl CollectedTranscript {
    pub(super) fn select(
        &self,
        cursor: Option<TranscriptCursor>,
    ) -> (TranscriptSelection<'_>, TranscriptCursor) {
        let mode = cursor.map_or(TranscriptMode::Full, |cursor| TranscriptMode::Delta {
            cursor,
        });
        mode.select(self.context.transcript_entries(), self.history_version)
    }

    pub(super) fn compose(
        &self,
        cursor: Option<TranscriptCursor>,
        reviewer_history: &[codex_history::ResponseItemEnvelope],
    ) -> Result<(ComposedContext, TranscriptCursor), SectionError> {
        let (selection, next) = self.select(cursor);
        let (offset, presentation) = match selection {
            TranscriptSelection::Full(_) => (0, ContextPresentation::Async),
            TranscriptSelection::Delta { offset, .. } => (offset, ContextPresentation::AsyncDelta),
        };
        let mut context = prepare_async_context(
            &self.context,
            &self.profile,
            offset,
            presentation,
            reviewer_history,
            self.elastic.as_ref(),
        )?;
        if self.elastic.is_none() {
            context.retain_new_native_messages(reviewer_history)?;
        }
        Ok((context, next))
    }
}

struct SnapshotHistory<'a>(
    &'a dyn ConversationHistorySnapshot,
    Option<&'a RetainedContext>,
);

impl SectionHistory for SnapshotHistory<'_> {
    fn audio_transcripts_for<'a>(
        &'a self,
        item: &'a ResponseItem,
        metadata: Option<&'a codex_history::CodexHarnessMetadata>,
    ) -> Box<dyn Iterator<Item = codex_guardian_context::AudioTranscript<'a>> + Send + 'a> {
        self.0.audio_transcripts_for(item, metadata)
    }

    fn retained_context(&self) -> Option<&codex_history::RetainedContext> {
        self.1
    }

    fn items(&self) -> Box<dyn Iterator<Item = &ResponseItem> + Send + '_> {
        Box::new(self.items_with_sources().map(|(item, _, _)| item))
    }

    fn items_with_sources(&self) -> Box<dyn Iterator<Item = SectionHistoryItem<'_>> + Send + '_> {
        self.0.review_items_with_sources()
    }

    fn render_original_assistant(
        &self,
        message: &codex_history::RetainedUserMessage,
    ) -> Option<GuardianRootMessage> {
        codex_core::context::render_original_assistant_context(message)
            .map(GuardianRootMessage::Assistant)
    }
}

#[cfg(test)]
#[path = "transcript_tests.rs"]
mod tests;
