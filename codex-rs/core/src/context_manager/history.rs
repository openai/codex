//! Parent model history and bounded host-owned context facts.
//! Compaction replaces the model window and can activate thread-owned Guardian review.
//! Snapshots include reviewer policy and retained facts atomically;
//! checkpoint replay and source-call rollback share their live lifecycle.
//! Root checkpoints keep compatibility transcripts while retained instructions are incomplete;
//! thread-owned reviewers still use only the parent model window.
//! Old text checkpoints can seed that backup from their surviving plaintext instructions.
//! Token estimates charge item content rather than transport metadata.
//! Live usage boundaries advance only when a response supplies usable usage.
//! Oversized instructions keep an incomplete excerpt for bounded root review, including
//! sources recovered from legacy Guardian checkpoints before their raw history is dropped.
//! Prompt projections replace unavailable file images and tool audio without changing retained history.

#[path = "history_rejected_audio.rs"]
pub(crate) mod rejected_audio;
#[path = "history_user_authorization.rs"]
mod user_authorization;

use crate::context::BaseInstructionsFragment;
use crate::context::ContextualUserFragment;
use crate::context::ModelSwitchInstructions;
use crate::context::is_guardian_context_message;
use crate::context::world_state::PersistentModeState;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSection;
use crate::context::world_state::WorldStateSnapshot;
use crate::context::world_state::WorldStateUpdate;
use crate::context_manager::normalize;
use crate::context_manager::replace_unresolvable_media_files;
use crate::event_mapping::contextual_dev_fragments;
use crate::event_mapping::is_contextual_user_message_content;
use crate::event_mapping::parse_turn_item;
use crate::guardian::GUARDIAN_MAX_ROOT_MESSAGE_TOKENS;
use crate::guardian::guardian_truncate_text;
use crate::session::FileAudioDurations;
use crate::session::turn_context::TurnContext;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_attachment_store::AttachmentStore;
use codex_context_fragments::set_annotated_content;
use codex_context_fragments::to_annotated_content;
use codex_extension_api::ConversationHistorySnapshot;
use codex_guardian_context::AudioTranscript;
use codex_guardian_context::ContextBudgeting;
use codex_guardian_context::SectionHistory;
use codex_guardian_context::SectionHistoryItem;
use codex_guardian_context::TranscriptHistory;
use codex_history::CodexHarnessMetadata;
use codex_history::GuardianHistoryCheckpoint;
use codex_history::MessageRetention;
use codex_history::ResponseItemEnvelope;
use codex_history::RetainedContext;
use codex_history::RetainedContextEntry;
use codex_history::RetainedContextEvent;
use codex_history::RetainedInputSource;
use codex_prompts::render_model_instructions;
use codex_protocol::DEFAULT_FUNCTION_NAMESPACE;
use codex_protocol::items::TurnItem;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::AudioReference;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TokenUsageInfo;
use codex_protocol::protocol::TurnContextItem;
use codex_protocol::protocol::WorldStateItem;
use codex_thread_context_ids::ThreadContextIds;
use codex_utils_audio::estimate_inline_audio_context_tokens;
use codex_utils_audio::estimate_tool_audio_tokens;
use codex_utils_cache::BlockingLruCache;
use codex_utils_cache::sha1_digest;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::approx_bytes_for_tokens;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_output_truncation::approx_tokens_from_byte_count_i64;
use codex_utils_output_truncation::truncate_function_output_payload;
use codex_utils_output_truncation::with_serialization_allowance;
use codex_utils_string::serialized_json_bytes;
use image::ImageReader;
use std::collections::BTreeSet;
use std::io::Cursor;
use std::num::NonZeroUsize;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crate::config::ManagedFeatures;
use crate::context::GuardianContextMode;
use codex_features::Feature;

static GUARDIAN_REVIEW_CONTEXT_REVISION: AtomicU64 = AtomicU64::new(/*v*/ 1);

fn next_guardian_review_context_revision() -> u64 {
    GUARDIAN_REVIEW_CONTEXT_REVISION.fetch_add(/*val*/ 1, Ordering::Relaxed)
}

/// Only the committed live history reports changes; speculative clones stay silent.
#[derive(Default)]
struct LiveGuardianEvidenceChanges(Weak<crate::context::GuardianReviewEvidence>);

impl Clone for LiveGuardianEvidenceChanges {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl LiveGuardianEvidenceChanges {
    fn notify(&self) {
        if let Some(evidence) = self.0.upgrade() {
            evidence.changes.notify();
        }
    }
}

/// Transcript of thread history
#[derive(Clone)]
pub(crate) struct ContextManager {
    guardian_evidence_changes: LiveGuardianEvidenceChanges,
    context_ids: ThreadContextIds,
    sampling: super::sampling::SamplingProgress,
    /// Inclusive sequence cutoff for calls that may still be running in the fork source.
    pub(crate) restored_through_sequence: u64,
    /// The oldest items are at the beginning of the vector. Snapshots share the vector until a
    /// caller needs to mutate it, avoiding deep copies for read-only history consumers.
    items: Arc<Vec<ResponseItemEnvelope>>,
    /// Compatibility history for legacy review and missing root instructions.
    review_history: Option<TranscriptHistory>,
    /// Captured before recording; replay and legacy backups keep the same storage policy.
    review_budgeting: ContextBudgeting,
    /// Host facts independent of the model window; snapshots share immutable state.
    retained_context: Arc<RetainedContext>,
    /// File IDs rejected by Responses. Retained history stays append-only; only
    /// request projections omit these references.
    rejected_audio_file_ids: Arc<BTreeSet<String>>,
    pub(crate) file_audio_durations: Arc<FileAudioDurations>,
    /// Reviewer policy travels with the history snapshot, independently of capture.
    guardian_review_mode: GuardianContextMode,
    guardian_include_additional_context: bool,
    retain_inherited_user_messages: bool,
    /// Bumped whenever history is rewritten, such as compaction or rollback.
    history_version: u64,
    /// Last destructive history replacement; ordinary input and compaction preserve it.
    pub(crate) reset_version: u64,
    /// Monotonic user-input/reset revision, independent of compaction's history generation.
    user_message_revision: u64,
    /// Process-unique so resumed roots cannot match a worker's cached assistant evidence.
    guardian_review_context_revision: u64,
    token_info: Option<TokenUsageInfo>,
    /// History items at this index and later are estimated on top of the saved token count.
    /// Failed responses preserve this index. It is not saved in rollouts.
    last_server_reported_usage_item_count: usize,
    /// Index immediately after the latest model output, including failed responses.
    last_model_output_item_count: Option<usize>,
    /// Reference context snapshot used for diffing and producing model-visible
    /// settings update items.
    ///
    /// This is the baseline for the next regular model turn, and may already
    /// match the current turn after context updates are persisted.
    ///
    /// When this is `None`, settings diffing treats the next turn as having no
    /// baseline and emits a full reinjection of context state. Rollback may
    /// also clear this when it trims a mixed initial-context developer bundle
    /// whose non-diff fragments no longer exist in the surviving history.
    reference_context_item: Option<TurnContextItem>,
    /// World-state comparison checkpoint. After compaction this may contain only
    /// extension metadata, with model-visible context still awaiting reinjection.
    world_state_baseline: Option<WorldStateSnapshot>,
}

impl std::fmt::Debug for ContextManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContextManager")
            .field("items", &self.items)
            .field("review_history", &self.review_history)
            .field("retained_context", &self.retained_context)
            .field("rejected_audio_file_ids", &self.rejected_audio_file_ids)
            .field("guardian_review_mode", &self.guardian_review_mode)
            .field(
                "guardian_include_additional_context",
                &self.guardian_include_additional_context,
            )
            .field(
                "retain_inherited_user_messages",
                &self.retain_inherited_user_messages,
            )
            .field("history_version", &self.history_version)
            .field("reset_version", &self.reset_version)
            .field("user_message_revision", &self.user_message_revision)
            .field(
                "guardian_review_context_revision",
                &self.guardian_review_context_revision,
            )
            .field("token_info", &self.token_info)
            .field(
                "last_server_reported_usage_item_count",
                &self.last_server_reported_usage_item_count,
            )
            .field(
                "last_model_output_item_count",
                &self.last_model_output_item_count,
            )
            .field("reference_context_item", &self.reference_context_item)
            .field("world_state_baseline", &self.world_state_baseline)
            .finish()
    }
}

struct SharedConversationHistory {
    items: Arc<Vec<ResponseItemEnvelope>>,
    review_history: Option<TranscriptHistory>,
    retained_context: Arc<RetainedContext>,
    rejected_audio_file_ids: Arc<BTreeSet<String>>,
    guardian_review_mode: GuardianContextMode,
    guardian_include_additional_context: bool,
    history_version: u64,
    user_message_revision: u64,
    guardian_review_context_revision: u64,
}

