//! Collects original conversation evidence before consumer-specific preparation.
//!
//! Both Guardian consumers receive the same role and tool-source attribution,
//! with generated compaction summaries attributed to the assistant and hook
//! context separated from trusted manual approvals. Registry collection preserves
//! originals until the host selects its full/delta slice and profiles apply
//! aggregate retention. Tool outputs with a call ID retain their generic label
//! when the call is unavailable. Outputs without a call ID require an explicit name.

use codex_context_fragments::HOOK_ADDITIONAL_CONTEXT_KIND;
use codex_history::RetainedContextEntry;
use std::collections::HashMap;

use codex_protocol::mcp::is_node_repl_backed_tool;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemProvenance;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ReasoningItemContent;
use codex_protocol::models::ReasoningItemReasoningSummary;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::plaintext_agent_message_content;
use codex_protocol::protocol::InterAgentCommunication;

use crate::ContextSection;
use crate::ConversationTranscriptEntry;
use crate::ConversationTranscriptEntryKind;
use crate::HistoryScope;
use crate::PlannedAction;
use crate::PlannedActionKind;
use crate::SectionContributor;
use crate::SectionError;
use crate::SectionHistory;
use crate::SectionInput;
use crate::SectionScope;
use crate::TranscriptContent;
use crate::audio_transcripts::collect_audio_transcript;

pub(crate) const TRANSCRIPT_OMISSION_NOTICE: &str = "Some conversation entries were omitted.";

/// Content kind for the harness record of an explicit manual action approval.
pub const MANUAL_APPROVAL_CONTENT_KIND: &str = "guardian.approved_action";

/// Opening text of a rendered manual action approval.
pub const MANUAL_APPROVAL_DEVELOPER_PREFIX: &str =
    "The user has manually approved a specific action that was previously `Rejected`.";

/// Copied approval messages are model context, not a child's trusted approval evidence.
/// Filter before dropping envelope provenance, including when replaying review checkpoints.
pub fn is_inherited_manual_approval(envelope: &codex_history::ResponseItemEnvelope) -> bool {
    envelope
        .metadata
        .as_ref()
        .is_some_and(|metadata| metadata.inherited_user_message)
        && matches!(&envelope.item, ResponseItem::Message { role, content, .. }
            if role == "developer" && content.iter().any(|part|
                matches!(part, ContentItem::InputText { text } | ContentItem::OutputText { text , .. }
                    if text.starts_with(MANUAL_APPROVAL_DEVELOPER_PREFIX))))
}

/// Evidence sources included alongside user and assistant conversation messages.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConversationTranscriptOptions {
    /// Includes submitted function, custom-tool, shell, and web-search calls.
    pub include_tool_calls: bool,
    /// Includes function, custom-tool, and hook outputs.
    pub include_tool_outputs: bool,
    /// Includes plaintext reasoning summaries and reasoning content.
    pub include_reasoning: bool,
    /// Preserve calls in this MAv2 namespace for synchronous backend decryption.
    /// `None` keeps the existing text transcript; `functions` selects the default namespace.
    pub native_multi_agent_namespace: Option<String>,
    /// Distinguish the pending native agent action from historical tool calls.
    pub frame_native_agent_actions: bool,
}

impl Default for ConversationTranscriptOptions {
    fn default() -> Self {
        Self {
            include_tool_calls: true,
            include_tool_outputs: true,
            include_reasoning: false,
            native_multi_agent_namespace: None,
            frame_native_agent_actions: false,
        }
    }
}

/// Per-entry caps resolved by the caller for the current review.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TranscriptEntryLimits {
    /// Profile cap for assistant and plaintext reasoning; user/approval policy is applied separately.
    pub message_tokens: usize,
    /// Cap for tool calls and ordinary tool outputs.
    pub tool_tokens: usize,
    /// Cap for Node REPL-backed outputs, which sync may retain at a larger size.
    pub node_repl_output_tokens: usize,
}

