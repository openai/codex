#![cfg(test)]

//! Desktop syntax compatibility for completed assistant questions.

use super::*;
use pretty_assertions::assert_eq;

fn wrap(body: &str) -> String {
    format!(":::question_for_user{{}}\n{body}\n:::")
}

#[test]
fn turn_end_questions_keep_markdown_and_option_details() {
    let body = "**Where** to start?\n\nThink *small*.\n\n1. <b>Desk</b>\n   _Start\n   solo._\n2. [Lab](https://example.com)\n\n\tTry it **together**.";
    let mut text = format!("Summary.\n:::question_for_user{{recommend=2}}\n### {body}\n:::");
    let questions = extract(&mut text);
    assert_eq!(text, format!("Summary.\n\n{body}"));
    let q = &questions[0];
    assert_eq!(&text[q.visible_range.clone()], body);
    assert_eq!(q.prompt, "**Where** to start?");
    assert_eq!(q.description.as_deref(), Some("Think *small*."));
    assert_eq!(q.recommended_option_number, Some(2));
    assert_eq!(q.options[0].label, "Desk");
    assert_eq!(q.options[0].body.as_deref(), Some("Start solo."));
    assert_eq!(q.options[1].label, "Lab");
    assert_eq!(q.options[1].body.as_deref(), Some("Try it together."));
}

#[test]
fn turn_end_questions_strip_only_heading_markers() {
    for (heading, prompt) in [
        ("Use #\n=====", "Use #"),
        ("#hashtag\nor text?\n---", "#hashtag\nor text?"),
        ("### Use C# ###", "Use C#"),
        ("### Which? ###\t", "Which?"),
        ("### C#\t##", "C#\t##"),
        ("### 1. Choose?", "1. Choose?"),
        ("### > Five?", "> Five?"),
        ("### /path/to/file", "/path/to/file"),
    ] {
        let mut text = wrap(heading);
        let question = &extract(&mut text)[0];
        assert_eq!(question.prompt, prompt);
        assert_eq!(question.visible_range, 0..text.len());
        let rendered: String = Parser::new(&text)
            .filter_map(|event| match event {
                Event::Text(value) | Event::Code(value) => Some(value.into_string()),
                Event::SoftBreak => Some("\n".into()),
                _ => None,
            })
            .collect();
        assert_eq!(rendered, prompt);
    }

    let title = r"\# [Which **city**?](https://example.com)";
    let question = wrap(&format!("### {title} ###\nChoose one."));
    let mut text = format!("### Ordinary\n\n{question}\n{question}");
    let questions = extract(&mut text);
    assert_eq!(
        text,
        format!("### Ordinary\n\n{title}\n\nChoose one.\n\n{title}\n\nChoose one.")
    );
    assert_eq!(questions.len(), 2);
    for question in questions {
        assert_eq!(question.prompt, title);
        assert_eq!(
            &text[question.visible_range],
            format!("{title}\n\nChoose one.")
        );
        assert_eq!(question.description.as_deref(), Some("Choose one."));
    }
}

