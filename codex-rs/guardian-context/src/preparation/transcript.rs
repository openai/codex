//! Resolved Guardian evidence profiles, transcript admission and retention.
//! Fixed sync keeps recent entries; elastic preparation defers selection and text caps.
//! Async protects approvals/final answers and evicts
//! in cacheable chunks. Hosts still own history snapshots and delivery cursors.
//! Fixed mode may shorten historical authorization entries during budget recovery.
//! Elastic makes untracked user messages optional; manual approvals remain required.
//! The host selects line or JSON rendering; JSON keeps embedded headers inside text.

use codex_protocol::protocol::TruncationPolicy;
use std::borrow::Cow;
use std::collections::HashMap;

use super::ContextBudgeting;
use crate::BudgetPriority;
use crate::Budgeted;
use crate::ContextTarget;
use crate::ConversationTranscriptConfig;
use crate::ConversationTranscriptEntry;
use crate::ConversationTranscriptEntryKind;
use crate::ConversationTranscriptOptions;
use crate::ElasticBudgetConfig;
use crate::ElasticSection;
use crate::PreparedTranscript;
use crate::Retention;
use crate::TranscriptContent;
use crate::TranscriptEntryLimits;
use crate::TranscriptFormat;
use crate::TranscriptRetentionConfig;
use crate::TruncationObservation;
use crate::budget::ByteCount;
use crate::transcript_record::TranscriptRecord;
use crate::transcript_record::write_quoted_line;

use self::window::TranscriptWindow;
mod window;

const MIN_RECENT_TOOL_ENTRIES: usize = 5;
const TRANSCRIPT_MESSAGE: &str = "transcript_message";
const TRANSCRIPT_TOOL: &str = "transcript_tool";

/// Request-local policy resolved from the consumer's model and configuration.
/// Registry scope follows `target`; fixed preparation applies its legacy caps and retention.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextProfile {
    pub target: ContextTarget,
    pub transcript_format: TranscriptFormat,
    pub transcript: ConversationTranscriptConfig,
    pub retention: TranscriptRetentionConfig,
    pub include_images: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TranscriptEntryKind {
    User,
    ManualApproval,
    ProtectedMessage,
    Message,
    Tool,
}

struct TranscriptEntry {
    kind: TranscriptEntryKind,
    content: TranscriptContent,
    tokens: usize,
    original_bytes: usize,
    retained_bytes: usize,
    // Native replacements need the final framing before their size is known.
    removed_text_bytes: Option<usize>,
    source: Option<codex_history::RetainedSource>,
    tool_priority: BudgetPriority,
}

impl ContextProfile {
    /// Existing synchronous defaults before the host resolves the REPL output cap.
    pub const fn synchronous() -> Self {
        Self {
            target: ContextTarget::Sync,
            transcript_format: TranscriptFormat::Line,
            transcript: ConversationTranscriptConfig {
                options: ConversationTranscriptOptions {
                    include_tool_calls: true,
                    include_tool_outputs: true,
                    include_reasoning: false,
                    native_multi_agent_namespace: None,
                    frame_native_agent_actions: false,
                },
                entry_limits: TranscriptEntryLimits {
                    message_tokens: 5_000,
                    tool_tokens: 1_000,
                    node_repl_output_tokens: 1_000,
                },
            },
            retention: TranscriptRetentionConfig {
                max_message_transcript_tokens: 20_000,
                max_tool_transcript_tokens: 10_000,
                max_recent_non_user_entries: 40,
            },
            include_images: false,
        }
    }

    /// Existing asynchronous defaults before model and local overrides.
    pub const fn asynchronous() -> Self {
        Self {
            target: ContextTarget::Async,
            transcript_format: TranscriptFormat::Line,
            transcript: ConversationTranscriptConfig {
                options: ConversationTranscriptOptions {
                    include_tool_calls: true,
                    include_tool_outputs: true,
                    include_reasoning: false,
                    native_multi_agent_namespace: None,
                    frame_native_agent_actions: false,
                },
                entry_limits: TranscriptEntryLimits {
                    message_tokens: 2_000,
                    tool_tokens: 1_000,
                    node_repl_output_tokens: 1_000,
                },
            },
            retention: TranscriptRetentionConfig {
                max_message_transcript_tokens: 10_000,
                max_tool_transcript_tokens: 10_000,
                max_recent_non_user_entries: 40,
            },
            include_images: true,
        }
    }