pub(crate) enum HistoryReplacement {
    Compaction {
        reviewer_compaction_hash: Option<String>,
    },
    Reset,
}

impl ConversationHistorySnapshot for SharedConversationHistory {
    fn latest_compaction(&self) -> Option<codex_history::CompactionCheckpoint<'_>> {
        codex_history::CompactionCheckpoint::latest(&self.items)
    }

    fn retained_context(&self) -> Option<&RetainedContext> {
        Some(&self.retained_context)
    }

    fn uses_parent_context_for_review(&self) -> bool {
        self.guardian_review_mode == GuardianContextMode::ThreadOwned
    }

    fn uses_independent_review_history(&self) -> bool {
        self.guardian_review_mode == GuardianContextMode::Independent
    }

    fn review_items(&self) -> Box<dyn Iterator<Item = &ResponseItem> + Send + '_> {
        Box::new(self.review_items_with_sources().map(|(item, _, _)| item))
    }

    fn review_items_with_sources(
        &self,
    ) -> Box<dyn Iterator<Item = SectionHistoryItem<'_>> + Send + '_> {
        if self.guardian_review_mode != GuardianContextMode::ThreadOwned {
            if let Some(history) = &self.review_history {
                return Box::new(
                    history
                        .reviewable_items()
                        .filter(|item| self.allows_additional_context(item))
                        .map(|item| (&item.item, None, item.metadata.as_ref())),
                );
            }
            return Box::new(
                self.items_with_sources()
                    .map(|(item, _, metadata)| (item, None, metadata)),
            );
        }
        Box::new(self.items_with_sources())
    }

    fn review_history_version(&self) -> u64 {
        if self.guardian_review_mode != GuardianContextMode::ThreadOwned {
            return self
                .review_history
                .as_ref()
                .map_or(self.history_version, TranscriptHistory::generation);
        }
        self.history_version
    }

    fn history_version(&self) -> u64 {
        self.history_version
    }

    fn user_message_revision(&self) -> u64 {
        self.user_message_revision
    }

    fn guardian_review_context_revision(&self) -> u64 {
        self.guardian_review_context_revision
    }

    fn audio_transcripts_for<'a>(
        &'a self,
        item: &'a ResponseItem,
        metadata: Option<&'a CodexHarnessMetadata>,
    ) -> Box<dyn Iterator<Item = AudioTranscript<'a>> + Send + 'a> {
        let Some(metadata) = metadata.filter(|meta| {
            !meta.file_audio_transcripts.is_empty()
                || !meta.inline_audio_transcripts.is_empty()
                || !meta.omitted_tool_audio_transcripts.is_empty()
        }) else {
            return Box::new(std::iter::empty());
        };
        let is_tool_output = matches!(
            item,
            ResponseItem::FunctionCallOutput { .. } | ResponseItem::CustomToolCallOutput { .. }
        );
        let mut seen_tool_files = BTreeSet::new();
        let mut reported_omission = false;
        let mut inline = metadata.inline_audio_transcripts.iter();
        Box::new(item.audio_references().filter_map(move |audio| {
            let text = match audio {
                AudioReference::Inline { .. } => {
                    let text = inline.next()?.as_deref();
                    // Standalone outputs can retain a recording without a cache hit.
                    // Consume its positional slot without reporting a budget omission.
                    if text.is_none()
                        && matches!(item, ResponseItem::FunctionCallOutput { call_id: None, .. })
                    {
                        return None;
                    }
                    text
                }
                AudioReference::File { file_id } => {
                    if self.rejected_audio_file_ids.contains(file_id)
                        || (is_tool_output && !seen_tool_files.insert(file_id))
                    {
                        return None;
                    }
                    if !is_tool_output {
                        metadata
                            .file_audio_transcripts
                            .get(file_id)
                            .map(AsRef::as_ref)
                    } else if metadata.omitted_tool_audio_transcripts.contains(file_id) {
                        None
                    } else {
                        Some(metadata.file_audio_transcripts.get(file_id)?.as_ref())
                    }
                }
            };
            if text.is_none() && std::mem::replace(&mut reported_omission, true) {
                return None;
            }
            match item {
                ResponseItem::Message { role, .. } if role == "user" => {
                    let turn_id = item.turn_id()?;
                    Some(match text {
                        Some(text) => AudioTranscript::UserInput { turn_id, text },
                        None => AudioTranscript::UnavailableUserInput { turn_id },
                    })
                }
                ResponseItem::FunctionCallOutput {
                    call_id: Some(call_id),
                    ..
                }
                | ResponseItem::CustomToolCallOutput { call_id, .. } => {
                    Some(AudioTranscript::ToolOutput { call_id, text })
                }
                ResponseItem::FunctionCallOutput {
                    call_id: None,
                    name: Some(tool_name),
                    namespace,
                    ..
                } => Some(AudioTranscript::StandaloneToolOutput {
                    namespace: namespace.as_deref(),
                    tool_name,
                    text,
                }),
                _ => None,
            }
        }))
    }

    fn items(&self) -> Box<dyn Iterator<Item = &ResponseItem> + Send + '_> {
        Box::new(self.items_with_sources().map(|(item, _, _)| item))
    }

    fn items_with_metadata(
        &self,
    ) -> Box<dyn Iterator<Item = (&ResponseItem, Option<&CodexHarnessMetadata>)> + Send + '_> {
        Box::new(
            self.items_with_sources()
                .map(|(item, _, metadata)| (item, metadata)),
        )
    }
}

impl SharedConversationHistory {
    fn allows_additional_context(&self, item: &ResponseItemEnvelope) -> bool {
        self.guardian_include_additional_context
            || !item
                .metadata
                .as_ref()
                .is_some_and(|metadata| metadata.additional_context_tool_output)
    }

    fn items_with_sources(&self) -> impl Iterator<Item = SectionHistoryItem<'_>> + Send + '_ {
        self.items
            .iter()
            .filter(|envelope| self.allows_additional_context(envelope))
            .filter(|envelope| !is_guardian_context_message(&envelope.item))
            .filter(|envelope| !codex_guardian_context::is_inherited_manual_approval(envelope))
            .map(|envelope| {
                (
                    &envelope.item,
                    envelope
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.retained_source.as_ref()),
                    envelope.metadata.as_ref(),
                )
            })
    }
}

#[cfg(test)]
impl Default for ContextManager {
    fn default() -> Self {
        Self::new(
            codex_thread_context_ids_test_support::thread_context_ids(),
            /*retention*/ None,
        )
    }
}

impl ContextManager {
    pub(crate) fn context_ids(&self) -> &ThreadContextIds {
        &self.context_ids
    }

    pub(crate) fn new(context_ids: ThreadContextIds, retention: Option<MessageRetention>) -> Self {
        Self {
            guardian_evidence_changes: LiveGuardianEvidenceChanges::default(),
            context_ids,
            sampling: Default::default(),
            restored_through_sequence: 0,
            items: Arc::new(Vec::new()),
            review_history: None,
            review_budgeting: ContextBudgeting::Fixed,
            retained_context: Arc::new(RetainedContext::new(retention)),
            rejected_audio_file_ids: Arc::default(),
            file_audio_durations: Arc::default(),
            guardian_review_mode: GuardianContextMode::ThreadOwned,
            guardian_include_additional_context: Feature::GuardianIncludeAdditionalContext
                .default_enabled(),
            retain_inherited_user_messages: false,
            history_version: 0,
            reset_version: 0,
            user_message_revision: 0,
            guardian_review_context_revision: next_guardian_review_context_revision(),
            token_info: None,
            last_server_reported_usage_item_count: 0,
            last_model_output_item_count: None,
            reference_context_item: None,
            world_state_baseline: None,
        }
    }

    pub(crate) fn attach_guardian_evidence_changes(
        &mut self,
        evidence: Weak<crate::context::GuardianReviewEvidence>,
    ) {
        self.guardian_evidence_changes.0 = evidence;
    }

    pub(crate) fn guardian_revisions(&self) -> (u64, u64) {
        (
            self.user_message_revision,
            self.guardian_review_context_revision,
        )
    }

    pub(crate) fn conversation_history_snapshot(&self) -> Arc<dyn ConversationHistorySnapshot> {
        Arc::new(SharedConversationHistory {
            items: Arc::clone(&self.items),
            review_history: self.review_history.clone(),
            retained_context: Arc::clone(&self.retained_context),
            rejected_audio_file_ids: Arc::clone(&self.rejected_audio_file_ids),
            guardian_review_mode: self.guardian_review_mode,
            guardian_include_additional_context: self.guardian_include_additional_context,
            history_version: self.history_version,
            user_message_revision: self.user_message_revision,
            guardian_review_context_revision: self.guardian_review_context_revision,
        })
    }