#[test]
fn turn_end_questions_preserve_examples_and_extract_only_top_level_questions() {
    let question = wrap("Who? 👋");
    for example in [
        ":::question_for_user-example{}\nSample\n:::".to_owned(),
        format!("[literal\n{question}\nend](https://example.com)"),
        format!("![literal\n{question}\nend](https://example.com)"),
        format!("*Example\n{question}\nend*"),
        format!("**Example\n{question}\nend**"),
        format!("~~Example\n{question}\nend~~"),
        format!("Example: `syntax\n{question}\nend`"),
        format!("~~~markdown\n{}\n~~~", wrap("### Literal")),
        format!("~~~markdown\n{question}\n~~~"),
        format!("> {}", question.replace('\n', "\n> ")),
        format!("    {}", question.replace('\n', "\n    ")),
        format!("- Example\n\n  {}", question.replace('\n', "\n  ")),
        format!("- Summary\n{question}"),
        format!("[ref]: https://example.com \"literal\n{question}\nend\""),
        format!("[ref]: /first\n[ref]: /second \"literal\n{question}\nend\""),
        format!("[ref]: /first\n[ref]: /second \"literal\n$$\n{question}\nend\""),
        format!("$$\n{question}\n$$"),
        format!("\\[\n[link](/abc)\n{question}\n\\]"),
        format!("| Label |\n| --- |\n{question}"),
        format!("<pre>\n{question}\n</pre>"),
        format!(":::writing-block{{}}\n~~~\n:::\n~~~\n{question}\n{question}\n:::"),
    ] {
        let mut text = format!("{question}\n\n{example}\n\n{question}\nAfter.");
        let questions = extract(&mut text);
        assert_eq!(questions.len(), 2, "{example}");
        for q in questions {
            assert_eq!(&text[q.visible_range], "Who? 👋");
            assert!(q.options.is_empty());
        }
        assert!(text.contains(&example));
        assert!(text.ends_with("Who? 👋\n\nAfter."));
    }
}

#[test]
fn turn_end_questions_end_lazy_choices_but_preserve_later_nested_items() {
    let first = wrap("When?\n\n1. A\n2. B");
    let next = wrap("Who?");
    let mut after_list = format!("- Summary\n\n{next}");
    assert_eq!(extract(&mut after_list)[0].prompt, "Who?");
    let mut text = format!("{first}\n{next}");
    assert_eq!(extract(&mut text).len(), 2);
    let detail = wrap("When?\n\n1. Desk\n   :::\n2. Lab");
    let mut text = format!("{detail}\n{next}");
    let questions = extract(&mut text);
    assert_eq!(questions.len(), 2);
    assert_eq!(questions[0].options[0].body.as_deref(), Some(":::"));
    assert_eq!(questions[0].options[1].label, "Lab");
    let nested = format!("3. Example\n   {}", next.replace('\n', "\n   "));
    let mut text = format!("{first}\n{nested}");
    assert_eq!(extract(&mut text).len(), 1);
    assert!(text.ends_with(&nested));
    let mut text = format!(":::writing-block{{}}\n1. Example\n:::\n{next}");
    assert_eq!(extract(&mut text)[0].prompt, "Who?");
}

#[test]
fn turn_end_questions_after_shell_dollars_are_not_display_math() {
    let mut text = format!("echo $$\n\n{}", wrap("Which process?"));
    assert_eq!(extract(&mut text)[0].prompt, "Which process?");
    assert_eq!(text, "echo $$\n\nWhich process?");
}

#[test]
fn turn_end_questions_nested_example_does_not_close_the_writing_block() {
    for block in [
        ":::writing-block{}\n- Example\n  :::question_for_user{}\n  Sample\n  :::\n\n:::question_for_user{}\nHidden?\n:::\n:::",
        ":::writing-block{}\n:::note{}\n- Example\n:::\n:::note{}\nSibling\n:::\n\n:::question_for_user{}\nHidden?\n:::\n:::",
    ] {
        let mut text = format!("{block}\n\n{}", wrap("Visible?"));
        let questions = extract(&mut text);
        assert_eq!(text, format!("{block}\n\nVisible?"));
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].prompt, "Visible?");
    }
}

