//! Render and recognize the desktop's existing async-question reply envelope for display and dismissal.
//! Only complete envelopes, optionally following the standard IDE context prefix, are interpreted.

use codex_app_server_protocol::UserInput;
use codex_context_fragments::AnsweredQuestion;
use codex_context_fragments::ContextualUserFragment;
use codex_utils_string::take_bytes_at_char_boundary;
use itertools::Itertools;
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AsyncQuestionReply {
    pub(crate) question_item_id: String,
    pub(crate) question: String,
    pub(crate) answer: String,
}

/// Keep answers in one ordered envelope, preserving line breaks in tagged questions.
pub(crate) fn render(answers: &[AsyncQuestionReply]) -> String {
    // Match AnsweredQuestion's byte limits. Use its plain fallback only when no
    // reply has a usable ID; otherwise leave oversized IDs empty in the batch.
    const MAX_FIELD_BYTES: usize = 512;
    let id_fits = |reply: &AsyncQuestionReply| reply.question_item_id.len() <= MAX_FIELD_BYTES;
    if !answers.iter().any(id_fits) {
        return answers
            .iter()
            .map(|reply| {
                AnsweredQuestion::new(&reply.question_item_id, &reply.question, &reply.answer)
                    .render()
                    .into_text()
                    .unwrap_or_default()
            })
            .join("\n\n");
    }

    let entries = answers
        .iter()
        .map(|reply| {
            let id = model_field(if id_fits(reply) {
                &reply.question_item_id
            } else {
                ""
            });
            let title = take_bytes_at_char_boundary(&reply.question, MAX_FIELD_BYTES);
            let question = model_field(&title.replace('\r', " "));
            let answer = serde_json::json!(reply.answer);
            format!(r#"{{"answer":{answer},"question":{question},"questionItemId":{id}}}"#)
        })
        .join(",");
    let (start, end) = AnsweredQuestion::type_markers();
    format!("{start}\n[{entries}]\n{end}")
}

// Core scans raw text for mentions. Escape only model-authored fields, not the user's answer.
fn model_field(value: &str) -> String {
    serde_json::json!(value)
        .to_string()
        .replace('$', r"\u0024")
        .replace('@', r"\u0040")
}

pub(crate) fn parse(text: &str) -> Option<Vec<AsyncQuestionReply>> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Replies {
        Many(Vec<AsyncQuestionReply>),
        One(AsyncQuestionReply),
    }
    let text = text.trim();
    // JSON strings escape newlines, so this cannot match a delimiter inside an answer.
    let text = if text.starts_with("# Context from my IDE setup:\n") {
        text.rsplit_once("\n## My request for Codex:\n")?.1.trim()
    } else {
        text
    };
    let (start, end) = AnsweredQuestion::type_markers();
    let json = text.strip_prefix(start)?.strip_suffix(end)?;
    let replies = match serde_json::from_str::<Replies>(json).ok()? {
        Replies::Many(replies) => replies,
        Replies::One(reply) => vec![reply],
    };
    (!replies.is_empty()).then_some(replies)
}

/// Restored text can be submitted again. Only the user's answer may mention a tool.
pub(crate) fn editable_text(text: &str) -> Option<String> {
    Some(editable_replies(&parse(text)?))
}

pub(crate) fn editable_replies(replies: &[AsyncQuestionReply]) -> String {
    replies
        .iter()
        .map(|reply| {
            let quoted = AnsweredQuestion::quoted_question(&reply.question);
            format!("{quoted}\n\n{}", reply.answer)
        })
        .join("\n\n")
}

pub(crate) fn display_text(text: &str) -> Option<String> {
    Some(display_replies(&parse(text)?))
}

pub(crate) fn display_replies(replies: &[AsyncQuestionReply]) -> String {
    replies
        .iter()
        .map(|reply| {
            let question = textwrap::indent(&reply.question, "> ");
            format!("{question}\n\n{}", reply.answer)
        })
        .join("\n\n")
}

pub(crate) fn parse_input(input: &[UserInput]) -> Option<Vec<AsyncQuestionReply>> {
    let mut content = input
        .iter()
        .filter(|item| !matches!(item, UserInput::Skill { .. } | UserInput::Mention { .. }));
    let UserInput::Text { text, .. } = content.next()? else {
        return None;
    };
    if content.next().is_some() {
        return None;
    }
    parse(text)
}

#[cfg(test)]
#[path = "async_question_reply_tests.rs"]
mod tests;
