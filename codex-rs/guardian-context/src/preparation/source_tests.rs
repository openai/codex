#![cfg(test)]

//! Checks that source preparation preserves captured evidence and bounds supporting text.

use super::*;
use crate::GuardianRootMessage;
use crate::NodeReplContext;
use crate::NodeReplResponse;
use crate::NodeReplReviewEvidenceMode;
use crate::RootConversationCandidates;
use crate::RootMessageCandidate;
use codex_history::RetainedContextOrder;
use codex_protocol::user_input::UserInput;
use pretty_assertions::assert_eq;
use std::sync::Arc;

#[test]
fn elastic_root_preparation_preserves_captured_messages() {
    const ROOT_RECORDS: usize = 20;
    const TEXT_REPEATS: usize = 1_000;
    const LEGACY_SOURCE_TOKENS: usize = 900;
    let text = "root evidence ".repeat(TEXT_REPEATS);
    let legacy = codex_history::RetainedUserMessage {
        turn_id: "legacy-turn".to_owned(),
        message_id: None,
        text: text.clone(),
        complete: false,
        origin: codex_history::UserInputOrigin::User,
        phase: None,
    };
    let retained = codex_history::RetainedUserMessage {
        text: crate::truncate_text(&text, LEGACY_SOURCE_TOKENS),
        ..legacy.clone()
    };
    let mut input = RootConversationCandidates {
        user_messages: (0..ROOT_RECORDS)
            .map(|index| RootMessageCandidate {
                order: Some(RetainedContextOrder::Local(u64::try_from(index).unwrap())),
                message: GuardianRootMessage::User(text.clone()),
            })
            .collect(),
        assistant_messages: Vec::new(),
        retained_assistants: Vec::new(),
        delivered_messages: Vec::new(),
        retained_user_sources: vec![retained.clone()],
        latest_user_turn_id: None,
        missing_root_instructions: true,
        missing_assistant_context: false,
        missing_verified_answers: false,
    };
    input.user_messages[0].message = GuardianRootMessage::User(retained.text.clone());
    let captured = root::RootConversationInput::new(
        root::prepare_root_candidates(&input, [legacy.clone()], ContextBudgeting::Fixed),
        Vec::new(),
        move || root::prepare_root_candidates(&input, [legacy.clone()], ContextBudgeting::Elastic),
    );
    let fixed = captured.prepare(ContextBudgeting::Fixed);
    let elastic = captured.prepare(ContextBudgeting::Elastic);
    let mut expected = vec![GuardianRootMessage::User(text); ROOT_RECORDS];
    expected[0] = GuardianRootMessage::User(retained.text);
    expected.insert(
        /*index*/ 0,
        GuardianRootMessage::IncompleteRootInstructions,
    );
    expected.insert(/*index*/ 0, GuardianRootMessage::RetainedContextScope);
    assert_eq!(elastic.messages, expected);
    assert!(fixed.messages.len() < elastic.messages.len());
}

#[test]
fn worker_excerpt_keeps_the_gap_notice_only_alongside_assistant_context() {
    let question = [codex_protocol::models::ContentItem::OutputText {
        text: "Should I wait?".to_owned(),
        annotations: None,
        logprobs: None,
    }];
    let mut input = RootConversationCandidates {
        user_messages: vec![RootMessageCandidate {
            order: Some(RetainedContextOrder::Local(2)),
            message: GuardianRootMessage::User("Yes.".to_owned()),
        }],
        assistant_messages: vec![root::RootAssistantCandidate {
            message_id: None,
            order: Some(RetainedContextOrder::Local(1)),
            content: root::RootAssistantContent::Text(&question),
        }],
        retained_assistants: Vec::new(),
        delivered_messages: Vec::new(),
        retained_user_sources: Vec::new(),
        latest_user_turn_id: None,
        missing_root_instructions: false,
        missing_assistant_context: true,
        missing_verified_answers: false,
    };
    let capture = |input: &RootConversationCandidates<'_>| {
        let fixed = root::prepare_root_candidates(input, [], ContextBudgeting::Fixed);
        root::RootConversationInput::new(fixed, Vec::new(), || unreachable!())
    };
    let root = capture(&input);
    assert_eq!(
        root.assistant_excerpt()
            .unwrap()
            .cloned()
            .collect::<Vec<_>>(),
        vec![
            GuardianRootMessage::IncompleteAssistantContext,
            GuardianRootMessage::Assistant("Should I wait?".to_owned()),
        ]
    );
    input.assistant_messages.clear();
    assert!(capture(&input).assistant_excerpt().is_none());
}

