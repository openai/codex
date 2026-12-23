use super::ConversationMessage;
use super::ImportedExternalAgentSession;
use super::MessageRole;
use super::SessionRecordFormat;
use super::records_cla;
use super::records_cur;
use super::summarize_for_label;
use super::title::IMPORTED_SESSION_FALLBACK_TITLE;
use super::title::SessionTitleCandidates;
use super::title::fallback_title_from_user_message;
use codex_context_fragments::AnnotatedContent;
use codex_context_fragments::COMPACTION_SUMMARY_KIND;
use codex_context_fragments::message_from_parts;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ContentItemMetadata;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AgentMessageEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TokenCountEvent;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TokenUsageInfo;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnStartedEvent;
use codex_protocol::protocol::UserMessageEvent;
use codex_rollout::CompactedItem;
use codex_rollout::ResponseItemEnvelope;
use codex_rollout::RolloutItem;
use codex_utils_output_truncation::approx_tokens_from_byte_count_i64;
use std::collections::BTreeSet;
use std::io;
use std::path::Path;

pub(super) const EXTERNAL_SESSION_IMPORTED_MARKER: &str = "<EXTERNAL SESSION IMPORTED>";

#[cfg(test)]
fn load_session_for_import(path: &Path) -> io::Result<Option<ImportedExternalAgentSession>> {
    Ok(load_session_for_import_with_content_sha256(
        path,
        SessionRecordFormat::Cla,
        /*fallback_cwd*/ None,
    )?
    .map(|(session, _content_sha256, _attributed_mcp_server_ids)| session))
}

pub(crate) fn load_session_for_import_with_content_sha256(
    path: &Path,
    record_format: SessionRecordFormat,
    fallback_cwd: Option<&Path>,
) -> io::Result<Option<(ImportedExternalAgentSession, String, BTreeSet<String>)>> {
    let parsed = match record_format {
        SessionRecordFormat::Cla => records_cla::read_session_import(path)?,
        SessionRecordFormat::Cur => records_cur::read_session_import(path, fallback_cwd)?,
    };
    let Some(cwd) = parsed.cwd else {
        return Ok(None);
    };
    let attributed_mcp_server_ids = parsed.attributed_mcp_server_ids;
    let messages = parsed.messages;
    let mut user_messages = messages
        .iter()
        .filter(|message| {
            matches!(
                message.role,
                MessageRole::User | MessageRole::CompactSummary
            )
        })
        .map(|message| message.text.as_str());
    let first_user_message_text = user_messages.clone().next();
    let first_user_message = first_user_message_text.map(summarize_for_label);
    let fallback_title = user_messages
        .find_map(fallback_title_from_user_message)
        .or_else(|| first_user_message_text.map(|_| IMPORTED_SESSION_FALLBACK_TITLE.to_string()));
    let title = SessionTitleCandidates {
        custom_title: parsed.custom_title,
        ai_title: parsed.ai_title,
        fallback_title,
    }
    .select();
    let rollout_items = rollout_items_from_messages(messages);
    if rollout_items.is_empty() {
        return Ok(None);
    }
    Ok(Some((
        ImportedExternalAgentSession {
            cwd,
            title,
            first_user_message,
            rollout_items,
        },
        parsed.content_sha256,
        attributed_mcp_server_ids,
    )))
}

