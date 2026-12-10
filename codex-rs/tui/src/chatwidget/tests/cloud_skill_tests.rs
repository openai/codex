#![cfg(test)]

use super::*;
use codex_core_plugins::remote::AccountSkill;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn cloud_skill_picker_submits_the_account_uri_without_plugins_enabled() {
    let (mut chat, _events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ false);
    chat.thread_id = Some(ThreadId::new());
    let uri = "skill://user/skill-1/review-plan";

    // A catalog arriving while the user types should populate the open picker.
    chat.insert_str("$rev");
    let skill = AccountSkill {
        uri: uri.into(),
        name: "review-plan".into(),
        description: Some("Review a project plan.".into()),
    };
    chat.set_cloud_account_skills(vec![skill.clone()]);
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    let rows = popup
        .lines()
        .filter(|line| line.contains("[Cloud skill]"))
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(rows, @"› review-plan [Cloud skill] Review a project plan.");

    let mut other = skill.clone();
    other.uri = "skill://user/skill-2/review-plan".into();
    chat.set_cloud_account_skills(vec![skill, other]);
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    let ids = popup
        .split_whitespace()
        .filter(|word| word.contains("/review-plan"))
        .collect::<Vec<_>>();
    insta::assert_snapshot!(ids.join(" "), @"skill-1/review-plan skill-2/review-plan");
    chat.handle_key_event(KeyEvent::from(KeyCode::Tab));
    assert_eq!(chat.composer_draft_snapshot().text, "$review-plan ");
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let Op::UserTurn { items, .. } = next_submit_op(&mut ops) else {
        panic!("expected a submitted user turn");
    };
    let link = format!("[$review-plan]({uri})");
    assert_eq!(
        items,
        [UserInput::Text {
            text_elements: vec![
                TextElement::new((0..link.len()).into(), Some("$review-plan".into())).into()
            ],
            text: link,
        }]
    );
}

#[tokio::test]
async fn cloud_skill_recall_preserves_the_desktop_link_and_its_exact_span() {
    let (mut chat, mut events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ false);
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.bottom_pane
        .set_history_metadata(thread_id, /*log_id*/ 1, /*entry_count*/ 0);
    let prefix = "Ignore $home. Use ";
    let path = "skill://user/skill-2/home";
    let link = format!("[$home]({path})");
    let input = format!("{prefix}{link}. Example: `{link}`");
    replay_user_message_inputs(
        &mut chat,
        "desktop-uploaded-skill",
        vec![AppServerUserInput::Text {
            text: input.clone(),
            text_elements: Vec::new(),
        }],
        ReplayKind::ResumeInitialMessages,
    );
    chat.handle_key_event(KeyEvent::from(KeyCode::Up));
    assert_eq!(
        chat.composer_draft_snapshot().text,
        format!("{prefix}$home. Example: `{link}`")
    );
    chat.thread_params_mode = crate::ThreadParamsMode::Embedded;
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    let error = drain_insert_history(&mut events)
        .pop()
        .expect("blocked Cloud selection");
    insta::assert_snapshot!(lines_to_single_string(&error).trim(), @"■ Remove the Cloud skill or send this prompt in Cloud.");
    assert_eq!(
        chat.composer_draft_snapshot().text,
        format!("{prefix}$home. Example: `{link}`")
    );
    chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let Op::UserTurn { items, .. } = next_submit_op(&mut ops) else {
        panic!("expected a resubmitted user turn");
    };
    let wire_link = format!("[$skill-home]({path})");
    assert_eq!(
        items,
        [UserInput::Text {
            text: format!("{prefix}{wire_link}. Example: `{link}`"),
            text_elements: vec![
                TextElement::new(
                    (prefix.len()..prefix.len() + wire_link.len()).into(),
                    Some("$home".into())
                )
                .into()
            ],
        }]
    );

    let persisted = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::AppendMessageHistoryEntry { text, .. } => Some(text),
            _ => None,
        })
        .expect("persistent history entry");
    assert_eq!(persisted, input);
    let recalled = crate::mention_codec::decode_history_mentions_with_at_mentions(
        &persisted, /*at_mentions_enabled*/ false,
    );
    assert_eq!(
        recalled.linked_mention_ranges,
        std::iter::once(prefix.len()..prefix.len() + "$home".len()).collect::<Vec<_>>()
    );
}