    pub(crate) fn retained_context(&self) -> &RetainedContext {
        &self.retained_context
    }

    pub(crate) fn for_session(
        root_capabilities_restricted: bool,
        features: &ManagedFeatures,
        reuse_parent_compaction: bool,
        budgeting: ContextBudgeting,
        context_ids: ThreadContextIds,
        retention: Option<MessageRetention>,
    ) -> Self {
        let independent = !reuse_parent_compaction;
        Self {
            retain_inherited_user_messages: !root_capabilities_restricted,
            guardian_include_additional_context: features
                .enabled(Feature::GuardianIncludeAdditionalContext),
            guardian_review_mode: if independent {
                GuardianContextMode::Independent
            } else {
                GuardianContextMode::ThreadOwned
            },
            review_budgeting: budgeting,
            review_history: independent
                .then(|| TranscriptHistory::new(/*generation*/ 0, budgeting)),
            ..Self::new(context_ids, retention)
        }
    }

    pub(crate) fn reserve_input_order(&mut self) -> u64 {
        Arc::make_mut(&mut self.retained_context).reserve_order()
    }

    pub(crate) fn record_retained_context(&mut self, event: &RetainedContextEvent) -> bool {
        self.record_retained_context_for_persistence(&mut event.clone())
    }

    pub(crate) fn record_retained_context_for_persistence(
        &mut self,
        event: &mut RetainedContextEvent,
    ) -> bool {
        if !Arc::make_mut(&mut self.retained_context).record_and_capture(event, &self.context_ids) {
            return false;
        }
        match event {
            RetainedContextEvent::AcceptedFileAudio { .. } => {}
            RetainedContextEvent::VerifiedAnswer { .. } => {
                self.user_message_revision =
                    self.user_message_revision.saturating_add(/*rhs*/ 1);
            }
            RetainedContextEvent::DeliveredAssistantMessage { .. } => {
                self.guardian_review_context_revision = next_guardian_review_context_revision();
            }
        }
        self.guardian_evidence_changes.notify();
        true
    }