pub(super) fn rollout_items_from_messages(messages: Vec<ConversationMessage>) -> Vec<RolloutItem> {
    let mut items = Vec::new();
    let mut current_turn = None;
    let mut window_number = 0;
    let mut user_turn_count = 0usize;
    let completed_at = messages.last().and_then(|message| message.timestamp);

    for message in messages {
        match message.role {
            MessageRole::User | MessageRole::CompactSummary => {
                let started_at = message.timestamp;
                if let Some((turn_id, previous_started_at)) = current_turn.take() {
                    items.push(turn_complete_item(
                        turn_id,
                        previous_started_at,
                        /*completed_at*/ None,
                    ));
                }
                user_turn_count += 1;
                let turn_id = format!("external-import-turn-{user_turn_count}");
                items.push(RolloutItem::EventMsg(EventMsg::TurnStarted(
                    TurnStartedEvent {
                        turn_attribution: None,
                        turn_id: turn_id.clone(),
                        client_turn_id: None,
                        root_turn_id: None,
                        trace_id: None,
                        started_at,
                        model_context_window: None,
                        collaboration_mode_kind: Default::default(),
                    },
                )));
                items.push(RolloutItem::EventMsg(EventMsg::UserMessage(
                    UserMessageEvent {
                        message: message.text.clone(),
                        ..Default::default()
                    },
                )));
                if message.role == MessageRole::CompactSummary {
                    // Retain the original user turn for rollback across this boundary.
                    // Normal resume uses only the checkpoint and subsequent messages.
                    let summary = response_item(message);
                    items.push(RolloutItem::ResponseItem(summary.clone()));
                    window_number += 1;
                    items.push(RolloutItem::Compacted(Box::new(CompactedItem {
                        message: String::new(),
                        replacement_history: Some(vec![summary]),
                        window_number: Some(window_number),
                        first_window_id: None,
                        previous_window_id: None,
                        window_id: None,
                        guardian_history: None,
                        retained_context: None,
                        mcp_resource_origins: None,
                        compaction_response_id: None,
                        latest_token_usage_record: None,
                        resume_metadata: None,
                    })));
                } else {
                    items.push(RolloutItem::ResponseItem(response_item(message)));
                }
                current_turn = Some((turn_id, started_at));
            }
            MessageRole::Assistant => {
                if current_turn.is_none() {
                    continue;
                }
                items.push(RolloutItem::EventMsg(EventMsg::AgentMessage(
                    AgentMessageEvent {
                        file_environment: None,
                        moderation: None,
                        message: message.text.clone(),
                        phase: None,
                        memory_citation: None,
                        delivery: None,
                        questions: None,
                    },
                )));
                items.push(RolloutItem::ResponseItem(response_item(message)));
            }
        }
    }

    if let Some((turn_id, started_at)) = current_turn {
        items.push(external_session_imported_marker_item());
        items.push(token_count_item(items.iter()));
        items.push(turn_complete_item(turn_id, started_at, completed_at));
    }

    items
}

fn external_session_imported_marker_item() -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::AgentMessage(AgentMessageEvent {
        file_environment: None,
        moderation: None,
        message: EXTERNAL_SESSION_IMPORTED_MARKER.to_string(),
        phase: None,
        memory_citation: None,
        delivery: None,
        questions: None,
    }))
}

fn response_item(message: ConversationMessage) -> ResponseItemEnvelope {
    let (role, content) = match message.role {
        MessageRole::CompactSummary => {
            // Like native compaction, generated text uses the user wire role
            // but cannot serve as evidence of user authorization.
            let mut summary = ResponseItemEnvelope::new(message_from_parts(
                "user",
                vec![AnnotatedContent::text(
                    message.text,
                    ContentItemKind(COMPACTION_SUMMARY_KIND.to_string()),
                    ContentItemMetadata::harness(),
                )],
            ));
            summary.metadata.get_or_insert_default().compaction_output = true;
            return summary;
        }
        MessageRole::Assistant => (
            "assistant",
            ContentItem::OutputText {
                annotations: None,
                logprobs: None,
                text: message.text,
            },
        ),
        MessageRole::User => ("user", ContentItem::InputText { text: message.text }),
    };
    ResponseItemEnvelope::new(ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: role.to_string(),
        content: vec![content],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    })
}

