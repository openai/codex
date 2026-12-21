//! Root request preparation, including legacy source matching and omission notices.
//! Fixed mode keeps its existing caps; elastic mode leaves size selection to admission.
//! Collection and persistent storage keep their existing bounds and source ownership.
//! Assistant candidates borrow one immutable host snapshot until synchronous preparation ends.

use crate::ContextBudgeting;
use crate::GuardianRootMessage;
use codex_history::RetainedContextOrder;
use codex_history::RetainedUserMessage;
use codex_protocol::models::ContentItem;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RootMessageCandidate {
    pub order: Option<RetainedContextOrder>,
    pub message: GuardianRootMessage,
}

#[derive(Clone, PartialEq)]
pub enum RootAssistantContent<'a> {
    Text(&'a [ContentItem]),
    DeliveredCall { call_id: String },
}

#[derive(Clone, PartialEq)]
pub struct RootAssistantCandidate<'a> {
    pub message_id: Option<String>,
    pub order: Option<RetainedContextOrder>,
    pub content: RootAssistantContent<'a>,
}

#[derive(Clone, PartialEq)]
pub struct RootRetainedAssistant<'a> {
    pub order: RetainedContextOrder,
    pub message: &'a RetainedUserMessage,
    /// Host checks exclude commentary from standalone context, before request selection.
    pub standalone_eligible: bool,
}

#[derive(Clone, PartialEq)]
pub struct RootDeliveredMessage<'a> {
    pub call_id: &'a str,
    pub text: &'a str,
}

/// Unselected evidence from the same snapshot as the root authorization metadata.
#[derive(Clone, PartialEq)]
pub struct RootConversationCandidates<'a> {
    pub user_messages: Vec<RootMessageCandidate>,
    pub assistant_messages: Vec<RootAssistantCandidate<'a>>,
    pub retained_assistants: Vec<RootRetainedAssistant<'a>>,
    /// Newest first, preserving host-confirmed delivery lookup order.
    pub delivered_messages: Vec<RootDeliveredMessage<'a>>,
    /// Retained identities used for legacy matching after request-size preparation.
    pub retained_user_sources: Vec<RetainedUserMessage>,
    pub latest_user_turn_id: Option<String>,
    pub missing_root_instructions: bool,
    pub missing_assistant_context: bool,
    pub missing_verified_answers: bool,
}

impl std::fmt::Debug for RootConversationCandidates<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RootConversationCandidates(..)")
    }
}

/// Shared ownership keeps captured source payloads alive without copying them.
/// Equality identifies the same capture, rather than comparing potentially sensitive payloads.
#[derive(Clone)]
pub struct RootConversationInput {
    elastic: std::sync::Arc<dyn Fn() -> PreparedRootContext + Send + Sync>,
    fixed: std::sync::Arc<PreparedRootContext>,
}

impl RootConversationInput {
    /// Both views must use the same frozen evidence. Native callers prepare elastic
    /// candidates lazily, while a host can supply candidates captured on another worker.
    pub fn new(
        fixed: PreparedRootCandidates,
        boundaries: Vec<RetainedContextOrder>,
        elastic: impl Fn() -> PreparedRootCandidates + Send + Sync + 'static,
    ) -> Self {
        let fixed = select_root_context(fixed, &boundaries, ContextBudgeting::Fixed);
        Self {
            fixed: std::sync::Arc::new(fixed),
            elastic: std::sync::Arc::new(move || {
                select_root_context(elastic(), &boundaries, ContextBudgeting::Elastic)
            }),
        }
    }

    pub(crate) fn assistant_excerpt(&self) -> Option<impl Iterator<Item = &GuardianRootMessage>> {
        let is_assistant = |message: &GuardianRootMessage| {
            matches!(
                message,
                GuardianRootMessage::Assistant(_) | GuardianRootMessage::UnorderedAssistant(_)
            )
        };
        let messages = &self.fixed.messages;
        if !messages.iter().any(is_assistant) {
            return None;
        }
        Some(messages.iter().filter(move |message| {
            is_assistant(message)
                || matches!(message, GuardianRootMessage::IncompleteAssistantContext)
        }))
    }

    pub fn prepare(&self, budgeting: ContextBudgeting) -> PreparedRootContext {
        match budgeting {
            ContextBudgeting::Fixed => self.fixed.as_ref().clone(),
            ContextBudgeting::Elastic => (self.elastic)(),
        }
    }
}

