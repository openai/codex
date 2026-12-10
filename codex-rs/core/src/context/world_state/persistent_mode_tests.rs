//! Covers persistent-context transitions independently of effort selection.

use super::*;
use crate::context::world_state::WorldState;
use pretty_assertions::assert_eq;

#[test]
fn persistent_instructions_follow_mode_and_catalog_updates_without_duplicates() {
    let mut history = Vec::new();
    let mut previous = None;
    let replacement = format!("{REPLACEMENT_NOTICE}\n\nupdated instructions");

    for (enabled, instructions, expected) in [
        (false, "", None),
        (true, "instructions", Some("instructions")),
        (true, "instructions", None),
        (true, "updated instructions", Some(replacement.as_str())),
        (true, "", Some(REMOVAL_NOTICE)),
        (true, "", None),
        (true, "instructions", Some("instructions")),
        (false, "", Some(REMOVAL_NOTICE)),
        (false, "", None),
    ] {
        let mut world_state = WorldState::default();
        world_state.add_section(PersistentModeState::new(
            enabled,
            instructions,
            /*approval_request_tool*/ None,
            "functions.send_user_message_async",
        ));
        let (snapshot, fragments) =
            world_state.render_history_fragment_diff(previous.as_ref(), &history);
        let updates = fragments
            .into_iter()
            .map(ContextualUserFragment::into_boxed_response_item)
            .collect::<Vec<_>>();
        assert_eq!(
            updates,
            expected
                .map(|instructions| {
                    ContextualUserFragment::into(PersistentModeState {
                        instructions: instructions.to_string(),
                    })
                })
                .into_iter()
                .collect::<Vec<_>>()
        );
        history.extend(updates);
        previous = Some(snapshot);
    }
}

#[test]
fn fresh_window_restores_full_instructions_with_the_renewed_deadline() {
    use crate::context_manager::updates::merge_world_state_updates;

    let state = |deadline: &str| {
        let mut world = WorldState::default();
        world.add_section(PersistentTurnBudgetState::Active {
            turn_id: "turn".into(),
            instructions: "Check the report.".into(),
            deadline_message: deadline.into(),
        });
        world
    };
    let previous = state("Finish Monday.").render_full().0;
    let renewed = state("Finish Tuesday.");
    let (after_update, _) = renewed.render_history_diff(Some(&previous), &[]);
    let (after_compaction, updates) = renewed.render_full();
    assert_eq!(after_update, after_compaction);
    assert_eq!(
        merge_world_state_updates(updates),
        vec![message_from_parts(
            "developer",
            vec![AnnotatedContent::text(
                "<developer_instructions>Check the report.</developer_instructions>\n\nFinish Tuesday.",
                ContentItemKind("persistent_mode.turn_budget".into()),
                ContentItemMetadata::harness(),
            )],
        )]
    );
    assert!(
        renewed
            .render_history_diff(Some(&after_compaction), &[])
            .1
            .is_empty()
    );
}

#[test]
fn retained_persistent_instructions_are_replaced_or_retired_without_a_snapshot() {
    let retained = ContextualUserFragment::into(PersistentModeState {
        instructions: "previous instructions".to_string(),
    });
    for (enabled, expected) in [
        (
            true,
            format!("{REPLACEMENT_NOTICE}\n\ncurrent instructions"),
        ),
        (false, REMOVAL_NOTICE.to_string()),
    ] {
        let mut world_state = WorldState::default();
        world_state.add_section(PersistentModeState::new(
            enabled,
            "current instructions",
            /*approval_request_tool*/ None,
            "functions.send_user_message_async",
        ));
        assert_eq!(
            world_state
                .render_history_fragment_diff(
                    /*previous*/ None,
                    std::slice::from_ref(&retained)
                )
                .1
                .into_iter()
                .map(ContextualUserFragment::into_boxed_response_item)
                .collect::<Vec<_>>(),
            vec![ContextualUserFragment::into(PersistentModeState {
                instructions: expected,
            })]
        );
    }
}