#[test]
fn elastic_repl_rendering_keeps_stored_text_images_and_omissions() {
    const TEXT_BYTES: usize = 32_001;
    const STORAGE_OMISSIONS: u64 = 7;
    let text = "x".repeat(TEXT_BYTES);
    let image = UserInput::Image {
        image: ImageReference::Inline {
            image_url: Arc::from("data:image/png;base64,original"),
        },
        detail: None,
    };
    let responses = [Arc::new(NodeReplResponse {
        sequence: 1,
        provenance: "source".to_owned(),
        items: vec![
            UserInput::Text {
                text: text.clone(),
                text_elements: Vec::new(),
            },
            image.clone(),
        ],
    })];
    for mode in [
        NodeReplReviewEvidenceMode::TextOnly,
        NodeReplReviewEvidenceMode::Multimodal,
    ] {
        let [fixed, elastic] =
            [ContextBudgeting::Fixed, ContextBudgeting::Elastic].map(|budgeting| {
                NodeReplContext {
                    responses: &responses,
                    omitted_responses: STORAGE_OMISSIONS,
                    mode,
                    budgeting,
                }
                .render_inputs()
                .into_iter()
                .map(|item| item.content)
                .collect::<Vec<_>>()
            });
        let rendered = serde_json::to_string(&elastic).unwrap();
        assert!(!serde_json::to_string(&fixed).unwrap().contains(&text));
        assert!(rendered.contains(&text));
        assert!(rendered.contains(&format!("node_repl_responses=\\\"{STORAGE_OMISSIONS}\\\"")));
        assert_eq!(
            elastic.contains(&image),
            mode == NodeReplReviewEvidenceMode::Multimodal
        );
    }

    // A fresh reviewer can receive the entire retained store after compaction.
    // Many small results must not consume its budget with protected headers alone.
    const RESPONSE_COUNT: u64 = 10_000;
    let responses = (1..=RESPONSE_COUNT)
        .map(|sequence| {
            let mut items = vec![UserInput::Text {
                text: format!("record {sequence}"),
                text_elements: Vec::new(),
            }];
            if sequence == RESPONSE_COUNT {
                items.push(image.clone());
            }
            Arc::new(NodeReplResponse {
                sequence,
                provenance: format!("tool=node_repl.js cell=cell-{sequence} call=call-{sequence}"),
                items,
            })
        })
        .collect::<Vec<_>>();
    let config =
        crate::budget::tests::complete_minimum_budget(crate::ElasticBudgetConfig::default());
    for mode in [
        NodeReplReviewEvidenceMode::TextOnly,
        NodeReplReviewEvidenceMode::Multimodal,
    ] {
        let context = prepare_context(
            std::borrow::Cow::Owned(CollectedContext {
                sections: vec![ContextSection::NodeReplEvidence(
                    crate::RenderedNodeReplEvidence {
                        content: repl::NodeReplEvidenceContent::Collected {
                            responses: responses.clone(),
                            omitted_responses: STORAGE_OMISSIONS,
                            mode,
                        },
                    },
                )],
            }),
            &ContextProfile::synchronous(),
            /*entry_number_offset*/ 0,
            ContextPresentation::SyncFull {
                session_id: "review",
            },
            ContextBudgeting::Elastic,
            &[],
        )
        .unwrap();
        let expected = context.clone().into_user_inputs().unwrap();
        let admitted = context
            .prepare_elastic_entries(&config)
            .unwrap()
            .enforce_budget(
                crate::RequestBudget {
                    max_input_tokens: crate::DEFAULT_MAX_INPUT_TOKENS,
                    existing_context_tokens: 0,
                },
                "Evidence omitted.".to_owned(),
            )
            .unwrap()
            .into_user_inputs()
            .unwrap();
        assert_eq!(admitted, expected);
        let sequences = admitted
            .iter()
            .filter_map(|item| {
                let UserInput::Text { text, .. } = item else {
                    return None;
                };
                text.strip_prefix("[REPL response ")?
                    .split_once(' ')?
                    .0
                    .parse::<u64>()
                    .ok()
            })
            .collect::<Vec<_>>();
        let first = sequences[0];
        assert!(first > 1);
        assert_eq!(sequences, (first..=RESPONSE_COUNT).collect::<Vec<_>>());
        let mut expected_records = Vec::new();
        for response in &responses[usize::try_from(first - 1).unwrap()..] {
            for text in [
                format!(
                    "[REPL response {} {}]\n",
                    response.sequence, response.provenance
                ),
                format!("record {}\n", response.sequence),
            ] {
                expected_records.push(UserInput::Text {
                    text,
                    text_elements: Vec::new(),
                });
            }
        }
        if mode == NodeReplReviewEvidenceMode::Multimodal {
            expected_records.push(image.clone());
        }
        assert!(
            admitted
                .windows(expected_records.len())
                .any(|items| items == expected_records)
        );
        let omitted = STORAGE_OMISSIONS + first - 1;
        assert!(admitted.contains(&UserInput::Text {
            text: format!(
                "<omitted node_repl_responses=\"{omitted}\" reason=\"resource_bounds\" />\n"
            ),
            text_elements: Vec::new(),
        }));
    }
}