/// Resume accounts for messages after the last assistant separately. With
/// no assistant in this window, it treats the entire window as already counted.
pub(super) fn token_count_item<'a>(
    items: impl DoubleEndedIterator<Item = &'a RolloutItem>,
) -> RolloutItem {
    let mut visible_bytes = 0i64;
    let mut seen_answer = false;
    for item in items.rev() {
        match item {
            RolloutItem::Compacted(checkpoint) => {
                if let Some([summary]) = checkpoint.replacement_history.as_deref() {
                    visible_bytes = visible_bytes.saturating_add(message_byte_count(&summary.item));
                }
                break;
            }
            RolloutItem::ResponseItem(entry) => {
                if !seen_answer
                    && matches!(&entry.item, ResponseItem::Message { role, .. } if role == "assistant")
                {
                    visible_bytes = 0;
                    seen_answer = true;
                }
                visible_bytes = visible_bytes.saturating_add(message_byte_count(&entry.item));
            }
            _ => {}
        }
    }
    let usage = TokenUsage {
        total_tokens: approx_tokens_from_byte_count_i64(visible_bytes),
        ..TokenUsage::default()
    };
    RolloutItem::EventMsg(EventMsg::TokenCount(TokenCountEvent {
        info: Some(TokenUsageInfo {
            total_token_usage: usage.clone(),
            last_usage_includes_reasoning: None,
            last_token_usage: usage,
            model_context_window: None,
        }),
        rate_limits: None,
    }))
}

fn message_byte_count(item: &ResponseItem) -> i64 {
    if let ResponseItem::Message { content, .. } = item
        && let [ContentItem::InputText { text } | ContentItem::OutputText { text, .. }] =
            content.as_slice()
    {
        return i64::try_from(text.len()).unwrap_or(i64::MAX);
    }
    0
}