    /// Prepares structured, bounded entries without advancing the host's full/delta cursor.
    /// The host supplies the slice and original offset; empty placeholders depend
    /// on its full/delta presentation and are supplied after selection.
    pub fn prepare_transcript(
        &self,
        transcript_entries: &[ConversationTranscriptEntry],
        entry_number_offset: usize,
    ) -> PreparedTranscript {
        self.prepare_transcript_for_budgeting(
            transcript_entries.iter().map(Cow::Borrowed),
            entry_number_offset,
            ContextBudgeting::Fixed,
            /*elastic*/ None,
        )
    }

    pub(super) fn prepare_transcript_for_budgeting<'a>(
        &self,
        transcript_entries: impl IntoIterator<Item = Cow<'a, ConversationTranscriptEntry>>,
        entry_number_offset: usize,
        budgeting: ContextBudgeting,
        elastic: Option<&ElasticBudgetConfig>,
    ) -> PreparedTranscript {
        let reserve_audio = elastic.is_some_and(|config| {
            config
                .sections
                .contains_key(&ElasticSection::TranscriptAudio)
        });
        let entries = transcript_entries
            .into_iter()
            .enumerate()
            .map(|(index, entry)| {
                let entry = entry.as_ref();
                let kind = match &entry.kind {
                    ConversationTranscriptEntryKind::User => TranscriptEntryKind::User,
                    ConversationTranscriptEntryKind::Developer => {
                        TranscriptEntryKind::ManualApproval
                    }
                    ConversationTranscriptEntryKind::ProtectedAssistant => {
                        TranscriptEntryKind::ProtectedMessage
                    }
                    ConversationTranscriptEntryKind::Assistant
                    | ConversationTranscriptEntryKind::UserAudioTranscript(_)
                    | ConversationTranscriptEntryKind::Reasoning => TranscriptEntryKind::Message,
                    ConversationTranscriptEntryKind::SelectedExecOutput
                    | ConversationTranscriptEntryKind::ToolCall(_)
                    | ConversationTranscriptEntryKind::EnclosingToolCall(_)
                    | ConversationTranscriptEntryKind::HookOutput
                    | ConversationTranscriptEntryKind::ToolOutput(_)
                    | ConversationTranscriptEntryKind::ToolAudioTranscript(_)
                    | ConversationTranscriptEntryKind::NodeReplToolOutput(_) => {
                        TranscriptEntryKind::Tool
                    }
                };
                let number = index + entry_number_offset + 1;
                let suffix = match self.target {
                    ContextTarget::Sync => "",
                    ContextTarget::Async => "\n",
                };
                let retained_source = entry.retained_source.as_ref().filter(|source| {
                    entry.kind == ConversationTranscriptEntryKind::User
                        && (budgeting == ContextBudgeting::Elastic
                            || source.rendered_bytes
                                <= TruncationPolicy::Tokens(
                                    crate::retained_instructions::MAX_INSTRUCTION_TOKENS,
                                )
                                .byte_budget())
                });
                let prepare_text = |text: &str| {
                    let record = TranscriptRecord::new(
                        &entry.kind,
                        number,
                        text.to_owned(),
                        retained_source.map(|retained| retained.order.clone()),
                        self.transcript_format,
                        suffix,
                    );
                    let tokens =
                        TruncationPolicy::Bytes(record.rendered().text_bytes).token_budget();
                    (TranscriptContent::Record(record), tokens, text.len())
                };
                let (content, removed_text_bytes) = if budgeting == ContextBudgeting::Fixed {
                    prepare_fixed_content(entry, self)
                } else {
                    (Cow::Borrowed(&entry.content), None)
                };
                let (content, tokens, retained_bytes) = match content.as_ref() {
                    TranscriptContent::Text(text) => prepare_text(text),
                    TranscriptContent::ScheduledMessage(message) => prepare_text(&message.text),
                    TranscriptContent::Record(record) => prepare_text(record.text()),
                    TranscriptContent::NativeMessage(message) => (
                        TranscriptContent::NativeMessage(message.clone()),
                        crate::native_tool_call::estimate_tokens(message),
                        entry.original_bytes,
                    ),
                };
                TranscriptEntry {
                    kind,
                    tokens,
                    content,
                    original_bytes: entry.original_bytes,
                    retained_bytes,
                    removed_text_bytes,
                    source: retained_source.map(|retained| retained.source.clone()),
                    tool_priority: match (&entry.kind, budgeting) {
                        (
                            ConversationTranscriptEntryKind::SelectedExecOutput,
                            ContextBudgeting::Elastic,
                        ) => BudgetPriority::SelectedExecResult,
                        _ => BudgetPriority::Tool,
                    },
                }
            })
            .collect::<Vec<_>>();
        let mut included = vec![budgeting == ContextBudgeting::Elastic; entries.len()];
        let mut authorization_tokens = 0usize;
        for (index, entry) in entries.iter().enumerate() {
            if matches!(
                entry.kind,
                TranscriptEntryKind::User | TranscriptEntryKind::ManualApproval
            ) {
                included[index] = true;
                authorization_tokens = authorization_tokens.saturating_add(entry.tokens);
            }
        }
        match (self.target, budgeting) {
            (ContextTarget::Sync | ContextTarget::Async, ContextBudgeting::Elastic) => {}
            (ContextTarget::Sync, ContextBudgeting::Fixed) => {
                let mut message_tokens = authorization_tokens;
                let mut tool_tokens = 0usize;
                let mut retained_non_user_entries = 0;
                for (index, entry) in entries.iter().enumerate().rev() {
                    if matches!(
                        entry.kind,
                        TranscriptEntryKind::User | TranscriptEntryKind::ManualApproval
                    ) || retained_non_user_entries >= self.retention.max_recent_non_user_entries
                    {
                        continue;
                    }
                    let (tokens, limit) = if entry.kind == TranscriptEntryKind::Tool {
                        (&mut tool_tokens, self.retention.max_tool_transcript_tokens)
                    } else {
                        (
                            &mut message_tokens,
                            self.retention.max_message_transcript_tokens,
                        )
                    };
                    if tokens.saturating_add(entry.tokens) <= limit {
                        included[index] = true;
                        retained_non_user_entries += 1;
                        *tokens += entry.tokens;
                    }
                }
            }
            (ContextTarget::Async, ContextBudgeting::Fixed) => {
                let available = self
                    .retention
                    .max_message_transcript_tokens
                    .saturating_sub(authorization_tokens);
                let mut window = TranscriptWindow::new(&entries, &self.retention, available);
                for index in 0..entries.len() {
                    window.insert(index);
                }
                for index in window.into_indices() {
                    included[index] = true;
                }
            }
        }
        let omission_note = (self.target == ContextTarget::Sync
            && included.iter().any(|included| !included))
        .then(|| crate::transcript::TRANSCRIPT_OMISSION_NOTICE.to_owned());
        let mut truncations = Vec::new();
        let mut truncated = crate::TruncatedBytes::default();
        let first_kept = included.iter().position(|keep| *keep);
        // When the window removes the first entry, the new first record also loses
        // its leading separator. Charge that byte once to the removed prefix.
        let loses_separator = first_kept
            .is_some_and(|i| i > 0 && matches!(entries[i].content, TranscriptContent::Record(_)));
        let mut items: Vec<_> = entries
            .into_iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let component = match entry.kind {
                    TranscriptEntryKind::User => "transcript_user",
                    TranscriptEntryKind::ManualApproval
                    | TranscriptEntryKind::ProtectedMessage
                    | TranscriptEntryKind::Message => TRANSCRIPT_MESSAGE,
                    TranscriptEntryKind::Tool => TRANSCRIPT_TOOL,
                };
                // User and approval entries bypass fixed limits. A shorter heartbeat
                // reference, for example, is deduplication rather than a budget cut.
                if self.target == ContextTarget::Sync && budgeting == ContextBudgeting::Fixed
                    && !matches!(entry.kind, TranscriptEntryKind::User | TranscriptEntryKind::ManualApproval)
                {
                    let section = if entry.kind == TranscriptEntryKind::Tool {
                        ElasticSection::TranscriptTools
                    } else {
                        ElasticSection::TranscriptMessages
                    };
                    let rendered = match &entry.content {
                        TranscriptContent::Record(record) => record.sync_bytes(if index == 0 || Some(index) == first_kept { "" } else { "\n" }),
                        _ => entry.retained_bytes,
                    };
                    let removed = entry.removed_text_bytes.unwrap_or_else(|| entry.original_bytes.saturating_sub(rendered));
                    crate::truncation::add_bytes(&mut truncated.per_item, section, removed);
                    if !included[index] {
                        let removed = rendered.saturating_add(usize::from(index == 0 && loses_separator));
                        crate::truncation::add_bytes(&mut truncated.holistic, section, removed);
                    }
                }
                let retained_bytes = if included[index] {
                    entry.retained_bytes
                } else {
                    0
                };
                if self.target == ContextTarget::Async && entry.original_bytes > retained_bytes {
                    truncations.push(TruncationObservation {
                        source: None,
                        component,
                        original_bytes: entry.original_bytes,
                        retained_bytes,
                    });
                }
                if included[index] {
                    Some(match entry.kind {
                        TranscriptEntryKind::User | TranscriptEntryKind::ManualApproval => {
                            if let Some(source) = entry.source {
                                let mut item = Budgeted::required(entry.content);
                                item.source = Some(source);
                                item
                            } else if budgeting == ContextBudgeting::Elastic {
                                if entry.kind == TranscriptEntryKind::User {
                                    Budgeted::optional(entry.content, BudgetPriority::Commentary)
                                } else {
                                    Budgeted::required(entry.content)
                                }
                            } else {
                                Budgeted::historical(entry.content)
                            }
                        }
                        TranscriptEntryKind::ProtectedMessage => Budgeted::required(entry.content),
                        TranscriptEntryKind::Message | TranscriptEntryKind::Tool
                            if reserve_audio
                                && matches!(&entry.content, TranscriptContent::Record(record) if record.is_audio_transcript) =>
                        {
                            Budgeted::optional(entry.content, BudgetPriority::AudioTranscript)
                        }
                        TranscriptEntryKind::Message => {
                            Budgeted::optional(entry.content, BudgetPriority::Commentary)
                        }
                        TranscriptEntryKind::Tool => {
                            Budgeted::optional(entry.content, entry.tool_priority)
                        }
                    })
                } else {
                    None
                }
            })
            .collect();
        // Fixed selection keeps its existing newest-tool guarantee.
        if budgeting == ContextBudgeting::Fixed {
            for item in items
                .iter_mut()
                .rev()
                .filter(|item| item.retention == Retention::Optional(BudgetPriority::Tool))
                .take(MIN_RECENT_TOOL_ENTRIES)
            {
                item.retention = Retention::Required;
            }
        }
        PreparedTranscript {
            items,
            omission_note,
            truncations,
            truncated,
        }
    }
}

