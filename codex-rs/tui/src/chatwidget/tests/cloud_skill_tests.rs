#![cfg(test)]

use super::*;
use codex_core_plugins::remote::AccountSkill;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn cloud_skill_picker_distinguishes_same_named_builtin_and_hosted_skills_without_plugins_enabled()
 {
    let (mut chat, _events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ false);
    chat.thread_id = Some(ThreadId::new());
    let uri = "skill://user/skill-1/skill-creator";
    let builtin = "skill://system/system_test/skill-creator";

    // A catalog arriving while the user types should populate the open picker.
    chat.insert_str("$skill-cr");
    let skills = vec![
        AccountSkill {
            uri: Some(uri.into()),
            name: "skill-creator".into(),
            description: Some("Create a workspace skill.".into()),
            plugin_name: None,
        },
        AccountSkill {
            uri: Some(builtin.into()),
            name: "skill-creator".into(),
            description: Some("Create a skill.".into()),
            plugin_name: None,
        },
        AccountSkill {
            uri: Some("skill://Plugin_demo/skill-creator".into()),
            name: "skill-creator".into(),
            description: None,
            plugin_name: Some("Demo".into()),
        },
    ];
    let mut other = skills[0].clone();
    other.uri = Some("skill://user/skill-2/skill-creator".into());
    chat.set_cloud_account_skills(vec![skills[0].clone(), other]);
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    let ids = popup
        .split_whitespace()
        .filter(|word| word.contains("/skill-creator"))
        .collect::<Vec<_>>();
    insta::assert_snapshot!(ids.join(" "), @"skill-1/skill-creator skill-2/skill-creator");

    chat.set_cloud_account_skills(skills);
    let popup = render_bottom_popup(&chat, /*width*/ 140);
    let rows = popup
        .lines()
        .filter(|line| {
            line.contains("[ChatGPT skill]")
                || line.contains("[Cloud skill]")
                || line.contains("[Demo]")
        })
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(rows, @"
    › skill-creator [Cloud skill] skill-1/skill-creator · Create a workspace skill.
    skill-creator [ChatGPT skill] system_test/skill-creator · Create a skill.
    ");

    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Tab));
    assert_eq!(chat.composer_draft_snapshot().text, "$skill-creator ");
    chat.insert_str("and $skill-cr");
    // The just-selected built-in now ranks ahead of the uploaded skill.
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Tab));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let Op::UserTurn { items, .. } = next_submit_op(&mut ops) else {
        panic!("expected a submitted user turn");
    };
    let selected = format!("[$skill-creator]({builtin})");
    let prefix = format!("{selected} and ");
    let link = format!("[$skill-creator]({uri})");
    assert_eq!(
        items,
        [UserInput::Text {
            text_elements: vec![
                TextElement::new((0..selected.len()).into(), Some("$skill-creator".into())).into(),
                TextElement::new(
                    (prefix.len()..prefix.len() + link.len()).into(),
                    Some("$skill-creator".into()),
                )
                .into()
            ],
            text: format!("{prefix}{link}"),
        }]
    );
}