fn turn_complete_item(
    turn_id: String,
    started_at: Option<i64>,
    completed_at: Option<i64>,
) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::TurnComplete(TurnCompleteEvent {
        root_turn_id: None,
        turn_id,
        client_turn_id: None,
        last_agent_message: None,
        error: None,
        started_at,
        completed_at,
        duration_ms: None,
        time_to_first_token_ms: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_app_server_protocol::ThreadItemPayload;
    use codex_app_server_protocol::build_turns_from_rollout_items;
    use serde_json::Value as JsonValue;
    use std::path::Path;
    use tempfile::TempDir;

    #[test]
    fn builds_visible_turns_for_imported_history() {
        let root = TempDir::new().expect("tempdir");
        let project_root = root.path().join("repo");
        std::fs::create_dir_all(&project_root).expect("project root");
        let path = root.path().join("session.jsonl");
        std::fs::write(
            &path,
            jsonl(&[
                record("user", "first request", &project_root),
                record("assistant", "first answer", &project_root),
                record("user", "second request", &project_root),
            ]),
        )
        .expect("session");

        let imported = load_session_for_import(&path)
            .expect("load")
            .expect("session");
        let turns = build_turns_from_rollout_items(&imported.rollout_items);

        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].items.len(), 2);
        assert_eq!(turns[1].items.len(), 2);
        assert_eq!(
            turns[1].item_payloads().next_back(),
            Some(&ThreadItemPayload::AgentMessage {
                file_environment: None,
                moderation: None,
                id: "item-4".into(),
                text: EXTERNAL_SESSION_IMPORTED_MARKER.into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
                intelligent_ui: None,
            })
        );
    }

    #[test]
    fn adds_import_marker_without_copying_last_agent_message() {
        let root = TempDir::new().expect("tempdir");
        let project_root = root.path().join("repo");
        std::fs::create_dir_all(&project_root).expect("project root");
        let path = root.path().join("session.jsonl");
        std::fs::write(
            &path,
            jsonl(&[
                record("user", "first request", &project_root),
                record("assistant", "first answer", &project_root),
            ]),
        )
        .expect("session");

        let imported = load_session_for_import(&path)
            .expect("load")
            .expect("session");
        let turns = build_turns_from_rollout_items(&imported.rollout_items);

        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0].item_payloads().next_back(),
            Some(&ThreadItemPayload::AgentMessage {
                file_environment: None,
                moderation: None,
                id: "item-3".into(),
                text: EXTERNAL_SESSION_IMPORTED_MARKER.into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
                intelligent_ui: None,
            })
        );
        let last_turn_complete = imported
            .rollout_items
            .iter()
            .rev()
            .find_map(|item| match item {
                RolloutItem::EventMsg {
                    event: EventMsg::TurnComplete(event),
                    ..
                } => Some(event),
                _ => None,
            });
        assert_eq!(
            last_turn_complete.and_then(|event| event.last_agent_message.as_deref()),
            None
        );
    }

    #[test]
    fn stores_imported_messages_as_response_items_and_visible_events() {
        let root = TempDir::new().expect("tempdir");
        let project_root = root.path().join("repo");
        std::fs::create_dir_all(&project_root).expect("project root");
        let path = root.path().join("session.jsonl");
        let request = "r".repeat(1_000);
        let answer = "a".repeat(1_000);
        std::fs::write(
            &path,
            jsonl(&[
                record("user", &request, &project_root),
                record("assistant", &answer, &project_root),
            ]),
        )
        .expect("session");

        let imported = load_session_for_import(&path)
            .expect("load")
            .expect("session");
        let response_message_count = imported
            .rollout_items
            .iter()
            .filter(|item| {
                matches!(
                    item,
                    RolloutItem::ResponseItem(response_item)
                        if matches!(&response_item.item, ResponseItem::Message { .. })
                )
            })
            .count();
        let visible_message_event_count = imported
            .rollout_items
            .iter()
            .filter(|item| match item {
                RolloutItem::EventMsg {
                    event: EventMsg::UserMessage(event),
                    ..
                } => event.message == request,
                RolloutItem::EventMsg {
                    event: EventMsg::AgentMessage(event),
                    ..
                } => event.message == answer,
                _ => false,
            })
            .count();

        assert_eq!(response_message_count, 2);
        assert_eq!(visible_message_event_count, 2);
    }

    #[test]
    fn loads_custom_title_for_imported_session() {
        let root = TempDir::new().expect("tempdir");
        let project_root = root.path().join("repo");
        std::fs::create_dir_all(&project_root).expect("project root");
        let path = root.path().join("session.jsonl");
        std::fs::write(
            &path,
            jsonl(&[
                record("user", "first request", &project_root),
                custom_title_record("named by source app"),
            ]),
        )
        .expect("session");

        let imported = load_session_for_import(&path)
            .expect("load")
            .expect("session");

        assert_eq!(imported.title.as_deref(), Some("named by source app"));
    }

    #[test]
    fn loads_ai_title_for_imported_session() {
        let root = TempDir::new().expect("tempdir");
        let project_root = root.path().join("repo");
        std::fs::create_dir_all(&project_root).expect("project root");
        let path = root.path().join("session.jsonl");
        std::fs::write(
            &path,
            jsonl(&[
                record("user", "first request", &project_root),
                ai_title_record("generated by source app"),
            ]),
        )
        .expect("session");

        let imported = load_session_for_import(&path)
            .expect("load")
            .expect("session");

        assert_eq!(imported.title.as_deref(), Some("generated by source app"));
    }

    #[test]
    fn loads_custom_title_over_later_ai_title_for_imported_session() {
        let root = TempDir::new().expect("tempdir");
        let project_root = root.path().join("repo");
        std::fs::create_dir_all(&project_root).expect("project root");
        let path = root.path().join("session.jsonl");
        std::fs::write(
            &path,
            jsonl(&[
                record("user", "first request", &project_root),
                custom_title_record("named by source app"),
                ai_title_record("generated by source app"),
            ]),
        )
        .expect("session");

        let imported = load_session_for_import(&path)
            .expect("load")
            .expect("session");

        assert_eq!(imported.title.as_deref(), Some("named by source app"));
    }

    #[test]
    fn sanitizes_only_the_imported_session_fallback_title() {
        let root = TempDir::new().expect("tempdir");
        let project_root = root.path().join("repo");
        std::fs::create_dir_all(&project_root).expect("project root");
        let path = root.path().join("session.jsonl");
        let message = "<system-reminder>\ncontrol context\n</system-reminder>\nFix auth flow";
        std::fs::write(&path, jsonl(&[record("user", message, &project_root)])).expect("session");

        let imported = load_session_for_import(&path)
            .expect("load")
            .expect("session");
        let imported_user_message = imported.rollout_items.iter().find_map(|item| match item {
            RolloutItem::EventMsg {
                event: EventMsg::UserMessage(event),
                ..
            } => Some(event.message.as_str()),
            _ => None,
        });

        assert_eq!(imported.title.as_deref(), Some("Fix auth flow"));
        assert_eq!(
            imported.first_user_message.as_deref(),
            Some("<system-reminder>")
        );
        assert_eq!(imported_user_message, Some(message));
    }

    #[test]
    fn skips_control_only_user_messages_when_choosing_fallback_title() {
        let root = TempDir::new().expect("tempdir");
        let project_root = root.path().join("repo");
        std::fs::create_dir_all(&project_root).expect("project root");
        let path = root.path().join("session.jsonl");
        let control_message = "<ide_selection>src/auth.rs:1-5</ide_selection>";
        std::fs::write(
            &path,
            jsonl(&[
                record("user", control_message, &project_root),
                record("user", "Fix auth flow", &project_root),
            ]),
        )
        .expect("session");

        let imported = load_session_for_import(&path)
            .expect("load")
            .expect("session");

        assert_eq!(imported.title.as_deref(), Some("Fix auth flow"));
        assert_eq!(
            imported.first_user_message.as_deref(),
            Some(control_message)
        );
    }

    #[test]
    fn uses_safe_fallback_after_all_user_messages_are_control_only() {
        let root = TempDir::new().expect("tempdir");
        let project_root = root.path().join("repo");
        std::fs::create_dir_all(&project_root).expect("project root");
        let path = root.path().join("session.jsonl");
        std::fs::write(
            &path,
            jsonl(&[
                record(
                    "user",
                    "<ide_selection>src/auth.rs:1-5</ide_selection>",
                    &project_root,
                ),
                record(
                    "user",
                    "<local-command-stderr>tests failed</local-command-stderr>",
                    &project_root,
                ),
            ]),
        )
        .expect("session");

        let imported = load_session_for_import(&path)
            .expect("load")
            .expect("session");

        assert_eq!(
            imported.title.as_deref(),
            Some(IMPORTED_SESSION_FALLBACK_TITLE)
        );
    }

    #[test]
    fn emits_token_usage_for_imported_history() {
        let root = TempDir::new().expect("tempdir");
        let project_root = root.path().join("repo");
        std::fs::create_dir_all(&project_root).expect("project root");
        let path = root.path().join("session.jsonl");
        std::fs::write(
            &path,
            jsonl(&[
                record("user", "first request", &project_root),
                record("assistant", "first answer", &project_root),
                record("user", "second request", &project_root),
            ]),
        )
        .expect("session");

        let imported = load_session_for_import(&path)
            .expect("load")
            .expect("session");
        let token_count = imported
            .rollout_items
            .iter()
            .find_map(|item| match item {
                RolloutItem::EventMsg {
                    event: EventMsg::TokenCount(event),
                    ..
                } => event.info.clone(),
                _ => None,
            })
            .expect("token count event");

        assert!(token_count.last_token_usage.total_tokens > 0);
        assert_eq!(token_count.total_token_usage, token_count.last_token_usage);
    }

    fn record(role: &str, text: &str, cwd: &Path) -> JsonValue {
        let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        serde_json::json!({
            "type": role,
            "cwd": cwd,
            "timestamp": timestamp,
            "message": { "content": text }
        })
    }

    fn custom_title_record(title: &str) -> JsonValue {
        serde_json::json!({
            "type": "custom-title",
            "customTitle": title,
        })
    }

    fn ai_title_record(title: &str) -> JsonValue {
        serde_json::json!({
            "type": "ai-title",
            "aiTitle": title,
        })
    }

    fn jsonl(records: &[JsonValue]) -> String {
        records
            .iter()
            .map(JsonValue::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }
}
