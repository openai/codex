//! Async answers use the desktop's existing reply envelope and stable question identity.
//! Model-authored framing is bounded; oversized identities use the previous plain-text format.

use super::ContextualUserFragment;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::input_text;
use codex_protocol::user_input::QUESTION_QUOTE_PREFIX;

/// Identifies an answered question without repeating an unbounded model-authored prompt.
pub struct AnsweredQuestion<'a> {
    question_id: Option<&'a str>,
    question: String,
    answer: &'a str,
}

impl<'a> AnsweredQuestion<'a> {
    /// Keep the literal question separate from the answer in an editable prompt.
    /// Even an empty question needs a quote before a slash-prefixed answer.
    pub fn quoted_question(question: &str) -> String {
        let mut quoted = if question.contains(['$', '@']) {
            QUESTION_QUOTE_PREFIX.to_owned()
        } else {
            "> ".to_owned()
        };
        for (index, line) in question.lines().enumerate() {
            if index > 0 {
                quoted.push_str("\n>");
                if !line.is_empty() {
                    quoted.push(' ');
                }
            }
            quoted.push_str(line);
        }
        quoted
    }

    fn json_entry(&self, id: &str) -> String {
        // Core scans raw message text. JSON escapes keep model-owned sigils inert
        // while clients still decode the exact question and ID.
        let field = |value: &str| {
            serde_json::json!(value)
                .to_string()
                .replace('$', r"\u0024")
                .replace('@', r"\u0040")
        };
        let question = field(&self.question);
        let id = field(id);
        let answer = serde_json::json!(self.answer);
        format!(r#"{{"answer":{answer},"question":{question},"questionItemId":{id}}}"#)
    }

    pub fn new(question_id: &'a str, question: &str, answer: &'a str) -> Self {
        let end = question.floor_char_boundary(question.len().min(512));
        Self {
            question_id: (question_id.len() <= 512).then_some(question_id),
            question: question[..end].replace(['\n', '\r'], " "),
            answer,
        }
    }
}

impl ContextualUserFragment for AnsweredQuestion<'_> {
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("user.answered_question".into())
    }
    fn role(&self) -> &'static str {
        "user"
    }
    fn markers(&self) -> (&'static str, &'static str) {
        if self.question_id.is_some() {
            Self::type_markers()
        } else {
            ("", "")
        }
    }
    fn type_markers() -> (&'static str, &'static str) {
        (
            "<send_user_message_question_reply>",
            "</send_user_message_question_reply>",
        )
    }
    fn body(&self) -> ContentItem {
        let Some(question_id) = self.question_id else {
            let question = Self::quoted_question(&self.question);
            return input_text(format!("{question}\n\n{}", self.answer));
        };
        let entry = self.json_entry(question_id);
        input_text(format!("\n[{entry}]\n"))
    }
}

#[cfg(test)]
#[path = "answered_question_tests.rs"]
mod tests;
