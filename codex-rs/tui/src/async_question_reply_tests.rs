use super::*;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn desktop_question_reply_accepts_single_and_batched_envelopes() {
    let reply = json!({"questionItemId": "[\"request_user_input_async\",\"item\",0]", "question": "Which environment?", "answer": "Staging", "extra": true});
    for payload in [reply.clone(), json!([reply])] {
        let text = format!(
            " \n<send_user_message_question_reply>\n{payload}\n</send_user_message_question_reply>\n "
        );
        assert_eq!(
            display_text(&text).as_deref(),
            Some("> Which environment?\n\nStaging")
        );
    }
    let text = "<send_user_message_question_reply>[{\"questionItemId\":\"one\",\"question\":\"First?\",\"answer\":\"Yes\"},{\"questionItemId\":\"two\",\"question\":\"Second?\",\"answer\":\"No\"}]</send_user_message_question_reply>";
    assert_eq!(
        display_text(text).as_deref(),
        Some("> First?\n\nYes\n\n> Second?\n\nNo")
    );
}

#[test]
fn tagged_replies_bound_model_fields_and_preserve_user_mentions() {
    let prefix = "$skill @plugin\n\r";
    let title = format!("{prefix}{}", "a".repeat(511 - prefix.len()));
    let mut replies = [
        AsyncQuestionReply {
            question_item_id: format!("$@{}", "é".repeat(255)),
            question: format!("{title}é"),
            answer: "Use $typed @user\n\"second line\"".into(),
        },
        AsyncQuestionReply {
            question_item_id: "x".repeat(513),
            question: "Next?".into(),
            answer: "Yes".into(),
        },
    ];
    let single = render(&replies[..1]);
    let batch = render(&replies);
    assert!(batch.contains("$typed @user"));
    assert_eq!(batch.matches(['$', '@']).count(), 2);

    replies[0].question = title.replace('\r', " ");
    replies[1].question_item_id.clear();
    assert_eq!(parse(&single).unwrap(), replies[..1]);
    assert_eq!(parse(&batch).unwrap(), replies);
}

#[test]
fn replies_without_any_bounded_id_keep_plain_single_line_quotes() {
    let replies = [
        AsyncQuestionReply {
            question_item_id: "x".repeat(513),
            question: "Who?\n\n$skill".into(),
            answer: "$typed".into(),
        },
        AsyncQuestionReply {
            question_item_id: "é".repeat(257),
            question: "Where?\rHere?".into(),
            answer: "Yes".into(),
        },
    ];
    assert_eq!(
        render(&replies),
        "> Re: Who?  $skill\n\n$typed\n\n> Where? Here?\n\nYes"
    );
}

#[test]
fn editable_question_keeps_literal_commands_and_user_mentions() {
    let question = "Run `npm install @scope/pkg` in `$HOME`?\nUse $prompt?";
    let text = format!(
        r#"<send_user_message_question_reply>{}</send_user_message_question_reply>"#,
        json!({"questionItemId":"a","question":question,"answer":"Use $other"})
    );
    let draft = editable_text(&text).unwrap();
    assert_eq!(
        draft,
        "> Re: Run `npm install @scope/pkg` in `$HOME`?\n> Use $prompt?\n\nUse $other"
    );
    assert_eq!(
        codex_skills::extract_tool_mentions(&draft)
            .plain_names()
            .collect::<Vec<_>>(),
        ["other"]
    );
    assert!(codex_skills::extract_tool_mentions_with_sigil(&draft, '@').is_empty());
}

#[test]
fn malformed_or_embedded_question_envelopes_remain_ordinary_text() {
    for text in [
        "> Which environment?\n\nStaging",
        "<send_user_message_question_reply>[]</send_user_message_question_reply>",
        "<send_user_message_question_reply>[{\"questionItemId\":\"one\",\"question\":\"First?\",\"answer\":\"Yes\"},null]</send_user_message_question_reply>",
        "Quoted: <send_user_message_question_reply>{\"questionItemId\":\"one\",\"question\":\"First?\",\"answer\":\"Yes\"}</send_user_message_question_reply>",
        "<send_user_message_question_reply>{\"questionItemId\":\"one\",\"question\":\"First?\",\"answer\":\"Yes\"}</send_user_message_question_reply> trailing text",
    ] {
        assert_eq!(parse(text), None, "{text}");
    }
}