impl std::fmt::Debug for RootConversationInput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RootConversationInput(..)")
    }
}

impl PartialEq for RootConversationInput {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.fixed, &other.fixed)
    }
}

const ROOT_CONTEXT_WINDOW: usize = 3;

/// Preserves the current handoff windows, latest context and all user restrictions.
fn select_root_handoff_indices(
    messages: &[RootMessageCandidate],
    boundaries: &[RetainedContextOrder],
) -> Option<BTreeSet<usize>> {
    let mut selected = BTreeSet::new();
    for boundary in boundaries {
        selected.extend(
            messages
                .iter()
                .enumerate()
                .rev()
                .filter_map(|(index, message)| {
                    if matches!(message.message, GuardianRootMessage::UserInput(_)) {
                        return None;
                    }
                    message
                        .order
                        .filter(|order| order <= boundary)
                        .map(|_| index)
                })
                .take(ROOT_CONTEXT_WINDOW),
        );
    }
    if !selected.is_empty() {
        // Include the latest ordinary messages even without a new handoff to this branch.
        selected.extend(
            messages
                .iter()
                .enumerate()
                .rev()
                .filter_map(|(index, message)| {
                    (message.order.is_some()
                        && !matches!(message.message, GuardianRootMessage::UserInput(_)))
                    .then_some(index)
                })
                .take(ROOT_CONTEXT_WINDOW),
        );
        // Later user inputs can restrict an earlier handoff even when they are not recent.
        // Leave all user inputs, verified answers, and unordered legacy evidence to the shared cap.
        selected.extend(messages.iter().enumerate().filter_map(|(index, message)| {
            (message.order.is_none()
                || matches!(
                    message.message,
                    GuardianRootMessage::User(_) | GuardianRootMessage::UserInput(_)
                ))
            .then_some(index)
        }));
    }
    (!selected.is_empty()).then_some(selected)
}

const MAX_ROOT_MESSAGE_TOKENS: usize = 900;

const MAX_ROOT_MESSAGES: usize = 16;

/// Root assistant evidence after delivery lookup, original admission and live fallback.
struct PreparedRootAssistants {
    messages: Vec<crate::RootMessageCandidate>,
    missing_context: bool,
}

struct LiveRootMessage {
    source_id: Option<String>,
    candidate: RootMessageCandidate,
}

