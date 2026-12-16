//! Bounds, Unicode handling, and escaping for async question replies.

use super::*;
use codex_protocol_test_support::ContentItemTestExt;
use pretty_assertions::assert_eq;

#[test]
fn question_context_is_bounded_and_keeps_unicode_boundaries() {
    let text = format!("$skill @plugin {}", "é\n".repeat(1_000));
    let id = r#"["request_user_input_async","$message",1]"#;
    let answer = "A \"quoted\" answer\nwith a second line";
    let fragment = AnsweredQuestion::new(id, &text, answer);
    let body = fragment.body().expect_text();
    assert!(!body.contains(['$', '@']));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap(),
        serde_json::json!([{
            "questionItemId": id,
            "question": text[..text.floor_char_boundary(512)].replace('\n', " "),
            "answer": answer,
        }]),
    );
}

#[test]
fn plain_answer_quotes_only_the_question() {
    let id = "x".repeat(513);
    let reply = AnsweredQuestion::new(&id, "Use $foo or @bar?", "Use $baz");
    assert_eq!(
        reply.body().expect_text(),
        "> Re: Use $foo or @bar?\n\nUse $baz"
    );
}
