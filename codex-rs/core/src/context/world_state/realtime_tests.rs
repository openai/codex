use super::super::test_support::render_section_cases;
use super::*;
use codex_protocol_test_support::ContentItemTestExt;

fn state(active: bool, start_instructions: Option<&str>) -> RealtimeState {
    RealtimeState::new(
        active,
        /*call_start*/ None,
        start_instructions,
        /*end_instructions*/ None,
    )
}

#[test]
fn snapshots() {
    use PreviousSectionState::Absent;
    use PreviousSectionState::Known;
    use PreviousSectionState::Unknown;

    let inactive = state(/*active*/ false, /*start_instructions*/ None);
    let active = state(/*active*/ true, /*start_instructions*/ None);
    let custom_active = state(/*active*/ true, Some("custom realtime instructions"));
    let changed_custom_active = state(
        /*active*/ true,
        Some("changed custom realtime instructions"),
    );

    insta::assert_snapshot!(render_section_cases(&[
        (Absent, Absent),
        (Absent, Known(&inactive)),
        (Absent, Known(&active)),
        (Known(&inactive), Known(&active)),
        (Known(&inactive), Known(&custom_active)),
        (Known(&active), Known(&active)),
        (Known(&custom_active), Known(&changed_custom_active)),
        (Known(&active), Known(&inactive)),
        (Unknown, Known(&active)),
        (Unknown, Known(&inactive)),
    ]));
}

#[test]
fn retained_fragment_matcher_matches_realtime_fragments() {
    let start = RealtimeStartWithInstructions::new("custom instructions")
        .render()
        .expect_text();
    let end = RealtimeEndInstructions::new().render().expect_text();

    assert!(RealtimeState::matches_legacy_fragment("developer", &start));
    assert!(RealtimeState::matches_legacy_fragment("developer", &end));
}

#[test]
fn identical_override_and_default_do_not_repeat_start_instructions() {
    for configured in [Some("configured instructions"), None] {
        let default = state(/*active*/ true, configured);
        let explicit = RealtimeState::new(
            /*active*/ true,
            Some(configured.unwrap_or(codex_prompts::START_INSTRUCTIONS.trim())),
            configured,
            /*end_instructions*/ None,
        );
        for (previous, current) in [(&default, &explicit), (&explicit, &default)] {
            let (snapshot, updates) =
                current.render_diff(PreviousSectionState::Known(&previous.snapshot));
            assert!(snapshot.is_none());
            assert!(updates.is_empty());
        }
    }
}