#[test]
fn turn_end_questions_leave_the_entire_malformed_batch_inline() {
    let question = wrap("### Where?");
    for malformed in [
        format!(":::question_for_user{{recommend=2}}\nHow?\n\n1. Desk\n:::\n{question}"),
        format!(":::question_for_user{{}}\nHow?\n{question}"),
        format!(":::question_for_user{{}}\nHow?\n\n    :::\n\n{question}"),
        ":::question_for_user{}\nHow?\n\n\t:::".to_owned(),
        ":::question_for_user{recommend=".to_owned(),
        ":::question_fo".to_owned(),
        wrap("### ###"),
        wrap("### ###\t\nDescription"),
        wrap("Bad?\n\n- Not ordered"),
        question.replace("{}", "{recommend}"),
        question.trim_end_matches(":::").to_string(),
        wrap("### What?\n\n> Hint"),
        wrap("What?\n\n---"),
        wrap("What?\n\n2. Desk"),
        wrap("When?\n\n1. **Monday**\n   Morning\n2. Monday\n   Evening"),
        format!(
            "{}\n[channel]: /stable",
            wrap("Which?\n\n1. [Stable][channel]\n2. Stable")
        ),
        wrap("When?\n\n1. Monday\\\n   Morning\n2. Monday"),
        wrap("What?\n\n1.\n   Missing label."),
        wrap("What?\n\n1. [ ] Desk"),
        wrap("What?\n\n1. Desk\n   - Nested"),
        wrap("What?\n\n1. Desk\n\n   ```ts\n   const x = 1;\n   ```"),
        ":::question_for_user{}\nWhat?\n\n1. Desk\n   :::".to_owned(),
        wrap("What?\n\n1. Desk\nUnindented prose."),
        wrap("What?\n\n1. Desk\n\n   Detail.\nUnindented prose."),
        wrap("What?\n\n1. Desk\n   Detail.\n\n   Extra."),
    ] {
        let original = format!("{question}\n{malformed}");
        let mut text = original.clone();
        assert_eq!(extract(&mut text), [], "{original}");
        assert_eq!(text, original);
    }
}

#[test]
fn turn_end_questions_never_renumber_after_an_unsupported_header() {
    for suffix in [
        " {recommend=2}",
        "[optional]{}",
        "}",
        "]",
        "{}[optional]",
        "{recommend=2} ###",
        " {recommend=",
        "[optional",
    ] {
        let original = format!(
            ":::question_for_user{suffix}\nFirst?\n:::\n{}",
            wrap("Next?")
        );
        let mut text = original.clone();
        assert_eq!(extract(&mut text), [], "{suffix}");
        assert_eq!(text, original);
    }
}

#[test]
fn turn_end_questions_do_not_infer_recommendations() {
    let questions = extract(&mut wrap("Where?\n\n1. Desk *(recommended)*"));
    assert_eq!(questions[0].recommended_option_number, None);
    assert_eq!(questions[0].options[0].label, "Desk (recommended)");
}

#[test]
fn turn_end_questions_use_markdown_breaks_and_preserve_code_spacing() {
    let body = "What?\n\n1. `A  B`\n   Use `x  y`\n2. `A B`\n3. [Open\n   lab](https://example.com)\n   Work\n4. [Open\n   desk](https://example.com)";
    let mut text = wrap(body);
    let questions = extract(&mut text);
    assert_eq!(text, body);
    assert_eq!(
        questions[0].options,
        [
            TurnEndOption {
                label: "A  B".into(),
                body: Some("Use x  y".into())
            },
            TurnEndOption {
                label: "A B".into(),
                body: None
            },
            TurnEndOption {
                label: "Open lab".into(),
                body: Some("Work".into())
            },
            TurnEndOption {
                label: "Open desk".into(),
                body: None
            },
        ]
    );
}

#[test]
fn turn_end_questions_resolve_labels_from_the_surrounding_message() {
    let citation = ":::codex-file-citation{path=/tmp/notes.md}";
    let body = "Which?\n\n1. [Stable][channel]\n2. [Custom][unknown]";
    let reference = "[channel]: https://example.com";
    let mut trailing = format!("{}\n{reference}", wrap(body));
    assert_eq!(extract(&mut trailing)[0].options[0].label, "Stable");
    assert_eq!(trailing, format!("{body}\n\n{reference}"));
    let mut text = format!("{reference}\n\n{citation}\n{}", wrap(body));
    let questions = extract(&mut text);
    assert_eq!(text, format!("{reference}\n\n{citation}\n\n{body}"));
    assert_eq!(questions[0].options[0].label, "Stable");
    assert_eq!(questions[0].options[1].label, "[Custom][unknown]");
}