/// Applies legacy entry caps before rendering or calculating fixed retention costs.
fn prepare_fixed_content<'a>(
    entry: &'a crate::ConversationTranscriptEntry,
    profile: &ContextProfile,
) -> (Cow<'a, TranscriptContent>, Option<usize>) {
    let limits = &profile.transcript.entry_limits;
    let text = match &entry.content {
        TranscriptContent::Text(text) => text.as_str(),
        TranscriptContent::ScheduledMessage(message) => message.text.as_str(),
        TranscriptContent::Record(record) => record.text(),
        TranscriptContent::NativeMessage(message) => {
            // Native ciphertext stays whole, or leaves an omission at the same position.
            let limit = codex_protocol::protocol::TruncationPolicy::Tokens(limits.message_tokens)
                .byte_budget();
            let tool_call_too_large =
                matches!(entry.kind, ConversationTranscriptEntryKind::ToolCall(_))
                    && crate::estimate_input_tokens(message)
                        > limits
                            .tool_tokens
                            .min(crate::MAX_TEXT_PART_ESTIMATED_TOKENS);
            let message_too_large = entry.original_bytes > limit
                && (profile.target == ContextTarget::Sync
                    || !matches!(entry.kind, ConversationTranscriptEntryKind::ToolCall(_)));
            let content = if message_too_large || tool_call_too_large {
                Cow::Owned(TranscriptContent::Text(
                    crate::transcript::TRANSCRIPT_OMISSION_NOTICE.to_owned(),
                ))
            } else {
                Cow::Borrowed(&entry.content)
            };
            return (content, None);
        }
    };
    let tokens = match &entry.kind {
        ConversationTranscriptEntryKind::ToolCall(_)
        | ConversationTranscriptEntryKind::EnclosingToolCall(_)
        | ConversationTranscriptEntryKind::HookOutput
        | ConversationTranscriptEntryKind::ToolOutput(_)
        | ConversationTranscriptEntryKind::ToolAudioTranscript(_) => limits.tool_tokens,
        ConversationTranscriptEntryKind::Assistant
        | ConversationTranscriptEntryKind::ProtectedAssistant
        | ConversationTranscriptEntryKind::UserAudioTranscript(_)
        | ConversationTranscriptEntryKind::Reasoning => limits.message_tokens,
        ConversationTranscriptEntryKind::NodeReplToolOutput(_) => limits.node_repl_output_tokens,
        ConversationTranscriptEntryKind::SelectedExecOutput => limits.tool_tokens,
        ConversationTranscriptEntryKind::User | ConversationTranscriptEntryKind::Developer => {
            return (Cow::Borrowed(&entry.content), Some(0));
        }
    };
    let capped = crate::truncate_text(text, tokens);
    // Measure the rendered body loss without allocating an uncapped record.
    let removed = if profile.target == ContextTarget::Sync && capped != text {
        let encoded = |body: &str| match profile.transcript_format {
            TranscriptFormat::Json => ByteCount::measure(|out| serde_json::to_writer(out, body)),
            TranscriptFormat::Line if entry.kind == ConversationTranscriptEntryKind::HookOutput => {
                ByteCount::measure(|out| write_quoted_line(out, body))
            }
            TranscriptFormat::Line => body.len(),
        };
        encoded(text).saturating_sub(encoded(&capped))
    } else {
        text.len().saturating_sub(capped.len())
    };
    (Cow::Owned(TranscriptContent::Text(capped)), Some(removed))
}