    /// Original checkpoint evidence, independent of the selected review window.
    pub(crate) fn guardian_history_items(
        &self,
    ) -> Option<Box<dyn Iterator<Item = &ResponseItem> + Send + '_>> {
        self.review_history.as_ref().map(SectionHistory::items)
    }

    pub(crate) fn guardian_history_checkpoint(&self) -> Option<GuardianHistoryCheckpoint> {
        self.review_history
            .as_ref()
            .map(TranscriptHistory::checkpoint)
    }

    pub(crate) fn restore_review_context(
        &mut self,
        retained_context: Option<&RetainedContext>,
        checkpoint: Option<&GuardianHistoryCheckpoint>,
        reviewer_compaction_hash: Option<&str>,
    ) {
        // A previously promoted checkpoint may have discarded the only complete transcript.
        // Unless independent review was explicitly selected, keep requiring parent context;
        // a compatibility failure must not turn
        // a partial model window into a legacy fallback. Migrating checkpoints keep a backup
        // and can expose retained facts independently of which transcript review uses.
        let requires_parent_context = checkpoint.is_none()
            && self.guardian_review_mode != GuardianContextMode::Independent
            && retained_context.is_some_and(|context| {
                !context.verified_answers_complete()
                    || context.ordered_entries().any(|(_, entry)| match entry {
                        RetainedContextEntry::VerifiedAnswer(_) => true,
                        RetainedContextEntry::UserMessage(message)
                        | RetainedContextEntry::AssistantMessage(message) => {
                            let source_role =
                                if matches!(entry, RetainedContextEntry::UserMessage(_)) {
                                    "user"
                                } else {
                                    "assistant"
                                };
                            !self.raw_items().any(|item| {
                                if item.id().map(codex_protocol::ResponseItemId::as_str)
                                    != message.message_id.as_deref()
                                    || item.turn_id().unwrap_or_default() != message.turn_id
                                {
                                    return false;
                                }
                                let ResponseItem::Message { role, content, .. } = item else {
                                    return false;
                                };
                                if role != source_role || is_guardian_context_message(item) {
                                    return false;
                                }
                                let text = content
                                    .iter()
                                    .filter_map(|content| match content {
                                        ContentItem::InputText { text }
                                        | ContentItem::OutputText { text, .. } => {
                                            Some(text.as_str())
                                        }
                                        _ => None,
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                if message.complete && text == message.text {
                                    return true;
                                }
                                guardian_truncate_text(&text, GUARDIAN_MAX_ROOT_MESSAGE_TOKENS).0
                                    == message.text
                            })
                        }
                    })
            });
        self.guardian_review_mode = if self.guardian_review_mode == GuardianContextMode::Independent
        {
            GuardianContextMode::Independent
        } else if requires_parent_context {
            GuardianContextMode::ThreadOwned
        } else {
            GuardianContextMode::for_checkpoint(&self.items, reviewer_compaction_hash)
        };
        self.restore_retained_context(retained_context);
        // Older retained checkpoints cleared oversized instructions. Recover their
        // bounded root excerpts before discarding the legacy source transcript.
        let items = &self.items;
        let retains_original_messages = self.retained_context.retains_original_user_messages();
        Arc::make_mut(&mut self.retained_context).recover_user_message_excerpts(|id| {
            // Prefer the backup over a compacted copy that retains the original ID.
            let original = checkpoint
                .into_iter()
                .flat_map(|checkpoint| checkpoint.0.iter().map(|entry| &entry.item))
                .chain(items.iter().map(|envelope| &envelope.item))
                .find(|item| item.id().is_some_and(|item_id| item_id.as_str() == id));
            let Some(TurnItem::UserMessage(original)) = original.and_then(parse_turn_item) else {
                return None;
            };
            let text = original.message();
            Some(if retains_original_messages {
                text
            } else {
                guardian_truncate_text(&text, GUARDIAN_MAX_ROOT_MESSAGE_TOKENS).0
            })
        });
        let retain_legacy_authorization = self.retain_inherited_user_messages
            && self.retained_context.has_missing_user_messages()
            && (checkpoint.is_some()
                // A text checkpoint can predate both retained facts and Guardian backups.
                // Preserve its surviving instructions without treating an opaque checkpoint's
                // partial model window as a complete compatibility transcript.
                || codex_history::CompactionCheckpoint::latest(&self.items).is_none());
        if self.guardian_review_mode == GuardianContextMode::ThreadOwned
            && !retain_legacy_authorization
        {
            self.review_history = None;
            return;
        }
        let generation = self
            .review_history
            .as_ref()
            .map_or(self.history_version, TranscriptHistory::generation)
            .saturating_add(1);
        let mut history = TranscriptHistory::new(generation, self.review_budgeting);
        if let Some(checkpoint) = checkpoint {
            history.reset(checkpoint.0.iter());
        } else {
            // Old checkpoints may predate independent capture. Start with the surviving
            // raw window; retained instructions/answers still report their own omissions.
            // Subsequent checkpoints persist this bounded transcript across compaction.
            history.reset(
                self.annotated_items()
                    .iter()
                    .filter(|entry| !is_guardian_context_message(&entry.item)),
            );
        }
        self.review_history = Some(history);
        if self.guardian_review_mode == GuardianContextMode::ThreadOwned
            && !self.has_legacy_user_messages()
        {
            self.review_history = None;
        }
    }

    pub(crate) fn token_info(&self) -> Option<TokenUsageInfo> {
        self.token_info.clone()
    }

    pub(crate) fn set_token_info(&mut self, info: Option<TokenUsageInfo>) {
        self.token_info = info;
    }

    /// Install a context count together with the history it covers.
    pub(crate) fn set_token_info_with_boundary(
        &mut self,
        info: Option<TokenUsageInfo>,
        covered_item_count: usize,
    ) {
        self.last_server_reported_usage_item_count = covered_item_count;
        self.token_info = info;
    }

    pub(crate) fn set_reference_context_item(&mut self, item: Option<TurnContextItem>) {
        self.reference_context_item = item;
    }

    pub(crate) fn reference_context_item(&self) -> Option<TurnContextItem> {
        self.reference_context_item_ref().cloned()
    }

    pub(crate) fn reference_context_item_ref(&self) -> Option<&TurnContextItem> {
        self.reference_context_item.as_ref()
    }

    pub(crate) fn render_input_world_state(
        &self,
        section: impl WorldStateSection,
    ) -> (
        WorldStateSnapshot,
        Vec<WorldStateUpdate>,
        Option<WorldStateItem>,
    ) {
        let (snapshot, updates) = WorldState::render_section(
            section,
            self.world_state_baseline.as_ref(),
            self.raw_items(),
        );
        let rollout_item = self.world_state_item(&snapshot);
        (snapshot, updates, rollout_item)
    }

    pub(crate) fn render_step_world_state(
        &self,
        world_state: &WorldState,
    ) -> (
        WorldStateSnapshot,
        Vec<WorldStateUpdate>,
        Option<WorldStateItem>,
    ) {
        let (mut snapshot, fragments) =
            world_state.render_history_diff(self.world_state_baseline.as_ref(), self.raw_items());
        if let Some(previous) = &self.world_state_baseline {
            snapshot.retain_input_context(previous);
        }
        let rollout_item = self.world_state_item(&snapshot);
        (snapshot, fragments, rollout_item)
    }

    fn world_state_item(&self, snapshot: &WorldStateSnapshot) -> Option<WorldStateItem> {
        self.world_state_baseline.as_ref().map_or_else(
            || Some(WorldStateItem::full(snapshot.clone().into_object())),
            |previous| {
                snapshot
                    .merge_patch_from(previous)
                    .map(WorldStateItem::patch)
            },
        )
    }

    pub(crate) fn set_world_state_baseline(&mut self, snapshot: WorldStateSnapshot) {
        self.world_state_baseline = Some(snapshot);
    }

    pub(crate) fn world_state_baseline(&self) -> Option<&WorldStateSnapshot> {
        self.world_state_baseline.as_ref()
    }

    pub(crate) fn world_state_checkpoint(&self) -> Option<WorldStateItem> {
        self.world_state_baseline
            .clone()
            .map(|snapshot| WorldStateItem::full(snapshot.into_object()))
    }

    pub(crate) fn set_token_usage_full(&mut self, context_window: i64) {
        match &mut self.token_info {
            Some(info) => info.fill_to_context_window(context_window),
            None => {
                self.token_info = Some(TokenUsageInfo::full_context_window(context_window));
            }
        }
    }

    /// `items` is ordered from oldest to newest.
    pub(crate) fn record_items<I>(&mut self, items: I, policy: TruncationPolicy)
    where
        I: IntoIterator,
        I::Item: Deref<Target = ResponseItem>,
    {
        for item in items {
            self.record_item_with_metadata(&item, /*metadata*/ None, policy);
        }
    }

    /// Records output and annotates the original envelopes with captured provenance.
    /// Tool output truncation applies only to live history, preserving full rollout payloads.
    pub(crate) fn record_annotated_items(
        &mut self,
        items: &mut [ResponseItemEnvelope],
        policy: TruncationPolicy,
    ) {
        for envelope in items {
            self.sampling.record(envelope);
            if self
                .retained_context
                .elastic_assistant_record_bytes()
                .is_some()
                && let Some((message, _)) =
                    self.retained_direct_delivery(&envelope.item, envelope.metadata.as_ref())
                && !message.complete
            {
                let metadata = envelope.metadata.get_or_insert_default();
                metadata.delivered_assistant_message = None;
                metadata.delivered_assistant_message_incomplete = true;
            }
            if let Some(source) =
                self.record_item_with_metadata(&envelope.item, envelope.metadata.as_ref(), policy)
            {
                envelope.metadata.get_or_insert_default().retained_source = Some(source);
            }
        }
    }

    /// Reserves the item's sampling sequence before a durable acceptance attempt.
    pub(crate) fn prepare_item_sampling(&mut self, envelope: &mut ResponseItemEnvelope) {
        self.sampling.record(envelope);
    }

    /// Capture a realtime input's retained provenance without copying or appending model history.
    pub(crate) fn stage_realtime_input(
        &mut self,
        envelope: &mut ResponseItemEnvelope,
    ) -> Arc<RetainedContext> {
        let original_context = Arc::clone(&self.retained_context);
        let original_revision = self.user_message_revision;
        let captured = self.record_retained_message(
            &envelope.item,
            envelope.metadata.as_ref(),
            user_authorization::RetainedMessageSource::Original,
        );
        if let Some(source) = envelope
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.retained_source.as_ref())
        {
            if captured.as_ref().is_some_and(|captured| {
                captured.id == source.id && captured.complete == source.complete
            }) {
                Arc::make_mut(&mut self.retained_context).restore_source_revision(source);
            }
        } else if let Some(source) = captured {
            envelope.metadata.get_or_insert_default().retained_source = Some(source);
        }
        self.user_message_revision = original_revision;
        std::mem::replace(&mut self.retained_context, original_context)
    }

    /// Install staged provenance and append the accepted input only after its seal succeeds.
    pub(crate) fn record_sealed_realtime_input(
        &mut self,
        envelope: &ResponseItemEnvelope,
        retained_context: Arc<RetainedContext>,
        policy: TruncationPolicy,
    ) {
        self.retained_context = retained_context;
        self.replay_annotated_item(envelope, policy);
    }

    /// Replays persisted originals without assigning new identities to known versions.
    pub(crate) fn replay_annotated_item(
        &mut self,
        envelope: &ResponseItemEnvelope,
        policy: TruncationPolicy,
    ) {
        let captured =
            self.record_item_with_metadata(&envelope.item, envelope.metadata.as_ref(), policy);
        if let Some(source) = envelope
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.retained_source.as_ref())
            && captured.as_ref().is_some_and(|captured| {
                captured.id == source.id && captured.complete == source.complete
            })
            && Arc::make_mut(&mut self.retained_context).restore_source_revision(source)
            && let Some(recorded) = Arc::make_mut(&mut self.items).last_mut()
        {
            recorded.metadata.get_or_insert_default().retained_source = Some(source.clone());
        }
    }

    fn record_item_with_metadata(
        &mut self,
        item: &ResponseItem,
        metadata: Option<&CodexHarnessMetadata>,
        policy: TruncationPolicy,
    ) -> Option<codex_history::RetainedSource> {
        if !is_api_message(item, metadata) {
            return None;
        }
        let mut processed = ResponseItemEnvelope {
            item: item.clone(),
            metadata: metadata.cloned(),
        };
        self.sampling.record(&mut processed);
        if let ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } = &mut processed.item
            && !metadata.is_some_and(|metadata| metadata.tool_audio_budget_applied)
        {
            // The override already includes the tool's serialization allowance.
            let policy = metadata
                .and_then(|metadata| metadata.history_truncation_token_limit)
                .map(TruncationPolicy::Tokens)
                .unwrap_or_else(|| with_serialization_allowance(policy));
            truncate_function_output_payload(output, policy, estimate_tool_audio_tokens);
        }
        if let Some(review_history) = &mut self.review_history
            && !is_guardian_context_message(item)
        {
            review_history.record(&processed);
        }
        if let Some(metadata) = metadata
            && Arc::make_mut(&mut self.retained_context).record_sender_user_messages(metadata)
        {
            self.user_message_revision = self.user_message_revision.saturating_add(1);
        }
        let source = self.record_retained_message(
            item,
            metadata,
            user_authorization::RetainedMessageSource::Original,
        );
        if let Some(source) = &source {
            processed.metadata.get_or_insert_default().retained_source = Some(source.clone());
        }
        if is_model_generated_item(&processed.item) {
            self.last_model_output_item_count = Some(self.items.len() + 1);
        }
        Arc::make_mut(&mut self.items).push(processed);
        self.guardian_evidence_changes.notify();
        source
    }

    /// Returns the history prepared for sending to the model. This applies a proper
    /// normalization and drops un-suited items. Unsupported image and audio content
    /// is stripped from messages and tool outputs according to `input_modalities`.
    /// Unavailable file images and tool audio are replaced with text placeholders.
    pub(crate) async fn for_prompt(
        self,
        input_modalities: &[InputModality],
        image_store: &dyn AttachmentStore,
    ) -> Vec<ResponseItem> {
        self.for_prompt_annotated(input_modalities, image_store)
            .await
            .into_iter()
            .map(ResponseItemEnvelope::into_item)
            .collect()
    }

    /// Returns normalized history envelopes for internal consumers that must retain metadata.
    pub(crate) async fn for_prompt_annotated(
        mut self,
        input_modalities: &[InputModality],
        image_store: &dyn AttachmentStore,
    ) -> Vec<ResponseItemEnvelope> {
        self.normalize_history(input_modalities);
        replace_unresolvable_media_files(
            Arc::make_mut(&mut self.items)
                .iter_mut()
                .map(|envelope| &mut envelope.item),
            image_store,
        )
        .await;
        self.project_file_audio_for_prompt();
        Arc::unwrap_or_clone(self.items)
    }

    /// Applies the file-audio request projection to a normalized snapshot whose
    /// remaining preparation is performed by another request path.
    pub(crate) fn project_file_audio_for_prompt(&mut self) {
        if self.rejected_audio_file_ids.is_empty() {
            return;
        }
        rejected_audio::project_file_audio(
            Arc::make_mut(&mut self.items),
            &self.rejected_audio_file_ids,
        );
    }

    /// Iterates over raw response items without exposing their history envelopes.
    pub(crate) fn raw_items(
        &self,
    ) -> impl Clone + ExactSizeIterator<Item = &ResponseItem> + DoubleEndedIterator {
        self.items.iter().map(|envelope| &envelope.item)
    }

    pub(crate) fn has_tool_declarations(&self) -> bool {
        self.raw_items()
            .any(|item| matches!(item, ResponseItem::AdditionalTools { .. }))
    }

    /// Returns annotated history items without cloning their response payloads.
    pub(crate) fn annotated_items(&self) -> &[ResponseItemEnvelope] {
        &self.items
    }

    pub(crate) fn extend_rejected_audio_file_ids(&mut self, ids: impl IntoIterator<Item = String>) {
        let mut ids = ids.into_iter().peekable();
        if ids.peek().is_none() {
            return;
        }
        let rejected = Arc::make_mut(&mut self.rejected_audio_file_ids);
        let previous_len = rejected.len();
        rejected.extend(ids);
        if rejected.len() != previous_len {
            if let Some(review_history) = &mut self.review_history {
                review_history.invalidate_projection();
            }
            self.history_version = self.history_version.saturating_add(1);
            self.guardian_review_context_revision = next_guardian_review_context_revision();
            self.guardian_evidence_changes.notify();
        }
    }

    pub(crate) fn rejected_audio_file_ids(&self) -> Arc<BTreeSet<String>> {
        Arc::clone(&self.rejected_audio_file_ids)
    }

    /// Restores durable rejection facts from a checkpoint and subsequent failed turns.
    pub(crate) fn restore_rejected_audio_file_ids(&mut self, rejected: BTreeSet<String>) {
        self.rejected_audio_file_ids = Arc::new(rejected);
    }

    /// Returns annotated history items and consumes the snapshot.
    pub(crate) fn into_annotated_items(self) -> Vec<ResponseItemEnvelope> {
        Arc::unwrap_or_clone(self.into_shared_annotated_items())
    }

    /// Keeps shared response items while releasing the snapshot's unrelated metadata.
    pub(crate) fn into_shared_annotated_items(self) -> Arc<Vec<ResponseItemEnvelope>> {
        self.items
    }

    /// Appends and late duration lookups can change an audio plan without
    /// advancing the rewrite generation. Both buffers are copy-on-write.
    pub(crate) fn same_audio_input(&self, snapshot: &Self) -> bool {
        self.history_version == snapshot.history_version
            && Arc::ptr_eq(&self.items, &snapshot.items)
            && Arc::ptr_eq(&self.file_audio_durations, &snapshot.file_audio_durations)
    }

    pub(crate) fn history_version(&self) -> u64 {
        self.history_version
    }

    pub(crate) fn input_sequence(&self) -> u64 {
        self.sampling.last_sequence
    }

    pub(crate) fn checkpoint_sampling(&mut self, items: &mut [ResponseItemEnvelope]) {
        self.sampling.checkpoint(items);
    }

    // Estimate token usage using byte-based heuristics from the truncation helpers.
    // This is a coarse lower bound, not a tokenizer-accurate count.
    pub(crate) fn estimate_token_count(&self, turn_context: &TurnContext) -> Option<i64> {
        let model_info = &turn_context.model_info();
        let base_instructions = BaseInstructions {
            text: render_model_instructions(model_info),
            provenance: None,
        };
        self.estimate_token_count_with_base_instructions(&base_instructions)
    }

    pub(crate) fn estimate_token_count_with_base_instructions(
        &self,
        base_instructions: &BaseInstructions,
    ) -> Option<i64> {
        // Incremental windows supply instructions through history, including an empty base.
        let has_recorded_instructions = self.has_tool_declarations()
            || self
                .raw_items()
                .any(|item| BaseInstructionsFragment::text_from_item(item).is_some());
        let base_tokens = if has_recorded_instructions {
            0
        } else {
            i64::try_from(approx_token_count(&base_instructions.text)).unwrap_or(i64::MAX)
        };

        let items_tokens = self
            .items
            .iter()
            .map(|envelope| {
                estimate_item_token_count_with_audio(&envelope.item, &self.file_audio_durations)
            })
            .fold(0i64, i64::saturating_add);

        Some(base_tokens.saturating_add(items_tokens))
    }

    pub(crate) fn remove_first_item(&mut self) {
        if !self.items.is_empty() {
            // Remove the oldest item (front of the list). Items are ordered from
            // oldest → newest, so index 0 is the first entry recorded.
            let items = Arc::make_mut(&mut self.items);
            let removed = items.remove(0);
            // If the removed item participates in a call/output pair, also remove
            // its corresponding counterpart to keep the invariants intact without
            // running a full normalization pass.
            normalize::remove_corresponding_for(items, &removed.item);
            self.reset_last_usage_boundary();
            self.world_state_baseline = None;
        }
    }

    #[cfg(test)]
    pub(crate) fn replace(&mut self, items: Vec<ResponseItem>) {
        self.replace_annotated(items.into_iter().map(ResponseItemEnvelope::new).collect());
    }

    pub(crate) fn replace_annotated(&mut self, mut items: Vec<ResponseItemEnvelope>) {
        self.sampling = super::sampling::SamplingProgress::restore(&mut items);
        self.restored_through_sequence = self
            .restored_through_sequence
            .min(self.sampling.last_sequence);
        self.retained_context = Arc::new(self.retained_context.empty_with_same_limits());
        self.user_message_revision = self.user_message_revision.saturating_add(1);
        if let Some(review_history) = &mut self.review_history {
            review_history.reset(
                items
                    .iter()
                    .filter(|entry| !is_guardian_context_message(&entry.item)),
            );
        }
        self.items = Arc::new(items);
        self.reset_last_usage_boundary();
        self.history_version = self.history_version.saturating_add(1);
        self.reset_version = self.history_version;
        self.world_state_baseline = None;
        self.guardian_evidence_changes.notify();
    }

    /// Returns whether compaction changed Guardian's evidence policy, invalidating older reviews.
    pub(crate) fn replace_compacted(
        &mut self,
        items: Vec<ResponseItemEnvelope>,
        reviewer_compaction_hash: Option<&str>,
    ) -> bool {
        let promoted = self.guardian_review_mode == GuardianContextMode::Legacy
            && GuardianContextMode::for_checkpoint(&items, reviewer_compaction_hash)
                == GuardianContextMode::ThreadOwned;
        if promoted {
            self.guardian_review_mode = GuardianContextMode::ThreadOwned;
            self.user_message_revision = self.user_message_revision.saturating_add(/*rhs*/ 1);
        }
        if self.guardian_review_mode == GuardianContextMode::ThreadOwned
            && (!self.retain_inherited_user_messages
                || !self.retained_context.has_missing_user_messages()
                || !self.has_legacy_user_messages())
        {
            self.review_history = None;
        }
        if self.guardian_review_mode == GuardianContextMode::Legacy && self.review_history.is_none()
        {
            let mut retained = TranscriptHistory::new(
                self.history_version.saturating_add(1),
                self.review_budgeting,
            );
            for item in self
                .annotated_items()
                .iter()
                .filter(|entry| !is_guardian_context_message(&entry.item))
            {
                retained.record(item);
            }
            self.review_history = Some(retained);
        }
        self.items = Arc::new(items);
        self.reset_last_usage_boundary();
        self.history_version = self.history_version.saturating_add(1);
        if promoted {
            self.reset_version = self.history_version;
        }
        self.world_state_baseline = None;
        self.guardian_evidence_changes.notify();
        promoted
    }

    /// Drop the last `num_turns` instruction turns from this history.
    ///
    /// Instruction turns are history messages that should behave like a new prompt boundary:
    /// ordinary user messages and structured assistant inter-agent instructions.
    ///
    /// Used only to replay historical rollback markers when reconstructing a saved rollout:
    /// - `num_turns == 0` is a no-op
    /// - if there are no user turns, this is a no-op
    /// - if `num_turns` exceeds the number of user turns, all user turns are dropped while
    ///   preserving any items that occurred before the first user message.
    ///
    /// If rollback trims a pre-turn developer message that mixes contextual fragments with
    /// persistent developer text from `build_initial_context`, this also clears
    /// `reference_context_item`. The surviving history no longer contains the full bundle that
    /// established the prior baseline, so future turns must fall back to full reinjection instead
    /// of diffing against stale state.
    pub(crate) fn drop_last_n_user_turns(&mut self, num_turns: u32) {
        if num_turns == 0 {
            return;
        }

        let snapshot = self.items.clone();
        let user_positions = user_message_positions(&snapshot);
        let Some(&first_instruction_turn_idx) = user_positions.first() else {
            let retained_context = Arc::clone(&self.retained_context);
            self.replace_annotated(Arc::unwrap_or_clone(snapshot));
            self.retained_context = retained_context;
            return;
        };

        let n_from_end = usize::try_from(num_turns).unwrap_or(usize::MAX);
        let mut cut_idx = if n_from_end >= user_positions.len() {
            first_instruction_turn_idx
        } else {
            user_positions[user_positions.len() - n_from_end]
        };

        let first_removed_message_id = snapshot[cut_idx]
            .id()
            .map(codex_protocol::ResponseItemId::as_str);
        let source = RetainedInputSource::from(snapshot[cut_idx].metadata.as_ref());
        let mut review_history = self.review_history.take();
        if let Some(history) = &mut review_history {
            history.truncate_before(&snapshot[cut_idx]);
        }

        cut_idx =
            self.trim_pre_turn_context_updates(&snapshot, first_instruction_turn_idx, cut_idx);

        // Apply the same acceptance boundary to the parent model window. The independent
        // transcript owns its rollback provenance even after this window is compacted.
        let mut retained_items = snapshot[..cut_idx]
            .iter()
            .filter(|envelope| {
                !source.acceptance_order().is_some_and(|boundary| {
                    (matches!(&envelope.item, ResponseItem::Message { role, .. } if role == "assistant")
                        || matches!(&envelope.item, ResponseItem::FunctionCall { .. }))
                        && RetainedInputSource::from(envelope.metadata.as_ref())
                            .acceptance_order().is_some_and(|order| order >= boundary)
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        if cut_idx == first_instruction_turn_idx
            && let Some(first_turn_id) = snapshot[first_instruction_turn_idx].turn_id()
        {
            retained_items.retain_mut(|item| {
                if item.turn_id() == Some(first_turn_id)
                    && matches!(&item.item, ResponseItem::Message { role, .. } if role == "developer")
                {
                    let Some(mut content) = to_annotated_content(&mut item.item) else {
                        return false;
                    };
                    content.retain(|content| {
                        // Rebuild these from the next step's model and effort after rollback.
                        !matches!(
                            content.content(),
                            ContentItem::InputText { text }
                                if ModelSwitchInstructions::matches_text(text)
                                    || PersistentModeState::matches_text(text)
                        )
                    });
                    !content.is_empty() && set_annotated_content(&mut item.item, content).is_some()
                } else {
                    true
                }
            });
        }

        let mut retained_context = Arc::clone(&self.retained_context);
        let removed_turns = snapshot[cut_idx..]
            .iter()
            .filter_map(|item| item.turn_id())
            .collect::<Vec<_>>();
        // Old checkpoints lack an accepted-input boundary. Their answers still follow
        // the original source calls, even after the capture opt-out has been retired.
        if source == RetainedInputSource::Inherited
            || source.acceptance_order().is_some()
            || retained_context
                .ordered_entries()
                .any(|(_, entry)| matches!(entry, RetainedContextEntry::UserMessage(_)))
        {
            Arc::make_mut(&mut retained_context).rollback(
                &removed_turns,
                first_removed_message_id,
                source,
            );
        } else {
            Arc::make_mut(&mut retained_context).retain_answers(|answer| {
                // Legacy answers follow their original call, not later steers in the same turn.
                if let Some(source_index) = snapshot.iter().rposition(|item| {
                    item.turn_id() == Some(answer.turn_id.as_str())
                        && matches!(&item.item, ResponseItem::FunctionCall { call_id, .. }
                            if call_id == &answer.call_id)
                }) {
                    return source_index < cut_idx;
                }
                !removed_turns.contains(&answer.turn_id.as_str())
            });
        }
        self.replace_annotated(retained_items);
        self.retained_context = retained_context;
        self.review_history = review_history;
    }

    pub(crate) fn update_token_info(
        &mut self,
        usage: &TokenUsage,
        model_context_window: Option<i64>,
        includes_reasoning: bool,
        input_item_count: usize,
    ) {
        let info = TokenUsageInfo::new_or_append(
            &self.token_info,
            usage,
            includes_reasoning,
            model_context_window,
        );
        let covered_item_count = self
            .last_model_output_item_count
            .unwrap_or(0)
            .max(input_item_count);
        tracing::debug!(
            target: "codex_core::history_item_count",
            history_items = self.items.len(),
            input_items = input_item_count,
            covered_items = covered_item_count,
            unreported_items = self.items.len().saturating_sub(covered_item_count),
            "context history item counts"
        );
        self.set_token_info_with_boundary(Some(info), covered_item_count);
    }

    /// Align the context count after history changes or buffered model output is committed.
    pub(crate) fn reset_last_usage_boundary(&mut self) {
        self.last_model_output_item_count = self
            .items
            .iter()
            .rposition(|envelope| is_model_generated_item(&envelope.item))
            .map(|index| index + 1);
        self.last_server_reported_usage_item_count = self
            .last_model_output_item_count
            .unwrap_or(self.items.len());
    }

    fn get_non_last_reasoning_items_tokens(&self) -> i64 {
        // Get reasoning items excluding all the ones after the last instruction boundary.
        let Some(last_user_index) = self.items.iter().rposition(is_instruction_turn_boundary)
        else {
            return 0;
        };

        self.items
            .iter()
            // Reasoning after the usage boundary is already included in the tail estimate.
            .take(last_user_index.min(self.last_server_reported_usage_item_count))
            .filter(|envelope| {
                matches!(
                    &envelope.item,
                    ResponseItem::Reasoning {
                        encrypted_content: Some(_),
                        ..
                    }
                )
            })
            .map(|envelope| {
                estimate_item_token_count_with_audio(&envelope.item, &self.file_audio_durations)
            })
            .fold(0i64, i64::saturating_add)
    }

    // Keep failed or usage-less output in the estimate until a usable count covers it.
    fn items_since_last_usage(
        &self,
    ) -> impl Clone + ExactSizeIterator<Item = &ResponseItem> + DoubleEndedIterator {
        self.items[self.last_server_reported_usage_item_count..]
            .iter()
            .map(|envelope| &envelope.item)
    }

    pub(crate) fn get_total_token_usage(&self) -> i64 {
        let last_tokens = self
            .token_info
            .as_ref()
            .map(|info| info.last_token_usage.total_tokens)
            .unwrap_or(0);
        let unreported_tokens = self.estimated_tokens_since_last_usage();
        if self
            .token_info
            .as_ref()
            .is_some_and(|info| info.last_usage_includes_reasoning == Some(true))
        {
            last_tokens.saturating_add(unreported_tokens)
        } else {
            last_tokens
                .saturating_add(self.get_non_last_reasoning_items_tokens())
                .saturating_add(unreported_tokens)
        }
    }

    pub(crate) fn estimated_tokens_since_last_usage(&self) -> i64 {
        self.items_since_last_usage()
            .map(|item| estimate_item_token_count_with_audio(item, &self.file_audio_durations))
            .fold(0i64, i64::saturating_add)
    }

    /// This function enforces a couple of invariants on the in-memory history:
    /// 1. every call (function/custom) has a corresponding output entry
    /// 2. every output has a corresponding call entry or names an external tool event
    /// 3. unsupported image and audio content is stripped from messages and tool outputs
    pub(crate) fn normalize_history(&mut self, input_modalities: &[InputModality]) {
        let items = Arc::make_mut(&mut self.items);

        // all function/tool calls must have a corresponding output
        normalize::ensure_call_outputs_present(items, self.restored_through_sequence);

        // Paired outputs must have a corresponding call; named external outputs stand alone.
        normalize::remove_orphan_outputs(items);

        // strip images when model does not support them
        normalize::strip_images_when_unsupported(input_modalities, items);

        // strip audio when model does not support it
        normalize::strip_audio_when_unsupported(input_modalities, items);

        self.last_model_output_item_count = items
            .iter()
            .rposition(|envelope| is_model_generated_item(&envelope.item))
            .map(|index| index + 1);
    }

    /// Walk backward from a rollback cut and trim contiguous pre-turn context-update items.
    ///
    /// Returns the adjusted cut index after removing contextual developer/user items immediately
    /// above the rolled-back turn boundary.
    ///
    /// `first_instruction_turn_idx` is the earliest rollback-eligible instruction-turn boundary
    /// in `snapshot`; the trim walk never crosses it so any session-prefix items that predate the
    /// first real turn survive rollback.
    ///
    /// `cut_idx` is the tentative slice boundary after dropping the requested number of
    /// instruction turns, before stripping contextual pre-turn items that sit immediately above
    /// that boundary.
    ///
    /// If any trimmed developer message was a mixed `build_initial_context` bundle containing both
    /// rollback-trimmable contextual fragments and persistent developer text, this also clears the
    /// stored `reference_context_item` baseline so the next real turn falls back to full
    /// reinjection.
    fn trim_pre_turn_context_updates(
        &mut self,
        snapshot: &[ResponseItemEnvelope],
        first_instruction_turn_idx: usize,
        mut cut_idx: usize,
    ) -> usize {
        while cut_idx > first_instruction_turn_idx {
            let previous = &snapshot[cut_idx - 1];
            if previous
                .metadata
                .as_ref()
                .is_some_and(|metadata| metadata.realtime_session_end_input)
            {
                break;
            }
            match &previous.item {
                ResponseItem::Message {
                    role,
                    content,
                    internal_chat_message_metadata_passthrough,
                    ..
                } if role == "developer" => {
                    let kinds = internal_chat_message_metadata_passthrough
                        .as_ref()
                        .and_then(|metadata| metadata.content_item_kinds.as_deref())
                        .unwrap_or_default();
                    let contextual_count = contextual_dev_fragments(content, kinds)
                        .filter(|matched| *matched)
                        .count();
                    if contextual_count == 0 {
                        break;
                    }
                    if contextual_count < content.len() {
                        // Mixed `build_initial_context` bundles are not reconstructible from
                        // steady-state diffs once trimmed, so the next real turn must fully
                        // reinject context instead of diffing against a stale baseline.
                        self.reference_context_item = None;
                    }
                    cut_idx -= 1;
                }
                ResponseItem::Message { role, content, .. }
                    if role == "user" && is_contextual_user_message_content(content) =>
                {
                    cut_idx -= 1;
                }
                _ => break,
            }
        }
        cut_idx
    }
}

/// Configuration updates and internal system messages require harness provenance.
fn is_api_message(message: &ResponseItem, metadata: Option<&CodexHarnessMetadata>) -> bool {
    match message {
        ResponseItem::Message { role, .. } => role.as_str() != "system",
        ResponseItem::ConfigurationUpdate { .. } => {
            metadata.is_some_and(|metadata| metadata.harness_authored_configuration)
        }
        ResponseItem::AdditionalTools { .. }
        | ResponseItem::AgentMessage { .. }
        | ResponseItem::FunctionCallOutput { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::CustomToolCallOutput { .. }
        | ResponseItem::LocalShellCall { .. }
        | ResponseItem::Reasoning { .. }
        | ResponseItem::WebSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::Compaction { .. }
        | ResponseItem::ContextCompaction { .. } => true,
        ResponseItem::CompactionTrigger { .. } => false,
        ResponseItem::Other => false,
    }
}

fn estimate_reasoning_length(encoded_len: usize) -> usize {
    encoded_len
        .saturating_mul(3)
        .checked_div(4)
        .unwrap_or(0)
        .saturating_sub(650)
}

fn estimate_encrypted_function_output_length(encoded_len: usize) -> usize {
    encoded_len.saturating_mul(9).div_ceil(16)
}

/// Returns the same coarse, model-visible token estimate used for full history estimates.
///
/// Counts content directly, excluding transport IDs, metadata, and outer JSON escaping.
/// Original-detail file images use the maximum patch count.
pub(crate) fn estimate_item_token_count(item: &ResponseItem) -> i64 {
    estimate_item_token_count_with_audio(item, &FileAudioDurations::default())
}

pub(crate) fn estimate_item_token_count_with_audio(
    item: &ResponseItem,
    audio_durations: &FileAudioDurations,
) -> i64 {
    approx_tokens_from_byte_count_i64(estimate_response_item_model_visible_bytes(
        item,
        audio_durations,
    ))
}

/// Approximate model-visible byte cost for one image input.
///
/// The estimator later converts bytes to tokens using a 4-bytes/token heuristic
/// with ceiling division, so 7,373 bytes maps to approximately 1,844 tokens.
const RESIZED_IMAGE_BYTES_ESTIMATE: i64 = 7373;
// See https://platform.openai.com/docs/guides/images-vision#calculating-costs.
// Use a direct 32px patch count only for `detail: "original"`;
// all other image inputs continue to use `RESIZED_IMAGE_BYTES_ESTIMATE`.
const ORIGINAL_IMAGE_PATCH_SIZE: u32 = 32;
// See https://platform.openai.com/docs/guides/images-vision#model-sizing-behavior.
// Keep this hard-coded for now; move it into model capabilities if the patch
// budget starts changing often across model releases.
const ORIGINAL_IMAGE_MAX_PATCHES: usize = 10_000;
const ORIGINAL_IMAGE_ESTIMATE_CACHE_SIZE: usize = 32;

type OriginalImageEstimateCache = BlockingLruCache<[u8; 20], Arc<OnceLock<Option<i64>>>>;

static ORIGINAL_IMAGE_ESTIMATE_CACHE: LazyLock<OriginalImageEstimateCache> = LazyLock::new(|| {
    BlockingLruCache::new(
        NonZeroUsize::new(ORIGINAL_IMAGE_ESTIMATE_CACHE_SIZE).unwrap_or(NonZeroUsize::MIN),
    )
});

fn estimate_response_item_model_visible_bytes(
    item: &ResponseItem,
    audio_durations: &FileAudioDurations,
) -> i64 {
    match item {
        ResponseItem::Message { content, .. } => content
            .iter()
            .map(|part| match part {
                ContentItem::InputText { text } | ContentItem::OutputText { text, .. } => {
                    text_bytes(text)
                }
                ContentItem::InputImage { image, detail } => {
                    estimate_image_reference_bytes(image, *detail)
                }
                ContentItem::InputAudio { audio } => {
                    estimate_audio_reference_bytes(audio, audio_durations)
                }
            })
            .fold(0i64, i64::saturating_add),
        ResponseItem::AgentMessage {
            author,
            recipient,
            content,
            ..
        } => content
            .iter()
            .map(|part| match part {
                AgentMessageInputContent::InputText { text } => text_bytes(text),
                AgentMessageInputContent::EncryptedContent { encrypted_content } => i64::try_from(
                    estimate_encrypted_function_output_length(encrypted_content.len()),
                )
                .unwrap_or(i64::MAX),
            })
            .fold(
                text_bytes(author).saturating_add(text_bytes(recipient)),
                i64::saturating_add,
            ),
        ResponseItem::Reasoning {
            encrypted_content: Some(content),
            ..
        } => i64::try_from(estimate_reasoning_length(content.len())).unwrap_or(i64::MAX),
        ResponseItem::Compaction {
            encrypted_content: content,
            ..
        }
        | ResponseItem::ContextCompaction {
            encrypted_content: Some(content),
            ..
        } => i64::try_from(
            codex_protocol::protocol::estimate_compaction_content_length(content.len()),
        )
        .unwrap_or(i64::MAX),
        ResponseItem::FunctionCall {
            name,
            namespace,
            arguments: input,
            ..
        }
        | ResponseItem::CustomToolCall {
            name,
            namespace,
            input,
            ..
        } => text_bytes(name)
            .saturating_add(text_bytes(
                namespace.as_deref().unwrap_or(DEFAULT_FUNCTION_NAMESPACE),
            ))
            .saturating_add(text_bytes(input)),
        ResponseItem::FunctionCallOutput {
            call_id,
            name,
            namespace,
            output,
            ..
        } => estimate_function_output_bytes(&output.body, audio_durations)
            .saturating_add(text_bytes(call_id.as_deref().unwrap_or_default()))
            .saturating_add(text_bytes(name.as_deref().unwrap_or_default()))
            .saturating_add(text_bytes(namespace.as_deref().unwrap_or_default())),
        ResponseItem::CustomToolCallOutput {
            call_id,
            name,
            output,
            ..
        } => estimate_function_output_bytes(&output.body, audio_durations)
            .saturating_add(text_bytes(call_id))
            .saturating_add(text_bytes(name.as_deref().unwrap_or_default())),
        // These payloads are themselves JSON arguments, rather than transport envelopes
        // around text. Keep their JSON syntax in the estimate.
        ResponseItem::AdditionalTools { tools, .. } => json_content_bytes(tools),
        ResponseItem::ToolSearchCall { arguments, .. } => json_content_bytes(arguments),
        ResponseItem::ToolSearchOutput { tools, .. } => json_content_bytes(tools),
        ResponseItem::LocalShellCall { action, .. } => json_content_bytes(action),
        ResponseItem::WebSearchCall { action, .. } => {
            action.as_ref().map(json_content_bytes).unwrap_or_default()
        }
        ResponseItem::ImageGenerationCall {
            revised_prompt,
            result,
            ..
        } => text_bytes(revised_prompt.as_deref().unwrap_or_default()).saturating_add(
            if result.is_empty() {
                0
            } else {
                RESIZED_IMAGE_BYTES_ESTIMATE
            },
        ),
        ResponseItem::ContextCompaction {
            encrypted_content: None,
            ..
        } => 0,
        // Plaintext reasoning is excluded from replay accounting.
        ResponseItem::Reasoning {
            encrypted_content: None,
            ..
        } => 0,
        ResponseItem::ConfigurationUpdate { .. }
        | ResponseItem::CompactionTrigger { .. }
        | ResponseItem::Other => 0,
    }
}

fn text_bytes(text: &str) -> i64 {
    i64::try_from(text.len()).unwrap_or(i64::MAX)
}

fn json_content_bytes(value: &(impl serde::Serialize + ?Sized)) -> i64 {
    serialized_json_bytes(value)
        .map(|len| i64::try_from(len).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

/// Extracts inline image bytes for the original-detail dimension estimate.
fn parse_base64_image_data_url(url: &str) -> Option<&str> {
    if !url
        .get(.."data:".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        return None;
    }
    let comma_index = url.find(',')?;
    let metadata = &url[..comma_index];
    let payload = &url[comma_index + 1..];
    // Parse the media type and parameters without decoding. This keeps the
    // estimator cheap while ensuring we only apply modality heuristics to
    // appropriately typed base64 data URLs.
    let metadata_without_scheme = &metadata["data:".len()..];
    let mut metadata_parts = metadata_without_scheme.split(';');
    let mime_type = metadata_parts.next().unwrap_or_default();
    let has_base64_marker = metadata_parts.any(|part| part.eq_ignore_ascii_case("base64"));
    if !mime_type
        .get(.."image/".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
    {
        return None;
    }
    if !has_base64_marker {
        return None;
    }
    Some(payload)
}

fn estimate_original_image_bytes(image_url: &str) -> Option<i64> {
    let key = sha1_digest(image_url.as_bytes());
    ORIGINAL_IMAGE_ESTIMATE_CACHE.get_or_init(key, || {
        let payload = match parse_base64_image_data_url(image_url) {
            Some(payload) => payload,
            None => {
                tracing::trace!("skipping original-detail estimate for non-base64 image data URL");
                return None;
            }
        };
        let bytes = match BASE64_STANDARD.decode(payload) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::trace!("failed to decode original-detail image payload: {error}");
                return None;
            }
        };
        let dimensions = image::guess_format(&bytes).and_then(|format| {
            ImageReader::with_format(Cursor::new(bytes.as_slice()), format).into_dimensions()
        });
        let (width, height) = match dimensions {
            Ok(dimensions) => dimensions,
            Err(error) => {
                tracing::trace!("failed to read original-detail image dimensions: {error}");
                return None;
            }
        };
        let width = i64::from(width);
        let height = i64::from(height);
        let patch_size = i64::from(ORIGINAL_IMAGE_PATCH_SIZE);
        let patches_wide = width.saturating_add(patch_size.saturating_sub(1)) / patch_size;
        let patches_high = height.saturating_add(patch_size.saturating_sub(1)) / patch_size;
        let patch_count = patches_wide.saturating_mul(patches_high);
        let patch_count = usize::try_from(patch_count).unwrap_or(usize::MAX);
        let patch_count = patch_count.min(ORIGINAL_IMAGE_MAX_PATCHES);
        Some(i64::try_from(approx_bytes_for_tokens(patch_count)).unwrap_or(i64::MAX))
    })
}

/// Inline image estimate, excluding the data URL prefix and message framing.
fn estimate_image_bytes(image_url: &str, detail: Option<ImageDetail>) -> i64 {
    match detail {
        Some(ImageDetail::Original) => {
            estimate_original_image_bytes(image_url).unwrap_or(RESIZED_IMAGE_BYTES_ESTIMATE)
        }
        _ => RESIZED_IMAGE_BYTES_ESTIMATE,
    }
}

/// Image estimate for callers that only have the reference. Original-detail file images use the
/// maximum patch count because their dimensions are not available from the reference.
pub(crate) fn estimate_image_reference_bytes(
    image: &ImageReference,
    detail: Option<ImageDetail>,
) -> i64 {
    match image {
        ImageReference::Inline { image_url } => estimate_image_bytes(image_url, detail),
        ImageReference::File { .. } if detail == Some(ImageDetail::Original) => {
            i64::try_from(approx_bytes_for_tokens(ORIGINAL_IMAGE_MAX_PATCHES)).unwrap_or(i64::MAX)
        }
        ImageReference::File { .. } => RESIZED_IMAGE_BYTES_ESTIMATE,
    }
}

fn estimate_audio_reference_bytes(
    audio: &AudioReference,
    audio_durations: &FileAudioDurations,
) -> i64 {
    let tokens = match audio {
        AudioReference::Inline { audio_url } => estimate_inline_audio_context_tokens(audio_url),
        AudioReference::File { file_id } => audio_durations.tokens(file_id),
    };
    i64::try_from(approx_bytes_for_tokens(tokens)).unwrap_or(i64::MAX)
}

fn estimate_function_output_bytes(
    output: &FunctionCallOutputBody,
    audio_durations: &FileAudioDurations,
) -> i64 {
    match output {
        FunctionCallOutputBody::Text(text) => text_bytes(text),
        FunctionCallOutputBody::ContentItems(items) => items
            .iter()
            .map(|part| match part {
                FunctionCallOutputContentItem::InputText { text } => text_bytes(text),
                FunctionCallOutputContentItem::InputImage { image, detail } => {
                    estimate_image_reference_bytes(image, *detail)
                }
                FunctionCallOutputContentItem::InputAudio { audio } => {
                    estimate_audio_reference_bytes(audio, audio_durations)
                }
                FunctionCallOutputContentItem::EncryptedContent { encrypted_content } => {
                    i64::try_from(estimate_encrypted_function_output_length(
                        encrypted_content.len(),
                    ))
                    .unwrap_or(i64::MAX)
                }
            })
            .fold(0i64, i64::saturating_add),
    }
}

fn is_model_generated_item(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::Message { role, .. } => role == "assistant",
        ResponseItem::Reasoning { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::WebSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::LocalShellCall { .. }
        | ResponseItem::Compaction { .. }
        | ResponseItem::ContextCompaction { .. } => true,
        ResponseItem::ConfigurationUpdate { .. } | ResponseItem::CompactionTrigger { .. } => false,
        ResponseItem::AdditionalTools { .. }
        | ResponseItem::FunctionCallOutput { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::CustomToolCallOutput { .. }
        | ResponseItem::AgentMessage { .. }
        | ResponseItem::Other => false,
    }
}

pub(crate) fn is_user_turn_boundary(item: &ResponseItem) -> bool {
    if matches!(item, ResponseItem::AgentMessage { .. }) {
        return true;
    }
    let ResponseItem::Message { role, content, .. } = item else {
        return false;
    };

    (role == "user"
        && !is_contextual_user_message_content(content)
        // Local compaction persists its synthetic summary as a user-role message.
        // It must not consume a rollback turn or become the transcript boundary.
        && !content.iter().any(|part| matches!(part,
            ContentItem::InputText { text } if crate::compact::is_summary_message(text))))
        || (role == "assistant" && is_inter_agent_instruction_content(content))
}

/// Session-end realtime input is saved context, not an instruction that started or steered a turn.
pub(crate) fn is_instruction_turn_boundary(envelope: &ResponseItemEnvelope) -> bool {
    !envelope
        .metadata
        .as_ref()
        .is_some_and(|metadata| metadata.realtime_session_end_input)
        && is_user_turn_boundary(&envelope.item)
}

fn is_inter_agent_instruction_content(content: &[ContentItem]) -> bool {
    InterAgentCommunication::is_message_content(content)
}

fn user_message_positions(items: &[ResponseItemEnvelope]) -> Vec<usize> {
    let mut positions = Vec::new();
    for (idx, envelope) in items.iter().enumerate() {
        if is_instruction_turn_boundary(envelope) {
            positions.push(idx);
        }
    }
    positions
}

#[cfg(test)]
#[path = "history_tests.rs"]
mod tests;