#[tokio::test]
async fn cloud_skill_picker_shows_plugin_skills_and_submits_the_selected_uri() {
    let (mut chat, mut events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);
    chat.thread_id = Some(ThreadId::new());
    let uri = "skill://plugin_demo/review%20plan";
    chat.set_cloud_account_skills(vec![
        AccountSkill {
            uri: Some("skill://Plugin_another/other".into()),
            name: "other".into(),
            description: None,
            plugin_name: Some("Another".into()),
        },
        AccountSkill {
            uri: Some(uri.into()),
            name: "你好review&plan".into(),
            description: Some("Review a project plan.".into()),
            plugin_name: Some("Demo".into()),
        },
    ]);
    assert_eq!(
        crate::mention_codec::cloud_skill_mention_name("你好"),
        "skill"
    );
    chat.refresh_plugin_mentions();
    chat.insert_str("$");
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        popup.contains("[Demo]") && popup.contains("[Another]"),
        "{popup}"
    );
    chat.insert_str("demo");
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    let rows = popup
        .lines()
        .filter(|line| line.contains("[Demo]") || line.contains("[Another]"))
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(rows, @"› 你 好 review&plan [Demo] Review a project plan.");
    chat.handle_key_event(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    chat.insert_str("$你好");
    assert_eq!(
        std::iter::from_fn(|| events.try_recv().ok())
            .filter(|event| matches!(event, AppEvent::RefreshCloudSkillPicker))
            .count(),
        2
    );
    chat.handle_key_event(KeyEvent::from(KeyCode::Tab));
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
async fn cloud_skill_recall_reconciles_structured_and_linked_duplicates() {
    for (plugins_enabled, selected) in [(false, false), (true, false), (true, true)] {
        let (mut chat, _events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
        chat.set_feature_enabled(Feature::Plugins, plugins_enabled);
        let id = ThreadId::new();
        chat.thread_id = Some(id);
        chat.bottom_pane
            .set_history_metadata(id, /*log_id*/ 1, /*entry_count*/ 0);
        let (a, b) = ("skill://plugin_a/review", "skill://plugin_b/review");
        replay_user_message_inputs(
            &mut chat,
            "cloud-skills",
            vec![
                AppServerUserInput::Text {
                    text: format!("$review [$review]({a}) [$review]({b})"),
                    text_elements: if selected {
                        vec![
                            TextElement::new((0.."$review".len()).into(), Some("$review".into()))
                                .into(),
                        ]
                    } else {
                        Vec::new()
                    },
                },
                AppServerUserInput::Skill {
                    name: "review".into(),
                    path: b.into(),
                },
            ],
            ReplayKind::ResumeInitialMessages,
        );
        chat.handle_key_event(KeyEvent::from(KeyCode::Up));
        chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
        let Op::UserTurn { items, .. } = next_submit_op(&mut ops) else {
            panic!("expected submission")
        };
        let UserInput::Text { text, .. } = &items[0] else {
            panic!("expected text")
        };
        let first = if selected {
            format!("[$review]({b})")
        } else {
            "$review".into()
        };
        assert_eq!(text, &format!("{first} [$review]({a}) [$review]({b})"));
    }
}

#[tokio::test]
async fn cloud_skill_recall_preserves_the_desktop_link_and_its_exact_span() {
    for (path, plugins_enabled, label) in [
        ("skill://user/skill-2/home", false, "home"),
        ("skill://Plugin_demo/home", true, "home"),
        ("skill://Plugin_demo/home", false, "home"),
        ("skill://plugin_demo/review%20plan", true, "review plan"),
        ("skill://plugin_demo/review-plan", true, "Review [Plan]"),
    ] {
        check_cloud_skill_recall(path, plugins_enabled, label).await;
    }
}

async fn check_cloud_skill_recall(path: &str, plugins_enabled: bool, label: &str) {
    let (alias, wire_label) = match label {
        "home" => ("home", "skill-home"),
        "Review [Plan]" => ("Review--Plan", "Review--Plan"),
        _ => ("review-plan", "review-plan"),
    };
    let (mut chat, mut events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
    chat.set_feature_enabled(Feature::Plugins, plugins_enabled);
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.bottom_pane
        .set_history_metadata(thread_id, /*log_id*/ 1, /*entry_count*/ 0);
    let prefix = "Ignore $home. Use ";
    let link = format!("[${label}]({path})");
    let input = format!("{prefix}{link}. Example: `{link}`");
    let mut desktop_items = vec![AppServerUserInput::Text {
        text: input,
        text_elements: Vec::new(),
    }];
    if label == "review plan" {
        desktop_items.push(AppServerUserInput::Skill {
            name: label.into(),
            path: path.into(),
        });
    }
    replay_user_message_inputs(
        &mut chat,
        "cloud-plugin-skill",
        desktop_items,
        ReplayKind::ResumeInitialMessages,
    );
    chat.handle_key_event(KeyEvent::from(KeyCode::Up));
    assert_eq!(
        chat.composer_draft_snapshot().text,
        format!("{prefix}${alias}. Example: `{link}`")
    );
    chat.thread_params_mode = crate::ThreadParamsMode::Embedded;
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    let error = drain_insert_history(&mut events)
        .pop()
        .expect("blocked Cloud selection");
    insta::allow_duplicates! {
        insta::assert_snapshot!(lines_to_single_string(&error).trim(), @"■ Remove the Cloud skill or send this prompt in Cloud.");
    }
    assert_eq!(
        chat.composer_draft_snapshot().text,
        format!("{prefix}${alias}. Example: `{link}`")
    );
    chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let Op::UserTurn { items, .. } = next_submit_op(&mut ops) else {
        panic!("expected a resubmitted user turn");
    };
    let wire_link = format!("[${wire_label}]({path})");
    assert_eq!(
        items,
        [UserInput::Text {
            text: format!("{prefix}{wire_link}. Example: `{link}`"),
            text_elements: vec![
                TextElement::new(
                    (prefix.len()..prefix.len() + wire_link.len()).into(),
                    Some(format!("${alias}"))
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
    assert_eq!(
        persisted,
        format!("{prefix}[${alias}]({path}). Example: `{link}`")
    );
    let recalled = crate::mention_codec::decode_history_mentions_with_at_mentions(
        &persisted, /*at_mentions_enabled*/ false,
    );
    assert_eq!(
        recalled.linked_mention_ranges,
        std::iter::once(prefix.len()..prefix.len() + alias.len() + 1).collect::<Vec<_>>()
    );
}