/// Prepares assistant evidence without changing which sources were captured.
fn prepare_root_assistant_messages(
    assistant_messages: &[crate::RootAssistantCandidate<'_>],
    retained_assistants: &[crate::RootRetainedAssistant<'_>],
    delivered_messages: &[crate::RootDeliveredMessage<'_>],
    mut missing_assistant_context: bool,
    budgeting: ContextBudgeting,
) -> PreparedRootAssistants {
    let delivered = delivered_messages
        .iter()
        .enumerate()
        .take_while(|(index, _)| {
            budgeting == ContextBudgeting::Elastic || *index < MAX_ROOT_MESSAGES
        })
        .map(|(_, message)| (message.call_id, message.text))
        .collect::<HashMap<_, _>>();
    let live = assistant_messages
        .iter()
        .filter_map(|source| {
            let text = match &source.content {
                RootAssistantContent::Text(content) => content
                    .iter()
                    .filter_map(|item| match item {
                        ContentItem::InputText { text } | ContentItem::OutputText { text, .. } => {
                            Some(text.as_str())
                        }
                        _ => None,
                    })
                    .collect::<String>(),
                RootAssistantContent::DeliveredCall { call_id } => {
                    delivered.get(call_id.as_str())?.to_string()
                }
            };
            let retained = retained_assistants.iter().find(|retained| {
                source
                    .message_id
                    .as_ref()
                    .is_some_and(|id| retained.message.message_id.as_ref() == Some(id))
            });
            let order = retained.map(|retained| retained.order).or(source.order);
            let text = retained
                .and_then(|retained| root_retained_assistant(retained.message, budgeting))
                .unwrap_or_else(|| match budgeting {
                    ContextBudgeting::Fixed => {
                        let bounded = crate::truncate_text(&text, MAX_ROOT_MESSAGE_TOKENS);
                        missing_assistant_context |=
                            retained.is_some() && bounded.len() < text.len();
                        bounded
                    }
                    ContextBudgeting::Elastic => text,
                });
            let message = if order.is_some() {
                GuardianRootMessage::Assistant(text)
            } else {
                GuardianRootMessage::UnorderedAssistant(text)
            };
            Some(LiveRootMessage {
                source_id: source.message_id.clone(),
                candidate: RootMessageCandidate { order, message },
            })
        })
        .collect::<Vec<_>>();
    let mut messages = retained_assistants
        .iter()
        .filter_map(|source| {
            if !source.standalone_eligible
                || source.message.message_id.as_ref().is_some_and(|id| {
                    live.iter()
                        .any(|message| message.source_id.as_ref() == Some(id))
                })
            {
                return None;
            }
            let text = root_retained_assistant(source.message, budgeting);
            missing_assistant_context |= text.is_none();
            text.map(|text| RootMessageCandidate {
                order: Some(source.order),
                message: GuardianRootMessage::Assistant(text),
            })
        })
        .collect::<Vec<_>>();
    messages.extend(live.into_iter().map(|message| message.candidate));
    PreparedRootAssistants {
        messages,
        missing_context: missing_assistant_context,
    }
}

fn root_retained_assistant(
    message: &codex_history::RetainedUserMessage,
    budgeting: ContextBudgeting,
) -> Option<String> {
    match budgeting {
        ContextBudgeting::Fixed => {
            crate::retained_assistant_message(message).map(|_| message.text.clone())
        }
        ContextBudgeting::Elastic => message.complete.then(|| message.text.clone()),
    }
}

/// Bounded root view plus the existing cache and skill-scope selection metadata.
#[derive(Clone)]
pub struct PreparedRootContext {
    pub messages: Vec<GuardianRootMessage>,
    pub missing_root_instructions: bool,
    pub handoff_selection: Option<BTreeSet<usize>>,
    pub latest_user_turn_id: Option<String>,
}

/// Resolved root messages for one budgeting policy, before worker selection and the final cap.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct PreparedRootCandidates {
    messages: Vec<RootMessageCandidate>,
    legacy_messages: VecDeque<GuardianRootMessage>,
    missing_root_instructions: bool,
    missing_verified_answers: bool,
    missing_assistant_context: bool,
    pub latest_user_turn_id: Option<String>,
}

/// Reconciles the captured evidence once for reuse across workers.
pub fn prepare_root_candidates(
    input: &RootConversationCandidates<'_>,
    legacy_candidates: impl IntoIterator<Item = RetainedUserMessage>,
    budgeting: ContextBudgeting,
) -> PreparedRootCandidates {
    let missing_root_instructions = input.missing_root_instructions;
    let mut missing_verified_answers = input.missing_verified_answers;
    // Verified answers stay whole; ordinary root user text keeps its existing cap.
    let mut messages = input
        .user_messages
        .iter()
        .filter_map(|candidate| {
            if let GuardianRootMessage::UserInput(text) = &candidate.message
                && budgeting == ContextBudgeting::Fixed
                && !crate::verified_answers::answer_fits(text.len())
            {
                return None;
            }
            let message = if let GuardianRootMessage::User(text) = &candidate.message
                && budgeting == ContextBudgeting::Fixed
            {
                GuardianRootMessage::User(crate::truncate_text(text, MAX_ROOT_MESSAGE_TOKENS))
            } else {
                candidate.message.clone()
            };
            Some(crate::RootMessageCandidate {
                order: candidate.order,
                message,
            })
        })
        .collect::<Vec<_>>();
    missing_verified_answers |= messages.len() != input.user_messages.len();
    let legacy_capacity = MAX_ROOT_MESSAGES.saturating_sub(messages.len());
    let mut legacy_messages = VecDeque::new();
    let mut latest_legacy_turn_id = None;
    if missing_root_instructions && (budgeting == ContextBudgeting::Elastic || legacy_capacity > 0)
    {
        for candidate in legacy_candidates {
            // ID-less checkpoints identify sources by their stored excerpt, independently
            // of whether request preparation will render the original text.
            let retained_text = crate::truncate_text(&candidate.text, MAX_ROOT_MESSAGE_TOKENS);
            if input.retained_user_sources.iter().any(|source| {
                if let Some(id) = &source.message_id {
                    candidate.message_id.as_ref() == Some(id)
                } else {
                    candidate.turn_id == source.turn_id && retained_text == source.text
                }
            }) {
                continue;
            }
            let text = match budgeting {
                ContextBudgeting::Fixed => retained_text,
                ContextBudgeting::Elastic => candidate.text,
            };
            latest_legacy_turn_id =
                (!candidate.turn_id.is_empty()).then(|| candidate.turn_id.clone());
            legacy_messages.push_back(GuardianRootMessage::User(text));
            if budgeting == ContextBudgeting::Fixed && legacy_messages.len() > legacy_capacity {
                legacy_messages.pop_front();
            }
        }
    }
    let assistants = prepare_root_assistant_messages(
        &input.assistant_messages,
        &input.retained_assistants,
        &input.delivered_messages,
        input.missing_assistant_context,
        budgeting,
    );
    messages.extend(assistants.messages);
    messages.sort_by_key(|message| message.order);
    PreparedRootCandidates {
        messages,
        legacy_messages,
        missing_root_instructions,
        missing_verified_answers,
        missing_assistant_context: assistants.missing_context,
        latest_user_turn_id: input.latest_user_turn_id.clone().or(latest_legacy_turn_id),
    }
}

/// Applies the worker's handoff windows and the same policy used to prepare the candidates.
fn select_root_context(
    candidates: PreparedRootCandidates,
    boundaries: &[RetainedContextOrder],
    budgeting: ContextBudgeting,
) -> PreparedRootContext {
    let PreparedRootCandidates {
        mut messages,
        mut legacy_messages,
        mut missing_root_instructions,
        missing_verified_answers,
        mut missing_assistant_context,
        latest_user_turn_id,
    } = candidates;
    let handoff_selection = match budgeting {
        ContextBudgeting::Fixed => select_root_handoff_indices(&messages, boundaries),
        ContextBudgeting::Elastic => None,
    };
    if let Some(selected) = &handoff_selection {
        messages = messages
            .into_iter()
            .enumerate()
            .filter_map(|(index, message)| {
                if selected.contains(&index) {
                    Some(message)
                } else {
                    missing_assistant_context |= matches!(
                        message.message,
                        GuardianRootMessage::Assistant(_)
                            | GuardianRootMessage::UnorderedAssistant(_)
                    );
                    None
                }
            })
            .collect();
    }
    let removed = match budgeting {
        ContextBudgeting::Fixed => messages.len().saturating_sub(MAX_ROOT_MESSAGES),
        ContextBudgeting::Elastic => 0,
    };
    for message in &messages[..removed] {
        missing_root_instructions |= matches!(
            message.message,
            GuardianRootMessage::User(_) | GuardianRootMessage::UserInput(_)
        );
        missing_assistant_context |= matches!(
            message.message,
            GuardianRootMessage::Assistant(_) | GuardianRootMessage::UnorderedAssistant(_)
        );
    }
    messages.drain(..removed);
    messages.sort_by_key(|message| (message.order.is_none(), message.order));
    if budgeting == ContextBudgeting::Fixed {
        legacy_messages.drain(
            ..legacy_messages
                .len()
                .saturating_sub(MAX_ROOT_MESSAGES - messages.len()),
        );
    }
    let mut messages = messages
        .into_iter()
        .map(|message| message.message)
        .collect::<Vec<_>>();
    if missing_assistant_context {
        messages.insert(
            /*index*/ 0,
            GuardianRootMessage::IncompleteAssistantContext,
        );
    }
    if missing_verified_answers {
        messages.insert(
            /*index*/ 0,
            GuardianRootMessage::IncompleteVerifiedAnswers,
        );
    }
    if missing_root_instructions {
        messages.insert(
            /*index*/ 0,
            GuardianRootMessage::IncompleteRootInstructions,
        );
    }
    messages.insert(/*index*/ 0, GuardianRootMessage::RetainedContextScope);
    if !legacy_messages.is_empty() {
        legacy_messages.push_front(GuardianRootMessage::LegacyContextScope);
        legacy_messages.extend(messages);
        messages = legacy_messages.into_iter().collect();
    }
    PreparedRootContext {
        messages,
        missing_root_instructions,
        handoff_selection,
        latest_user_turn_id,
    }
}