#[test]
fn build_guardian_prompt_truncates_oversized_approval_reason() -> Result<(), SectionError> {
    let approval_reason = format!("policy-start {} policy-end", "x".repeat(10_000));
    let expected_reason = codex_utils_output_truncation::truncate_text(
        &approval_reason,
        codex_utils_output_truncation::TruncationPolicy::Tokens(/*tokens*/ 512),
    );

    let removed = approval_reason.len() - expected_reason.len();
    let action = crate::PlannedAction {
        arguments_truncated: false,
        kind: crate::PlannedActionKind::Command {
            json: serde_json::json!({
                "tool": "exec_command",
                "environment_id": "local",
                "command": ["git", "push"],
                "cwd": "/repo/codex-rs/core",
                "sandbox_permissions": "use_default",
                "tty": false,
            })
            .to_string(),
        },
        reason: Some(approval_reason),
        tool_descriptions: None,
    };
    let context = prepare_context(
        std::borrow::Cow::Owned(CollectedContext {
            sections: vec![ContextSection::PlannedAction(action)],
        }),
        &ContextProfile::synchronous(),
        /*entry_number_offset*/ 0,
        ContextPresentation::SyncFull {
            session_id: "11111111-1111-4111-8111-111111111111",
        },
        ContextBudgeting::Fixed,
        &[],
    )?;

    assert_eq!(
        context.truncated.per_item,
        [(crate::ElasticSection::PlannedAction, removed)].into()
    );
    let items = context.into_user_inputs()?;
    let reason_item = items
        .iter()
        .find_map(|item| match item {
            codex_protocol::user_input::UserInput::Text { text, .. }
                if text.contains("tokens truncated") =>
            {
                Some(text)
            }
            _ => None,
        })
        .expect("oversized approval reason should include a truncation marker");
    assert!(reason_item.starts_with("policy-start"));
    assert!(reason_item.ends_with("policy-end\n\n"));
    assert_eq!(reason_item, &format!("{expected_reason}\n\n"));

    Ok(())
}
