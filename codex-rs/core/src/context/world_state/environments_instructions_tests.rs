use super::*;
use crate::context::ContextualUserFragment;
use crate::context::world_state::WorldState;
use crate::context::world_state::test_support::render_section_cases;
use codex_protocol::models::ResponseItem;
use pretty_assertions::assert_eq;

#[test]
fn snapshots() {
    use PreviousSectionState::Absent;
    use PreviousSectionState::Known;
    use PreviousSectionState::Unknown;

    let disabled = EnvironmentsInstructionsState::default();
    let inline = EnvironmentsInstructionsState::new(
        /*enabled*/ true,
        EnvironmentStatusMode::Inline,
        /*wait_available*/ false,
    );
    let with_wait = EnvironmentsInstructionsState::new(
        /*enabled*/ true,
        EnvironmentStatusMode::OnUse,
        /*wait_available*/ true,
    );
    let without_wait = EnvironmentsInstructionsState {
        wait_available: false,
        ..with_wait
    };

    insta::assert_snapshot!(render_section_cases(&[
        (Absent, Absent),
        (Absent, Known(&disabled)),
        (Absent, Known(&inline)),
        (Known(&disabled), Known(&with_wait)),
        (Absent, Known(&without_wait)),
        (Known(&with_wait), Known(&with_wait)),
        (Known(&with_wait), Known(&disabled)),
        (Unknown, Known(&disabled)),
        (Unknown, Known(&with_wait)),
    ]));
}

#[test]
fn legacy_guidance_is_not_injected_again() {
    let mut world_state = WorldState::default();
    world_state.add_section(EnvironmentsInstructionsState::new(
        /*enabled*/ true,
        EnvironmentStatusMode::Inline,
        /*wait_available*/ true,
    ));
    let legacy: ResponseItem = ContextualUserFragment::into(EnvironmentsInstructions::default());

    assert!(
        world_state
            .render_history_fragment_diff(/*previous*/ None, &[legacy])
            .1
            .is_empty()
    );
}

#[test]
fn persisted_guidance_is_restored_only_when_missing_from_history() {
    let mut world_state = WorldState::default();
    world_state.add_section(EnvironmentsInstructionsState::new(
        /*enabled*/ true,
        EnvironmentStatusMode::Inline,
        /*wait_available*/ true,
    ));
    let snapshot = world_state.render_full().0;
    let retained: ResponseItem = ContextualUserFragment::into(EnvironmentsInstructions::default());

    assert_eq!(
        world_state
            .render_history_fragment_diff(Some(&snapshot), &[])
            .1
            .len(),
        1
    );
    assert!(
        world_state
            .render_history_fragment_diff(Some(&snapshot), &[retained])
            .1
            .is_empty()
    );
}