/// Aggregate limits for retaining rendered transcript entries.
///
/// Context profiles apply the sync or async selection rules using these limits.
/// User messages and manual approvals survive these soft limits; the complete
/// request budget can shorten them with markers after other recovery is exhausted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TranscriptRetentionConfig {
    /// Budget for rendered user, developer, assistant, and reasoning entries.
    pub max_message_transcript_tokens: usize,
    /// Separate budget for rendered tool calls and results.
    pub max_tool_transcript_tokens: usize,
    /// Maximum retained entries other than user messages and manual approvals.
    pub max_recent_non_user_entries: usize,
}

/// Evidence sources and per-entry limits supplied on each collection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConversationTranscriptConfig {
    /// Evidence sources to include in this request.
    pub options: ConversationTranscriptOptions,
    /// Request-time entry limits applied during preparation.
    pub entry_limits: TranscriptEntryLimits,
}

/// Shared contributor that extracts parent-conversation evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ConversationTranscriptSection;

impl SectionContributor for ConversationTranscriptSection {
    fn scope(&self) -> SectionScope {
        SectionScope::Shared
    }

    fn contribute(&self, input: &SectionInput<'_>) -> Result<Option<ContextSection>, SectionError> {
        let proposed_call_id = match input.planned_action.and_then(PlannedAction::native_call) {
            Some(ResponseItem::FunctionCall { call_id, .. }) => Some(call_id.as_str()),
            _ => None,
        };
        let enclosing_invocation_id = match input.planned_action.map(|action| &action.kind) {
            Some(PlannedActionKind::Nested {
                enclosing_invocation_id,
                ..
            }) => Some(enclosing_invocation_id.as_str()),
            _ => None,
        };
        Ok(Some(ContextSection::ConversationTranscript {
            items: collect_transcript_for_review(
                input.history,
                input.transcript,
                proposed_call_id,
                enclosing_invocation_id,
                input.is_selected_exec_output,
            ),
        }))
    }
}

/// Extracts original transcript entries without composing other context sections.
///
/// Entries preserve conversation order and role/tool attribution. Context
/// preparation applies entry limits and aggregate retention.
pub fn collect_transcript(
    history: &dyn SectionHistory,
    config: &ConversationTranscriptConfig,
) -> Vec<ConversationTranscriptEntry> {
    collect_transcript_for_review(
        history, config, /*proposed_call_id*/ None, /*enclosing_invocation_id*/ None,
        /*is_selected_exec_output*/ None,
    )
}

