//! User-message models and helpers for the chat widget.
//!
//! The app-server preserves user input as structured chunks, while chat history
//! renders a single prompt row. This module owns the draft/message data models,
//! merge/remap behavior, display projection, and the small compare key used to
//! suppress duplicate rows for pending steers.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ops::Deref;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use crate::bottom_pane::CommandPrefixHandling;
use crate::bottom_pane::LocalImageAttachment;
use crate::bottom_pane::MentionBinding;
use crate::bottom_pane::QueuedInputAction;
use codex_app_server_protocol::ImageReference;
use codex_app_server_protocol::TextElement as AppServerTextElement;
use codex_app_server_protocol::UserInput;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::CollaborationModeMask;
use codex_protocol::models::local_image_label_text;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_protocol::user_input::ByteRange;
use codex_protocol::user_input::TextElement;
use codex_utils_plugins::mention_syntax::PLUGIN_TEXT_MENTION_SIGIL;
use codex_utils_plugins::mention_syntax::TOOL_MENTION_SIGIL;

use super::ChatWidget;
use super::StatusSurfaceOverrides;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct UserMessage {
    pub(crate) text: String,
    pub(crate) local_images: Vec<LocalImageAttachment>,
    /// Remote image attachments represented as URLs (for example data URLs)
    /// provided by app-server clients.
    ///
    /// Unlike `local_images`, these are not created by TUI image attach/paste
    /// flows. The TUI can restore and remove them while editing/backtracking.
    pub(crate) remote_image_urls: Vec<Arc<str>>,
    pub(crate) text_elements: Vec<TextElement>,
    pub(crate) mention_bindings: Vec<MentionBinding>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum UserMessageHistoryRecord {
    UserMessageText,
    Override(UserMessageHistoryOverride),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct UserMessageHistoryOverride {
    pub(super) text: String,
    pub(super) text_elements: Vec<TextElement>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ShellEscapePolicy {
    Allow,
    Disallow,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum UserMessageSource {
    StartupPrompt,
    Prompt,
    /// The arguments of a /plan command. Rejection must restore the command as well.
    InlinePlan,
    DirectEnter,
    QuestionAnswer,
    SafetyRecourse,
}

/// Whether a recovered message can be submitted without risking a duplicate.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum MessageDelivery {
    RestoreIfInterrupted(Vec<std::sync::Arc<str>>),
    /// An admitted steer awaiting its echo. Esc on its turn may request a retry.
    HeldSteer {
        client_id: String,
        turn_id: String,
    },
    /// Keep the receipt ID through handoff so a held echo can cancel an explicit retry.
    RetrySteer {
        client_id: String,
        turn_id: String,
        ready: bool,
    },
    AwaitingAttachment(Box<crate::app_command::AppCommand>),
    Unsent,
    AwaitingDispatch(DispatchReceipt),
    Unconfirmed(Option<String>),
}

/// Shared with snapshots taken while the command is in the app mailbox. Dispatch
/// records the client ID for reconciliation. Restoring the input first records None.
pub(super) type DispatchReceipt = std::sync::Arc<std::sync::OnceLock<Option<String>>>;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct QueuedUserMessage {
    pub(super) user_message: UserMessage,
    pub(super) prepared_images: Option<Vec<UserInput>>,
    pub(super) action: QueuedInputAction,
    pub(super) delivery: MessageDelivery,
    /// A recovered item must not replace a live draft, even if Esc changes its delivery.
    pub(super) protect_draft_on_recall: bool,
    /// Legacy echoes are ambiguous only among steers admitted to the same turn.
    pub(super) legacy_steer_turn: Option<String>,
    pub(super) pending_pastes: Vec<(String, String)>,
    pub(super) source: UserMessageSource,
}

impl QueuedUserMessage {
    pub(super) fn has_literal_prefix_on_recall(&self) -> bool {
        match self.action {
            QueuedInputAction::Literal => true,
            QueuedInputAction::Plain => self.user_message.text.trim_start().starts_with('/'),
            QueuedInputAction::ParseSlash
            | QueuedInputAction::PersistentCommand
            | QueuedInputAction::RunShell => false,
        }
    }

    pub(super) fn steer_turn_id(&self) -> Option<&str> {
        match &self.delivery {
            MessageDelivery::HeldSteer { turn_id, .. }
            | MessageDelivery::RetrySteer { turn_id, .. } => Some(turn_id),
            _ => None,
        }
    }

    pub(super) fn is_unconfirmed(&self) -> bool {
        matches!(
            self.delivery,
            MessageDelivery::Unconfirmed(_)
                | MessageDelivery::AwaitingDispatch(_)
                | MessageDelivery::HeldSteer { .. }
                | MessageDelivery::RetrySteer { ready: false, .. }
        )
    }

    pub(super) fn unconfirmed_user_message_id(&self) -> Option<&str> {
        match &self.delivery {
            MessageDelivery::Unconfirmed(id) => id.as_deref(),
            MessageDelivery::AwaitingDispatch(receipt) => receipt.get()?.as_deref(),
            MessageDelivery::HeldSteer { client_id, .. }
            | MessageDelivery::RetrySteer { client_id, .. } => Some(client_id),
            MessageDelivery::Unsent
            | MessageDelivery::RestoreIfInterrupted(_)
            | MessageDelivery::AwaitingAttachment(_) => None,
        }
    }

    pub(super) fn new(user_message: UserMessage, action: QueuedInputAction) -> Self {
        Self {
            user_message,
            prepared_images: None,
            action,
            delivery: MessageDelivery::Unsent,
            protect_draft_on_recall: false,
            legacy_steer_turn: None,
            pending_pastes: Vec::new(),
            source: UserMessageSource::Prompt,
        }
    }

    pub(super) fn into_user_message(self) -> UserMessage {
        self.user_message
    }
}

impl From<UserMessage> for QueuedUserMessage {
    fn from(user_message: UserMessage) -> Self {
        Self::new(user_message, QueuedInputAction::Plain)
    }
}

impl Deref for QueuedUserMessage {
    type Target = UserMessage;

    fn deref(&self) -> &Self::Target {
        &self.user_message
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QueueDrain {
    Continue,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(super) struct ThreadComposerState {
    pub(super) text: String,
    pub(super) command_prefix: CommandPrefixHandling,
    pub(super) disconnected_command: Option<crate::bottom_pane::DisconnectedCommandState>,
    pub(super) local_images: Vec<LocalImageAttachment>,
    pub(super) remote_image_urls: Vec<Arc<str>>,
    pub(super) text_elements: Vec<TextElement>,
    pub(super) mention_bindings: Vec<MentionBinding>,
    pub(super) pending_pastes: Vec<(String, String)>,
}

impl ThreadComposerState {
    pub(super) fn has_content(&self) -> bool {
        !self.text.is_empty()
            || !self.local_images.is_empty()
            || !self.remote_image_urls.is_empty()
            || !self.text_elements.is_empty()
            || !self.mention_bindings.is_empty()
            || !self.pending_pastes.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ThreadInputState {
    pub(crate) provider_error: Option<codex_app_server_protocol::ModelProviderError>,
    pub(crate) questions: Option<crate::bottom_pane::QuestionState>,
    pub(crate) pending_thread_settings:
        Option<codex_app_server_protocol::ThreadSettingsUpdatedNotification>,
    pub(super) initial_user_message: Option<UserMessage>,
    pub(super) startup_submission: Option<super::startup_submission::StartupSubmission>,
    pub(super) composer: Option<ThreadComposerState>,
    pub(super) safety_buffering_prompt: Option<UserMessage>,
    pub(super) safety_buffering_source: UserMessageSource,
    pub(crate) pending_steers: VecDeque<PendingSteer>,
    pub(super) rejected_steers_queue: VecDeque<UserMessage>,
    pub(super) rejected_steer_sources: VecDeque<UserMessageSource>,
    pub(super) rejected_steer_history_records: VecDeque<UserMessageHistoryRecord>,
    pub(super) queued_user_messages: VecDeque<QueuedUserMessage>,
    pub(super) queued_user_message_history_records: VecDeque<UserMessageHistoryRecord>,
    pub(crate) recovered_queue: bool,
    pub(crate) recovered_answers: bool,
    /// Reconcile delivery against resumed history after recovery or an idle thread switch.
    pub(crate) reconnect_pending: bool,
    pub(super) user_turn_pending_start: bool,
    pub(super) pending_user_message_client_id: Option<String>,
    pub(super) submit_pending_steers_after_interrupt: bool,
    pub(super) current_collaboration_mode: CollaborationMode,
    pub(super) active_collaboration_mask: Option<CollaborationModeMask>,
    pub(super) effort_before_persistent: HashMap<super::ModeKind, ReasoningEffortConfig>,
    pub(super) plan_mode_reasoning_effort: Option<ReasoningEffortConfig>,
    pub(super) status_surface_overrides: StatusSurfaceOverrides,
    pub(super) task_running: bool,
    pub(super) agent_turn_running: bool,
    pub(super) input_turn_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ThreadInputStateRestoreMode {
    pub(crate) preserve_in_flight_turn: bool,
}

impl UserMessage {
    /// Match before filtering. Dropping just the binding lets an identical later
    /// label claim its span when the remaining references are encoded.
    pub(super) fn retain_task_mentions(&mut self, supported: impl Fn(&str) -> bool) {
        let remove = |binding: &MentionBinding| {
            crate::task_mentions::valid_thread_path(&binding.path).is_some()
                && !supported(&binding.path)
        };
        if !self.mention_bindings.iter().any(remove) {
            return;
        }
        let mut unbound = HashSet::new();
        let mut elements = app_server_text_elements(&self.text_elements);
        self.text = crate::mention_codec::rewrite_mention_elements(
            &self.text,
            &mut elements,
            &self.mention_bindings,
            |binding, start| {
                if !remove(binding) {
                    return None;
                }
                unbound.insert(start);
                Some(format!(
                    "@{}",
                    crate::task_mentions::inert_title(&binding.mention)
                ))
            },
        );
        self.text_elements = self
            .text_elements
            .iter()
            .zip(elements)
            .filter(|(original, _)| !unbound.contains(&original.byte_range.start))
            .map(|(_, rebased)| rebased.into())
            .collect();
        self.mention_bindings.retain(|binding| !remove(binding));
    }

    pub(super) fn prepend_prefix(&mut self, prefix: &str) {
        self.text.insert_str(0, prefix);
        for element in &mut self.text_elements {
            element.byte_range.start += prefix.len();
            element.byte_range.end += prefix.len();
        }
    }

    /// Reconstruct the command as typed, including after asynchronous image preparation.
    pub(super) fn for_retry(
        self,
        history_record: &UserMessageHistoryRecord,
        source: UserMessageSource,
    ) -> Self {
        let mut message = user_message_for_restore(self, history_record);
        if source == UserMessageSource::InlinePlan {
            message.prepend_prefix("/plan ");
        } else if crate::bottom_pane::prompt_args::parse_slash_name(&message.text)
            .is_some_and(|(name, _, _)| !name.contains('/'))
        {
            // The composer trims an escaped slash before sending a literal prompt.
            message.prepend_prefix(" ");
        }
        message
    }
}

impl From<String> for UserMessage {
    fn from(text: String) -> Self {
        Self {
            text,
            local_images: Vec::new(),
            remote_image_urls: Vec::new(),
            // Plain text conversion has no UI element ranges.
            text_elements: Vec::new(),
            mention_bindings: Vec::new(),
        }
    }
}

impl From<&str> for UserMessage {
    fn from(text: &str) -> Self {
        Self {
            text: text.to_string(),
            local_images: Vec::new(),
            remote_image_urls: Vec::new(),
            // Plain text conversion has no UI element ranges.
            text_elements: Vec::new(),
            mention_bindings: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PendingSteer {
    /// Preserved across request retries and thread switches until this submission commits.
    pub(crate) client_id: String,
    /// The admission identifies the turn whose interruption can discard this input.
    pub(super) admitted_turn_id: Option<String>,
    pub(super) retry_on_interrupt: bool,
    /// After a stream gap, only a matching receipt can release queued follow-ups.
    pub(super) needs_confirmation: bool,
    pub(super) optimistically_rendered: bool,
    pub(super) user_message: UserMessage,
    pub(super) history_record: UserMessageHistoryRecord,
    pub(super) source: UserMessageSource,
    pub(super) compare_key: PendingSteerCompareKey,
}

pub(crate) fn create_initial_user_message(
    text: Option<String>,
    local_image_paths: Vec<PathBuf>,
    text_elements: Vec<TextElement>,
) -> Option<UserMessage> {
    let text = text.unwrap_or_default();
    if text.is_empty() && local_image_paths.is_empty() {
        None
    } else {
        let local_images = local_image_paths
            .into_iter()
            .enumerate()
            .map(|(idx, path)| LocalImageAttachment {
                placeholder: local_image_label_text(idx + 1),
                path,
            })
            .collect();
        Some(UserMessage {
            text,
            local_images,
            remote_image_urls: Vec::new(),
            text_elements,
            mention_bindings: Vec::new(),
        })
    }
}

fn append_text_with_rebased_elements(
    target_text: &mut String,
    target_text_elements: &mut Vec<TextElement>,
    text: &str,
    text_elements: impl IntoIterator<Item = TextElement>,
) {
    let offset = target_text.len();
    target_text.push_str(text);
    target_text_elements.extend(text_elements.into_iter().map(|mut element| {
        element.byte_range.start += offset;
        element.byte_range.end += offset;
        element
    }));
}

pub(super) fn app_server_text_elements(elements: &[TextElement]) -> Vec<AppServerTextElement> {
    elements.iter().cloned().map(Into::into).collect()
}

fn build_placeholder_mapping(
    local_images: Vec<LocalImageAttachment>,
    next_label: &mut usize,
) -> (HashMap<String, String>, Vec<LocalImageAttachment>) {
    let mut mapping: HashMap<String, String> = HashMap::new();
    let mut remapped_images = Vec::new();
    for attachment in local_images {
        let new_placeholder = local_image_label_text(*next_label);
        *next_label += 1;
        mapping.insert(attachment.placeholder.clone(), new_placeholder.clone());
        remapped_images.push(LocalImageAttachment {
            placeholder: new_placeholder,
            path: attachment.path,
        });
    }
    (mapping, remapped_images)
}

fn remap_placeholders_in_text(
    text: String,
    text_elements: Vec<TextElement>,
    mapping: &HashMap<String, String>,
) -> (String, Vec<TextElement>) {
    if mapping.is_empty() {
        return (text, text_elements);
    }

    let mut elements = text_elements;
    elements.sort_by_key(|elem| elem.byte_range.start);

    let mut cursor = 0usize;
    let mut rebuilt = String::new();
    let mut rebuilt_elements = Vec::new();
    for mut elem in elements {
        let start = elem.byte_range.start.min(text.len());
        let end = elem.byte_range.end.min(text.len());
        if let Some(segment) = text.get(cursor..start) {
            rebuilt.push_str(segment);
        }

        let original = text.get(start..end).unwrap_or("");
        let placeholder = elem.placeholder(&text);
        let replacement = placeholder
            .and_then(|ph| mapping.get(ph))
            .map(String::as_str)
            .unwrap_or(original);

        let elem_start = rebuilt.len();
        rebuilt.push_str(replacement);
        let elem_end = rebuilt.len();

        if let Some(remapped) = placeholder.and_then(|ph| mapping.get(ph)) {
            elem.set_placeholder(Some(remapped.clone()));
        }
        elem.byte_range = (elem_start..elem_end).into();
        rebuilt_elements.push(elem);
        cursor = end;
    }
    if let Some(segment) = text.get(cursor..) {
        rebuilt.push_str(segment);
    }

    (rebuilt, rebuilt_elements)
}

pub(super) fn remap_colliding_paste_placeholders(
    mut message: UserMessage,
    mut pending_pastes: Vec<(String, String)>,
    used: &mut HashSet<String>,
) -> (UserMessage, Vec<(String, String)>) {
    let mut mapping = HashMap::new();
    for (placeholder, text) in &mut pending_pastes {
        if used.insert(placeholder.clone()) {
            continue;
        }

        let base = format!("[Pasted Content {} chars]", text.chars().count());
        let mut suffix = 2;
        let replacement = loop {
            let candidate = format!("{base} #{suffix}");
            if used.insert(candidate.clone()) {
                break candidate;
            }
            suffix += 1;
        };
        mapping.insert(placeholder.clone(), replacement.clone());
        *placeholder = replacement;
    }
    (message.text, message.text_elements) =
        remap_placeholders_in_text(message.text, message.text_elements, &mapping);
    (message, pending_pastes)
}

// When merging multiple queued drafts (e.g., after interrupt), each draft starts numbering
// its attachments at [Image #1]. Reassign placeholder labels based on the attachment list so
// the combined local_image_paths order matches the labels, even if placeholders were moved
// in the text (e.g., [Image #2] appearing before [Image #1]). Apply the same remapping to
// history overrides so restored drafts and rendered transcript entries agree.
fn remap_placeholders_for_message_and_history_record(
    message: UserMessage,
    history_record: UserMessageHistoryRecord,
    next_label: &mut usize,
) -> (UserMessage, UserMessageHistoryRecord) {
    let UserMessage {
        text,
        text_elements,
        local_images,
        remote_image_urls,
        mention_bindings,
    } = message;
    let (mapping, remapped_images) = build_placeholder_mapping(local_images, next_label);
    let (text, text_elements) = remap_placeholders_in_text(text, text_elements, &mapping);
    let history_record = match history_record {
        UserMessageHistoryRecord::Override(history) if !history.text.is_empty() => {
            let (text, text_elements) =
                remap_placeholders_in_text(history.text, history.text_elements, &mapping);
            UserMessageHistoryRecord::Override(UserMessageHistoryOverride {
                text,
                text_elements,
            })
        }
        record => record,
    };

    (
        UserMessage {
            text,
            local_images: remapped_images,
            remote_image_urls,
            text_elements,
            mention_bindings,
        },
        history_record,
    )
}

#[cfg(test)]
pub(super) fn remap_placeholders_for_message(
    message: UserMessage,
    next_label: &mut usize,
) -> UserMessage {
    remap_placeholders_for_message_and_history_record(
        message,
        UserMessageHistoryRecord::UserMessageText,
        next_label,
    )
    .0
}

fn remap_user_messages_with_history_records(
    messages: Vec<(UserMessage, UserMessageHistoryRecord)>,
) -> Vec<(UserMessage, UserMessageHistoryRecord)> {
    let total_remote_images = messages
        .iter()
        .map(|(message, _)| message.remote_image_urls.len())
        .sum::<usize>();
    let mut next_image_label = total_remote_images + 1;
    messages
        .into_iter()
        .map(|(message, history_record)| {
            remap_placeholders_for_message_and_history_record(
                message,
                history_record,
                &mut next_image_label,
            )
        })
        .collect()
}

pub(super) fn merge_user_messages(messages: Vec<UserMessage>) -> UserMessage {
    let messages = remap_user_messages_with_history_records(
        messages
            .into_iter()
            .map(|message| (message, UserMessageHistoryRecord::UserMessageText))
            .collect(),
    );
    merge_remapped_user_messages(messages.into_iter().map(|(message, _)| message))
}

fn merge_remapped_user_messages(messages: impl IntoIterator<Item = UserMessage>) -> UserMessage {
    let mut combined = UserMessage {
        text: String::new(),
        text_elements: Vec::new(),
        local_images: Vec::new(),
        remote_image_urls: Vec::new(),
        mention_bindings: Vec::new(),
    };

    for (idx, message) in messages.into_iter().enumerate() {
        if idx > 0 {
            combined.text.push('\n');
        }
        let UserMessage {
            text,
            text_elements,
            local_images,
            remote_image_urls,
            mention_bindings,
        } = message;
        append_text_with_rebased_elements(
            &mut combined.text,
            &mut combined.text_elements,
            &text,
            text_elements,
        );
        combined.local_images.extend(local_images);
        combined.remote_image_urls.extend(remote_image_urls);
        combined.mention_bindings.extend(mention_bindings);
    }

    combined
}

pub(super) fn user_message_for_restore(
    mut message: UserMessage,
    history_record: &UserMessageHistoryRecord,
) -> UserMessage {
    match history_record {
        UserMessageHistoryRecord::Override(history) if !history.text.is_empty() => UserMessage {
            text: history.text.clone(),
            text_elements: history.text_elements.clone(),
            ..message
        },
        UserMessageHistoryRecord::Override(_) | UserMessageHistoryRecord::UserMessageText => {
            if let Some(text) = crate::async_question_reply::editable_text(&message.text) {
                message.text = text;
                message.text_elements.clear();
            }
            message
        }
    }
}

pub(super) fn user_message_preview_text(
    message: &UserMessage,
    history_record: Option<&UserMessageHistoryRecord>,
) -> String {
    match history_record {
        Some(UserMessageHistoryRecord::Override(history)) if !history.text.is_empty() => {
            history.text.clone()
        }
        Some(UserMessageHistoryRecord::Override(_))
        | Some(UserMessageHistoryRecord::UserMessageText)
        | None => crate::async_question_reply::display_text(&message.text)
            .unwrap_or_else(|| message.text.clone()),
    }
}

pub(super) fn user_message_display_for_history(
    message: UserMessage,
    history_record: &UserMessageHistoryRecord,
) -> UserMessageDisplay {
    let message = match history_record {
        UserMessageHistoryRecord::UserMessageText => message,
        UserMessageHistoryRecord::Override(_) => user_message_for_restore(message, history_record),
    };
    ChatWidget::user_message_display_from_parts(
        message.text,
        message.text_elements,
        message
            .local_images
            .into_iter()
            .map(|image| image.path)
            .collect(),
        message.remote_image_urls,
    )
}

pub(super) fn merge_user_messages_with_history_record(
    messages: Vec<(UserMessage, UserMessageHistoryRecord)>,
) -> (UserMessage, UserMessageHistoryRecord) {
    let messages = remap_user_messages_with_history_records(messages);
    let history_record = if messages
        .iter()
        .all(|(_, record)| *record == UserMessageHistoryRecord::UserMessageText)
    {
        UserMessageHistoryRecord::UserMessageText
    } else {
        let mut history_text = String::new();
        let mut history_text_elements = Vec::new();
        let mut history_segment_count = 0usize;
        let mut append_history_segment = |text: &str, text_elements: Vec<TextElement>| {
            if history_segment_count > 0 {
                history_text.push('\n');
            }
            append_text_with_rebased_elements(
                &mut history_text,
                &mut history_text_elements,
                text,
                text_elements,
            );
            history_segment_count += 1;
        };
        for (message, record) in &messages {
            match record {
                UserMessageHistoryRecord::Override(history) if !history.text.is_empty() => {
                    append_history_segment(&history.text, history.text_elements.clone());
                }
                UserMessageHistoryRecord::Override(_) if message.text.is_empty() => {}
                UserMessageHistoryRecord::Override(_)
                | UserMessageHistoryRecord::UserMessageText => {
                    append_history_segment(&message.text, message.text_elements.clone());
                }
            }
        }
        UserMessageHistoryRecord::Override(UserMessageHistoryOverride {
            text: history_text,
            text_elements: history_text_elements,
        })
    };

    (
        merge_remapped_user_messages(messages.into_iter().map(|(message, _)| message)),
        history_record,
    )
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UserMessageDisplay {
    pub(crate) message: String,
    // Keep distinct replies distinct when their visible question and answer text match.
    pub(super) replies: Vec<crate::async_question_reply::AsyncQuestionReply>,
    pub(crate) remote_image_urls: Vec<Arc<str>>,
    pub(crate) local_images: Vec<PathBuf>,
    pub(crate) text_elements: Vec<TextElement>,
}

impl UserMessageDisplay {
    pub(crate) fn editable_reply_text(&self) -> Option<String> {
        (!self.replies.is_empty())
            .then(|| crate::async_question_reply::editable_replies(&self.replies))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum MentionProjection {
    Unchanged,
    Cloud { plugins_enabled: bool },
}

impl MentionProjection {
    /// Give Desktop's Cloud links the same spans as links inserted by the TUI.
    pub(crate) fn annotate(self, items: &[UserInput]) -> Option<Vec<UserInput>> {
        let Self::Cloud { plugins_enabled } = self else {
            return None;
        };
        if !items.iter().any(|item| {
        matches!(item, UserInput::Text { text, .. }
            if text.contains("app://") || text.contains("skill://") || plugins_enabled && text.contains("plugin://"))
    }) {
        return None;
    }

        let text = items
            .iter()
            .filter_map(|item| match item {
                UserInput::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        let (request, request_start) =
            crate::user_prompt::extract_prompt_request_with_offset(&text);
        let mut annotated = None;
        for (range, label) in crate::mention_codec::inline_cloud_mentions(request, plugins_enabled)
        {
            annotate_mention_element(
                items,
                &mut annotated,
                request_start + range.start..request_start + range.end,
                Some(label),
            );
        }
        annotated
    }
}

fn annotate_mention_element(
    items: &[UserInput],
    annotated: &mut Option<Vec<UserInput>>,
    range: Range<usize>,
    placeholder: Option<String>,
) {
    let mut offset = 0;
    for (index, item) in annotated.as_deref().unwrap_or(items).iter().enumerate() {
        let UserInput::Text {
            text,
            text_elements,
        } = item
        else {
            continue;
        };
        let base = offset;
        offset += text.len();
        if range.start < base || range.end > offset {
            continue;
        }
        let start = range.start - base;
        let end = range.end - base;
        if text.get(start..end).is_none()
            || text_elements
                .iter()
                .any(|element| start < element.byte_range.end && element.byte_range.start < end)
        {
            return;
        }
        let insert_at = text_elements.partition_point(|element| element.byte_range.start < start);
        let items = annotated.get_or_insert_with(|| items.to_vec());
        if let UserInput::Text { text_elements, .. } = &mut items[index] {
            text_elements.insert(
                insert_at,
                AppServerTextElement::new(
                    codex_app_server_protocol::ByteRange { start, end },
                    placeholder,
                ),
            );
        }
        return;
    }
}

#[cfg(test)]
pub(crate) fn mention_bindings_from_user_inputs(items: &[UserInput]) -> Vec<MentionBinding> {
    recalled_mentions(items).0
}

/// Supply missing editable spans before the display decoder rebases them around wire links.
pub(crate) fn recalled_mentions(items: &[UserInput]) -> (Vec<MentionBinding>, Vec<TextElement>) {
    // Compare all positions in the wire text. Display text can omit context and shorten links.
    let mut raw_text = String::new();
    let mut text_parts = Vec::new();
    for item in items {
        if let UserInput::Text {
            text,
            text_elements,
        } = item
        {
            text_parts.push((raw_text.len(), text.as_str(), text_elements));
            raw_text.push_str(text);
        }
    }
    let (_, request_start) = crate::user_prompt::extract_prompt_request_with_offset(&raw_text);
    let mut claimed = HashSet::new();
    let mut spans = Vec::new();
    let selected_position = |sigil: char, mention: &str, claimed: &HashSet<usize>| {
        let token = format!("{sigil}{mention}");
        text_parts.iter().find_map(|(offset, text, elements)| {
            elements.iter().find_map(|element| {
                let start = element.byte_range.start;
                (!claimed.contains(&(offset + start))
                    && offset + start >= request_start
                    && text.get(start..element.byte_range.end) == Some(token.as_str()))
                .then_some(offset + start)
            })
        })
    };
    let native_position = |sigil: char, mention: &str, claimed: &HashSet<usize>| {
        let token = format!("{sigil}{mention}");
        selected_position(sigil, mention, claimed).or_else(|| {
            let mut cursor = request_start;
            while let Some(range) =
                crate::bottom_pane::find_next_mention_token_range(&raw_text, &token, cursor)
            {
                if !claimed.contains(&range.start)
                    && text_parts.iter().all(|(offset, _, elements)| {
                        elements.iter().all(|element| {
                            range.start >= offset.saturating_add(element.byte_range.end)
                                || range.end <= offset.saturating_add(element.byte_range.start)
                        })
                    })
                {
                    return Some(range.start);
                }
                cursor = range.end;
            }
            None
        })
    };
    let mut mention_bindings = Vec::new();
    for &(offset, text, text_elements) in &text_parts {
        for element in text_elements {
            let start = element.byte_range.start;
            if offset + start >= request_start
                && let Some(placeholder) = element.placeholder()
                && let Some(binding) = crate::mention_codec::linked_mention_element(
                    text,
                    start..element.byte_range.end,
                    placeholder,
                )
            {
                mention_bindings.push((offset + start, binding));
            }
        }
    }
    let linked_count = mention_bindings.len();
    for item in items {
        let binding = match item {
            UserInput::Skill { name, path } => Some(MentionBinding {
                sigil: TOOL_MENTION_SIGIL,
                mention: name.clone(),
                path: path.to_string_lossy().into_owned(),
            }),
            UserInput::Mention { name, path } => {
                let (sigil, mention) = if let Some(plugin_id) = path.strip_prefix("plugin://") {
                    let primary = plugin_id
                        .split_once('@')
                        .map_or(plugin_id, |(slug, _)| slug);
                    let alternate = name.as_str();
                    let generated = crate::bottom_pane::plugin_mention_name(primary, alternate);
                    let candidates = [
                        (PLUGIN_TEXT_MENTION_SIGIL, primary),
                        (TOOL_MENTION_SIGIL, primary),
                        (PLUGIN_TEXT_MENTION_SIGIL, alternate),
                        (TOOL_MENTION_SIGIL, alternate),
                        (PLUGIN_TEXT_MENTION_SIGIL, generated.as_str()),
                    ];
                    let (sigil, label) = candidates
                        .into_iter()
                        .find(|(sigil, label)| selected_position(*sigil, label, &claimed).is_some())
                        .or_else(|| {
                            candidates.into_iter().find(|(sigil, label)| {
                                native_position(*sigil, label, &claimed).is_some()
                            })
                        })
                        .unwrap_or((TOOL_MENTION_SIGIL, primary));
                    (sigil, label.to_string())
                } else if path.starts_with("app://") {
                    (
                        TOOL_MENTION_SIGIL,
                        codex_connectors::metadata::connector_mention_slug_from_name(name),
                    )
                } else {
                    (TOOL_MENTION_SIGIL, name.clone())
                };
                Some(MentionBinding {
                    sigil,
                    mention,
                    path: path.clone(),
                })
            }
            UserInput::Text { .. }
            | UserInput::Image { .. }
            | UserInput::LocalImage { .. }
            | UserInput::Audio { .. }
            | UserInput::LocalAudio { .. } => None,
        };
        let Some(binding) = binding else { continue };
        // Only local plugin links can carry the activation fallback. A remote
        // plugin ID may also belong to a separate, unlinked selection.
        let local_plugin = binding
            .path
            .strip_prefix("plugin://")
            .is_some_and(|id| codex_plugin::PluginId::parse(id).is_ok());
        if (local_plugin
            || (binding.sigil == TOOL_MENTION_SIGIL
                && codex_core_plugins::remote::is_cloud_skill_uri(&binding.path)))
            && selected_position(binding.sigil, &binding.mention, &claimed).is_none()
            && mention_bindings[..linked_count]
                .iter()
                .any(|(_, linked)| linked.path == binding.path)
        {
            continue;
        }
        if let Some(position) = native_position(binding.sigil, &binding.mention, &claimed) {
            if selected_position(binding.sigil, &binding.mention, &claimed).is_none() {
                let end = position + binding.sigil.len_utf8() + binding.mention.len();
                spans.push(TextElement::new(
                    (position..end).into(),
                    Some(raw_text[position..end].to_string()),
                ));
            }
            claimed.insert(position);
            mention_bindings.push((position, binding));
        } else if !crate::mention_codec::is_cloud_plugin_mention_path(&binding.path) {
            mention_bindings.push((usize::MAX, binding));
        }
    }
    let mut positions: HashMap<&str, Vec<usize>> = HashMap::new();
    for (offset, text, text_elements) in text_parts {
        for element in text_elements {
            let start = element.byte_range.start;
            if !claimed.contains(&(offset + start))
                && offset + start >= request_start
                && let Some(token) = text.get(start..element.byte_range.end)
                && token.starts_with(['$', '@'])
                && element.placeholder().is_none_or(|label| label == token)
            {
                positions.entry(token).or_default().push(offset + start);
            }
        }
    }
    // Submission deduplicates native inputs. Restore their repeated selections so a
    // same-name linked plugin keeps its position when the composer rebinds by label.
    let mut plugin_tokens: HashMap<_, Vec<usize>> = mention_bindings
        .iter()
        .filter(|(_, b)| crate::mention_codec::is_cloud_plugin_mention_path(&b.path))
        .map(|(_, b)| (format!("{}{}", b.sigil, b.mention), Vec::new()))
        .collect();
    for (index, (_, binding)) in mention_bindings.iter().enumerate().skip(linked_count) {
        let token = format!("{}{}", binding.sigil, binding.mention);
        if let Some(indices) = plugin_tokens.get_mut(&token) {
            indices.push(index);
        }
    }
    let mut unassigned = HashSet::new();
    for (token, group) in plugin_tokens {
        let Some(extra) = positions.remove(token.as_str()) else {
            continue;
        };
        if let [index] = group.as_slice()
            && !mention_bindings[*index].1.path.starts_with("plugin://")
        {
            let binding = mention_bindings[*index].1.clone();
            mention_bindings.extend(extra.into_iter().map(|start| (start, binding.clone())));
        } else {
            // Older turns omitted unavailable plugins. Even the first matching
            // span may belong to a missing ID. Keep the text and any explicit links.
            unassigned.extend(extra);
            for index in group {
                let (start, binding) = &mention_bindings[index];
                if binding.path.starts_with("plugin://") {
                    unassigned.insert(*start);
                }
            }
        }
    }
    // An app-server client can supply both the link and its spans. Keep the
    // displayed title inert on prompt recall or edit until the user selects it.
    mention_bindings.retain(|(start, binding)| {
        if binding
            .path
            .starts_with(crate::task_mentions::CLOUD_THREAD_PREFIX)
        {
            unassigned.insert(*start);
            return false;
        }
        !unassigned.contains(start)
    });
    mention_bindings.sort_by_key(|(position, _)| *position);
    let bindings = mention_bindings
        .into_iter()
        .map(|(_, binding)| binding)
        .collect();
    let display = ChatWidget::display_with_recalled_spans(items, spans, &unassigned);
    (bindings, display.text_elements)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingSteerCompareKey {
    pub(super) message: String,
    pub(super) image_count: usize,
}

impl ChatWidget {
    pub(crate) fn mention_projection(&self) -> MentionProjection {
        if self.thread_params_mode == crate::ThreadParamsMode::Cloud {
            MentionProjection::Cloud {
                plugins_enabled: self
                    .config
                    .features
                    .enabled(codex_features::Feature::Plugins),
            }
        } else {
            MentionProjection::Unchanged
        }
    }

    pub(super) fn user_message_display_from_parts(
        message: String,
        text_elements: Vec<TextElement>,
        local_images: Vec<PathBuf>,
        remote_image_urls: Vec<Arc<str>>,
    ) -> UserMessageDisplay {
        let replies = crate::async_question_reply::parse(&message);
        let (message, prompt_request_offset) =
            crate::user_prompt::extract_prompt_request_with_offset(&message);
        if let Some(replies) = replies.or_else(|| crate::async_question_reply::parse(message)) {
            return UserMessageDisplay {
                message: crate::async_question_reply::display_replies(&replies),
                replies,
                text_elements: Vec::new(),
                local_images,
                remote_image_urls,
            };
        }
        let prompt_request_end = prompt_request_offset + message.len();
        // Prompt context uses the same delimiter and stripping behavior as the desktop app and IDE
        // extension. The raw user message goes to the agent, but every surface renders only the
        // request after that delimiter, so keep elements inside the visible request and shift their
        // byte ranges to match.
        let text_elements = text_elements
            .into_iter()
            .filter_map(|element| {
                let range = element.byte_range;
                if range.start < prompt_request_offset || range.end > prompt_request_end {
                    return None;
                }

                Some(element.map_range(|range| ByteRange {
                    start: range.start - prompt_request_offset,
                    end: range.end - prompt_request_offset,
                }))
            })
            .collect();

        UserMessageDisplay {
            message: message.to_string(),
            replies: Vec::new(),
            remote_image_urls,
            local_images,
            text_elements,
        }
    }

    /// Build the legacy content key for app servers that do not echo submission IDs.
    pub(super) fn pending_steer_compare_key_from_items(
        items: &[UserInput],
    ) -> PendingSteerCompareKey {
        let mut message = String::new();
        let mut image_count = 0;

        for item in items {
            match item {
                UserInput::Text { text, .. } => message.push_str(text),
                UserInput::Image { .. } | UserInput::LocalImage { .. } => image_count += 1,
                UserInput::Audio { .. } // TODO: Include audio inputs in pending steer comparison.
                | UserInput::LocalAudio { .. } // TODO: Include audio inputs in pending steer comparison.
                | UserInput::Skill { .. }
                | UserInput::Mention { .. } => {}
            }
        }

        PendingSteerCompareKey {
            message,
            image_count,
        }
    }

    pub(crate) fn user_message_display_from_inputs(items: &[UserInput]) -> UserMessageDisplay {
        Self::display_with_recalled_spans(items, Vec::new(), &HashSet::new())
    }

    fn display_with_recalled_spans(
        items: &[UserInput],
        spans: Vec<TextElement>,
        unassigned: &HashSet<usize>,
    ) -> UserMessageDisplay {
        if items
            .iter()
            .any(|item| matches!(item, UserInput::Audio { .. } | UserInput::LocalAudio { .. }))
        {
            tracing::warn!("audio user inputs are not supported by the TUI and will be omitted");
        }
        // TODO(kc) preserve file-backed images when the TUI can resolve or replay them.
        if items.iter().any(|item| {
            matches!(
                item,
                UserInput::Image {
                    image: ImageReference::File { .. },
                    ..
                }
            )
        }) {
            tracing::warn!(
                "file-backed image inputs are not supported by the TUI and will be omitted"
            );
        }
        let mut message = String::new();
        let mut remote_image_urls = Vec::new();
        let mut local_images = Vec::new();
        let mut text_elements = Vec::new();

        for item in items {
            match item {
                UserInput::Text {
                    text,
                    text_elements: current_text_elements,
                    ..
                } => append_text_with_rebased_elements(
                    &mut message,
                    &mut text_elements,
                    text,
                    current_text_elements.iter().map(|element| {
                        let range = element.byte_range.clone();
                        TextElement::new(
                            range.clone().into(),
                            element
                                .placeholder()
                                .or_else(|| text.get(range.start..range.end))
                                .map(str::to_string),
                        )
                    }),
                ),
                UserInput::Image {
                    image: ImageReference::Inline { url },
                    ..
                } => remote_image_urls.push(url.clone()),
                UserInput::Image {
                    image: ImageReference::File { .. },
                    ..
                } => {}
                UserInput::LocalImage { path, .. } => local_images.push(path.clone()),
                UserInput::Audio { .. } // TODO: Include audio inputs in the user message display.
                | UserInput::LocalAudio { .. } // TODO: Include audio inputs in the user message display.
                | UserInput::Skill { .. }
                | UserInput::Mention { .. } => {}
            }
        }

        if !spans.is_empty() {
            text_elements.extend(spans);
            text_elements.sort_by_key(|element| element.byte_range.start);
        }
        (message, text_elements) = crate::task_mentions::decode_mention_links_omitting_spans(
            &message,
            text_elements,
            unassigned,
        );

        Self::user_message_display_from_parts(
            message,
            text_elements,
            local_images,
            remote_image_urls,
        )
    }
}

pub(super) fn remove_confirmed_queued_messages(
    messages: &mut VecDeque<QueuedUserMessage>,
    history: &mut VecDeque<UserMessageHistoryRecord>,
    confirmed_ids: &[String],
) {
    let mut index = 0;
    messages.retain(|message| {
        let confirmed = message
            .unconfirmed_user_message_id()
            .is_some_and(|id| confirmed_ids.iter().any(|confirmed_id| confirmed_id == id));
        if confirmed {
            history.remove(index);
        } else {
            index += 1;
        }
        !confirmed
    });
}

impl ThreadInputState {
    /// Manual reopen replays history before restoring the queue. Check the turn that
    /// owned the input, even when another client requested the stop.
    pub(crate) fn reconcile_reopened_queue<'a>(
        &mut self,
        turns: impl DoubleEndedIterator<Item = &'a codex_app_server_protocol::Turn> + Clone,
    ) {
        use codex_app_server_protocol::TurnStatus;

        let owner = |id: &str| turns.clone().rfind(|turn| turn.id == id);
        self.recovered_queue |= self.queued_user_messages.iter().any(|message| {
            message.protect_draft_on_recall
                && match &message.delivery {
                    MessageDelivery::Unsent => self
                        .input_turn_id
                        .as_deref()
                        .and_then(owner)
                        .is_some_and(|t| t.status == TurnStatus::Interrupted),
                    // Keep a prior interrupt hold unless history settles every tagged turn.
                    MessageDelivery::RestoreIfInterrupted(ids) => ids.iter().any(|id| {
                        owner(id).is_none_or(|t| {
                            !matches!(t.status, TurnStatus::Completed | TurnStatus::Failed)
                        })
                    }),
                    _ => false,
                }
        });
    }

    pub(crate) fn reconcile_confirmed_messages(&mut self, confirmed_ids: &[String]) {
        self.pending_steers
            .retain(|steer| !confirmed_ids.contains(&steer.client_id));
        self.submit_pending_steers_after_interrupt &= !self.pending_steers.is_empty();
        remove_confirmed_queued_messages(
            &mut self.queued_user_messages,
            &mut self.queued_user_message_history_records,
            confirmed_ids,
        );
    }

    pub(crate) fn has_unsent_input(&self) -> bool {
        self.composer.is_some()
            || !self.queued_user_messages.is_empty()
            || !self.rejected_steers_queue.is_empty()
    }

    pub(crate) fn has_unconfirmed_messages(&self) -> bool {
        self.queued_user_messages
            .iter()
            .any(QueuedUserMessage::is_unconfirmed)
    }
}