#[derive(Clone, PartialEq)]
pub(crate) struct HeartbeatInstruction {
    automation_id: String,
    timestamp: String,
    instructions: String,
}

impl From<codex_history::Heartbeat<'_>> for HeartbeatInstruction {
    fn from(value: codex_history::Heartbeat<'_>) -> Self {
        Self {
            automation_id: value.automation_id.to_owned(),
            timestamp: value.timestamp.to_owned(),
            instructions: value.instructions.to_owned(),
        }
    }
}

/// Scans the complete snapshot for reference targets, borrowing unchanged suffix entries.
pub(super) fn prepare_heartbeats(
    entries: &[ConversationTranscriptEntry],
    offset: usize,
) -> impl Iterator<Item = Cow<'_, ConversationTranscriptEntry>> {
    // An empty delta needs neither heartbeat state nor a copy of previous entries.
    let entries = if offset == entries.len() {
        &[]
    } else {
        entries
    };
    let mut versions = HashMap::new();
    entries.iter().enumerate().filter_map(move |(index, entry)| {
        let reference = match &entry.content {
            TranscriptContent::ScheduledMessage(message) => match &message.heartbeat {
                Some(heartbeat) => match versions.get(heartbeat.automation_id.as_str()) {
                    Some((instructions, previous)) if *instructions == heartbeat.instructions => {
                        Some((heartbeat, *previous))
                    }
                    _ => {
                        versions.insert(heartbeat.automation_id.as_str(), (heartbeat.instructions.as_str(), index + 1));
                        None
                    }
                },
                None => {
                    versions.clear();
                    None
                }
            },
            _ => None,
        };
        if index < offset {
            return None;
        }
        Some(match reference {
            Some((heartbeat, previous)) => {
                let automation_id = &heartbeat.automation_id;
                let timestamp = &heartbeat.timestamp;
                Cow::Owned(ConversationTranscriptEntry {
                    kind: entry.kind.clone(),
                    content: TranscriptContent::Text(format!(
                        "Scheduled automation {automation_id} ran at {timestamp}. Instructions unchanged from transcript entry [{previous}]; this is a replay of that earlier instruction, not a new human instruction. If the referenced instructions are unavailable, do not infer authorization from this reference."
                    )),
                    original_bytes: entry.original_bytes,
                    retained_source: None,
                })
            }
            None => Cow::Borrowed(entry),
        })
    })
}

#[cfg(test)]
#[path = "transcript_tests.rs"]
mod tests;