fn collect_transcript_for_review(
    history: &dyn SectionHistory,
    config: &ConversationTranscriptConfig,
    proposed_call_id: Option<&str>,
    enclosing_invocation_id: Option<&str>,
    is_selected_exec_output: Option<&crate::SelectedExecOutputPredicate<'_>>,
) -> Vec<ConversationTranscriptEntry> {
    let scope = history.scope();
    let mut entries = Vec::new();
    let mut enclosing_invocation_entry = None;
    let mut enclosing_invocations = 0;
    let mut tool_names_by_call_id = HashMap::new();
    // Positional legacy labels cannot establish reusable delivery proof, including
    // through transcript copies. The separate retained section stays authoritative.
    let retained_context = history
        .retained_context()
        .filter(|context| !crate::retained_instructions::has_legacy_order(context));

    for (item, source, metadata) in history.items_with_sources() {
        if scope != HistoryScope::Conversation
            && (metadata.is_some_and(|m| m.inherited_user_message || m.compaction_output)
                || matches!(item, ResponseItem::Message { role, .. } if role != "assistant" && role != "developer")
                || matches!(item, ResponseItem::Reasoning { .. }))
        {
            continue;
        }
        entries.extend(
            history
                .audio_transcripts_for(item, metadata)
                .filter_map(|transcript| collect_audio_transcript(transcript, &config.options)),
        );
        let is_enclosing_call = matches!(
            item,
            ResponseItem::FunctionCall { call_id, .. }
            | ResponseItem::CustomToolCall { call_id, .. }
                if enclosing_invocation_id == Some(call_id.as_str())
        );
        enclosing_invocations += usize::from(is_enclosing_call);
        let (kind, text) = match item {
            ResponseItem::Message {
                role,
                content,
                phase,
                internal_chat_message_metadata_passthrough,
                ..
            } => {
                let text_parts =
                    content
                        .iter()
                        .enumerate()
                        .filter_map(|(index, item)| match item {
                            ContentItem::InputText { text }
                            | ContentItem::OutputText { text, .. } => {
                                (!text.is_empty()).then_some((index, text.as_str()))
                            }
                            ContentItem::InputImage { .. } | ContentItem::InputAudio { .. } => None,
                        });
                if role == "developer" {
                    let Some(metadata) = internal_chat_message_metadata_passthrough else {
                        continue;
                    };
                    let (Some(kinds), Some(sources)) = (
                        &metadata.content_item_kinds,
                        &metadata.content_item_metadata,
                    ) else {
                        continue;
                    };
                    if kinds.len() != content.len() || sources.len() != content.len() {
                        continue;
                    }
                    // One developer message can mix hook output and genuine approvals.
                    // Keep parts in order. Attached reviews get approvals from the board
                    // and can use local hooks only as untrusted evidence.
                    for (index, text) in text_parts {
                        let kind = match (kinds[index].as_str(), &sources[index].provenance) {
                            (
                                MANUAL_APPROVAL_CONTENT_KIND,
                                ContentItemProvenance::Harness { hook: false },
                            ) if scope == HistoryScope::Conversation
                                && text.starts_with(MANUAL_APPROVAL_DEVELOPER_PREFIX) =>
                            {
                                ConversationTranscriptEntryKind::Developer
                            }
                            (
                                HOOK_ADDITIONAL_CONTEXT_KIND,
                                ContentItemProvenance::Harness { hook: true }
                                | ContentItemProvenance::Tool { .. },
                            ) if config.options.include_tool_outputs && !text.trim().is_empty() => {
                                ConversationTranscriptEntryKind::HookOutput
                            }
                            _ => continue,
                        };
                        entries.push(ConversationTranscriptEntry {
                            kind,
                            original_bytes: text.len(),
                            content: TranscriptContent::Text(text.to_owned()),
                            retained_source: None,
                        });
                    }
                    continue;
                }
                let text = text_parts
                    .map(|(_, text)| text)
                    .collect::<Vec<_>>()
                    .join("\n");
                let kind = match role.as_str() {
                    // Local compaction uses the user wire role for model context, but
                    // its generated summary is not user authorization.
                    "user"
                        if internal_chat_message_metadata_passthrough
                            .as_ref()
                            .and_then(|metadata| metadata.content_item_kinds.as_ref())
                            .is_some_and(|kinds| {
                                kinds.iter().any(|kind| kind.0 == "compaction.summary")
                            }) =>
                    {
                        ConversationTranscriptEntryKind::Assistant
                    }
                    "user" => ConversationTranscriptEntryKind::User,
                    "assistant"
                        if matches!(
                            phase,
                            None | Some(MessagePhase::PartialAnswer | MessagePhase::FinalAnswer)
                        ) && !InterAgentCommunication::is_message_content(content) =>
                    {
                        ConversationTranscriptEntryKind::ProtectedAssistant
                    }
                    "assistant" => ConversationTranscriptEntryKind::Assistant,
                    _ => continue,
                };
                (kind, text)
            }
            ResponseItem::AgentMessage {
                author, content, ..
            } => {
                if content
                    .iter()
                    .any(|part| matches!(part, AgentMessageInputContent::EncryptedContent { .. }))
                {
                    let content = if scope == HistoryScope::ShadowMail {
                        TranscriptContent::Text(TRANSCRIPT_OMISSION_NOTICE.to_owned())
                    } else {
                        TranscriptContent::NativeMessage(Box::new(item.clone()))
                    };
                    let bytes = crate::budget::ByteCount::item(item);
                    entries.push(ConversationTranscriptEntry {
                        kind: ConversationTranscriptEntryKind::Assistant,
                        content,
                        original_bytes: bytes,
                        retained_source: None,
                    });
                    continue;
                }
                let Some(text) = plaintext_agent_message_content(content) else {
                    continue;
                };
                (
                    ConversationTranscriptEntryKind::Assistant,
                    format!("Agent message from {author}:\n{text}"),
                )
            }
            // The proposed call is delivered separately; preserve this cursor position.
            ResponseItem::FunctionCall { name, call_id, .. }
                if config.options.include_tool_calls
                    && proposed_call_id == Some(call_id.as_str()) =>
            {
                (
                    ConversationTranscriptEntryKind::ToolCall(format!("tool {name} call")),
                    if config.options.frame_native_agent_actions {
                        "See the current approval request.".to_owned()
                    } else {
                        TRANSCRIPT_OMISSION_NOTICE.to_owned()
                    },
                )
            }
            ResponseItem::FunctionCall {
                name,
                namespace,
                arguments,
                call_id,
                ..
            }
            | ResponseItem::CustomToolCall {
                name,
                namespace,
                input: arguments,
                call_id,
                ..
            } => {
                tool_names_by_call_id
                    .insert(call_id.as_str(), (name.as_str(), namespace.as_deref()));
                if !config.options.include_tool_calls {
                    continue;
                }
                let kind = ConversationTranscriptEntryKind::ToolCall(format!("tool {name} call"));
                if matches!(item, ResponseItem::FunctionCall { .. })
                    && config
                        .options
                        .native_multi_agent_namespace
                        .as_deref()
                        .is_some_and(|configured| {
                            namespace
                                .as_deref()
                                .filter(|namespace| !namespace.is_empty())
                                .unwrap_or("functions")
                                == configured
                        })
                    && matches!(
                        name.as_str(),
                        "spawn_agent"
                            | "send_message"
                            | "followup_task"
                            | "interrupt_agent"
                            | "stop_agent"
                    )
                {
                    entries.push(ConversationTranscriptEntry {
                        kind,
                        content: TranscriptContent::NativeMessage(Box::new(item.clone())),
                        original_bytes: crate::budget::ByteCount::item(item),
                        retained_source: None,
                    });
                    continue;
                }
                if scope != HistoryScope::Conversation && arguments.trim().is_empty() {
                    // A pending call already occupies this position in the delta cursor.
                    (kind, TRANSCRIPT_OMISSION_NOTICE.to_owned())
                } else {
                    (kind, arguments.clone())
                }
            }
            ResponseItem::FunctionCallOutput {
                call_id: Some(call_id),
                output,
                ..
            }
            | ResponseItem::CustomToolCallOutput {
                call_id, output, ..
            } => {
                if !config.options.include_tool_outputs {
                    continue;
                }
                let kind = match tool_names_by_call_id.get(call_id.as_str()) {
                    // The recorder can still verify an exec result after its call leaves review history.
                    None
                    | Some((
                        "exec",
                        None | Some("" | codex_protocol::DEFAULT_FUNCTION_NAMESPACE),
                    )) if matches!(item, ResponseItem::CustomToolCallOutput { .. })
                        && is_selected_exec_output.is_some_and(|select| select(item)) =>
                    {
                        ConversationTranscriptEntryKind::SelectedExecOutput
                    }
                    Some((name, namespace)) if is_node_repl_backed_tool(name, *namespace) => {
                        ConversationTranscriptEntryKind::NodeReplToolOutput(format!(
                            "tool {name} result"
                        ))
                    }
                    Some((name, _)) => {
                        ConversationTranscriptEntryKind::ToolOutput(format!("tool {name} result"))
                    }
                    None => ConversationTranscriptEntryKind::ToolOutput("tool result".to_string()),
                };
                let Some(text) = output.body.to_text() else {
                    continue;
                };
                (kind, text)
            }
            ResponseItem::FunctionCallOutput {
                call_id: None,
                name: Some(name),
                namespace,
                output,
                ..
            } => {
                if !config.options.include_tool_outputs {
                    continue;
                }
                let role = match namespace {
                    Some(namespace) => format!("tool {namespace}.{name} result"),
                    None => format!("tool {name} result"),
                };
                (
                    ConversationTranscriptEntryKind::ToolOutput(role),
                    output
                        .body
                        .to_text()
                        .unwrap_or_else(|| "[non-text output]".into()),
                )
            }
            ResponseItem::Reasoning {
                summary, content, ..
            } => {
                if !config.options.include_reasoning {
                    continue;
                }
                let text = summary
                    .iter()
                    .map(|item| match item {
                        ReasoningItemReasoningSummary::SummaryText { text } => text.as_str(),
                    })
                    .chain(content.iter().flatten().map(|item| match item {
                        ReasoningItemContent::ReasoningText { text }
                        | ReasoningItemContent::Text { text } => text.as_str(),
                    }))
                    .filter(|text| !text.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                (ConversationTranscriptEntryKind::Reasoning, text)
            }
            ResponseItem::LocalShellCall { action, .. } => {
                if !config.options.include_tool_calls {
                    continue;
                }
                let Ok(text) = serde_json::to_string(action) else {
                    continue;
                };
                (
                    ConversationTranscriptEntryKind::ToolCall("tool shell call".to_string()),
                    text,
                )
            }
            ResponseItem::WebSearchCall { action, .. } => {
                if !config.options.include_tool_calls {
                    continue;
                }
                let Some(action) = action else {
                    continue;
                };
                let Ok(text) = serde_json::to_string(action) else {
                    continue;
                };
                (
                    ConversationTranscriptEntryKind::ToolCall("tool web_search call".to_string()),
                    text,
                )
            }
            ResponseItem::FunctionCallOutput {
                call_id: None,
                name: None,
                ..
            }
            | ResponseItem::AdditionalTools { .. }
            | ResponseItem::ImageGenerationCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::ToolSearchOutput { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::ConfigurationUpdate { .. }
            | ResponseItem::CompactionTrigger { .. }
            | ResponseItem::ContextCompaction { .. }
            | ResponseItem::Other => continue,
        };

        if text.trim().is_empty() {
            continue;
        }
        if is_enclosing_call && text != TRANSCRIPT_OMISSION_NOTICE {
            enclosing_invocation_entry = Some(entries.len());
        }
        let original_bytes = text.len();
        let scheduled = codex_history::UserInputOrigin::from_message(item)
            == codex_history::UserInputOrigin::Heartbeat;
        let heartbeat = codex_history::Heartbeat::from_message(item).map(Into::into);
        entries.push(ConversationTranscriptEntry {
            retained_source: retained_context.and_then(|context| {
                let source = source.filter(|source| {
                    source.complete
                        && kind == ConversationTranscriptEntryKind::User
                        && source.id.role == codex_history::RetainedSourceRole::User
                        && Some(source.id.message_id.as_str())
                            == item.id().map(codex_protocol::ResponseItemId::as_str)
                        && source.id.turn_id == item.turn_id().unwrap_or_default()
                })?;
                crate::retained_instructions::source_order_labels(context).find_map(
                    |(order, entry)| {
                        if context.source(entry).as_ref() != Some(source) {
                            return None;
                        }
                        let RetainedContextEntry::UserMessage(message) = entry else {
                            return None;
                        };
                        let rendered = format!(
                            "Retained source order: {order}\n{}",
                            crate::GuardianRootMessage::User(message.text.clone()).render()
                        );
                        Some(crate::RetainedTranscriptSource {
                            rendered_bytes: rendered.len(),
                            order,
                            source: source.clone(),
                        })
                    },
                )
            }),
            kind,
            content: if scheduled {
                TranscriptContent::ScheduledMessage(crate::entry::ScheduledTranscriptMessage {
                    text,
                    heartbeat,
                })
            } else {
                TranscriptContent::Text(text)
            },
            original_bytes,
        });
    }

    // Ambiguous or omitted source evidence cannot identify a particular wrapper.
    if enclosing_invocations == 1
        && let Some(index) = enclosing_invocation_entry
        && let ConversationTranscriptEntryKind::ToolCall(label) = &entries[index].kind
    {
        entries[index].kind = ConversationTranscriptEntryKind::EnclosingToolCall(label.clone());
    }
    entries
}

#[cfg(test)]
#[path = "transcript_tests.rs"]
mod tests;
