#![cfg(test)]

use super::*;
use crate::prompt_catalog::entries_tests::fixture;
use codex_extension_api::PreviousWorldStateSection::Absent;
use codex_extension_api::PreviousWorldStateSection::Known;
use codex_extension_api::PreviousWorldStateSection::Unknown;
use pretty_assertions::assert_eq;

#[test]
fn added_rows_fit_the_remaining_window_and_keep_their_allocation() {
    for layout in [
        SkillCatalogLayout::Descriptions,
        SkillCatalogLayout::DescriptionsAndNames,
    ] {
        let entries = [Entry {
            id: "plugin:notes".into(),
            name: "notes".into(),
            routes: [("cloud".into(), ["a".into(), "b".into(), "c".into()].into())].into(),
            description: "x📝".repeat(225),
            ..Default::default()
        }];
        for budget in [
            SkillMetadataBudget::Tokens(40),
            SkillMetadataBudget::Characters(160),
        ] {
            let mut snapshot = CatalogSnapshot::default();
            let body = snapshot.update(&entries, layout, budget).unwrap();
            assert!(body.contains("- notes [cloud] (plugin, 3 skills) - x"));
            assert!(
                budget.cost(&format!(
                    "{SKILLS_INSTRUCTIONS_OPEN_TAG}{body}{SKILLS_INSTRUCTIONS_CLOSE_TAG}"
                )) <= budget.limit()
            );
            assert!(
                snapshot
                    .update(&entries, layout, budget.with_limit(/*limit*/ 1000))
                    .is_none()
            );
        }
    }
}

#[test]
fn grants_are_revalidated_once_even_with_no_metadata_budget() {
    let layout = SkillCatalogLayout::Descriptions;
    let mut snapshot = CatalogSnapshot::default();
    let mut entries = [Entry {
        id: "repo".into(),
        name: "approved".into(),
        access: [("temporary".into(), true), ("permanent".into(), false)].into(),
        ..Entry::default()
    }];
    snapshot
        .initial(
            &entries,
            layout,
            SkillMetadataBudget::Tokens(1000),
            /*include_usage*/ false,
            /*metrics*/ None,
        )
        .unwrap();
    let mut update =
        |entries: &[Entry]| snapshot.update(entries, layout, SkillMetadataBudget::Tokens(0));
    entries[0].access.remove("permanent");
    assert_eq!(update(&entries), None);
    assert!(update(&[]).unwrap().contains(REVALIDATE_SKILLS));
    assert_eq!(update(&[]), None);
    assert!(update(&entries).unwrap().contains(RESTORED_SKILLS));
    assert_eq!(update(&entries), None);
}

#[test]
fn empty_notices_do_not_suppress_first_listings_or_refund_known_usage() {
    let section = grouped_world_state_section(
        SkillCatalogLayout::Descriptions,
        Arc::default(),
        CatalogAccess::default(),
        Arc::new(fixture(/*mask*/ 2)),
        SkillMetadataBudget::Tokens(1_000),
        /*include_usage*/ false,
        /*metrics*/ None,
    );
    let tagged =
        |body: &str| format!("{SKILLS_INSTRUCTIONS_OPEN_TAG}{body}{SKILLS_INSTRUCTIONS_CLOSE_TAG}");
    assert!(!section.matches_legacy_fragment(
        "developer",
        &tagged("\n## Cloud skills update\nNo cloud skills are currently available.\n")
    ));
    assert!(section.matches_legacy_fragment(
        "developer",
        &tagged("\n## Skills\n### Available skills\n- note\n")
    ));
    let (state, listing) = section.render_diff(Unknown);
    assert_eq!(state, section.render_diff(Absent).0);
    assert!(
        section
            .render_diff(Known(state.as_ref().unwrap()))
            .1
            .is_none()
    );
    assert!(listing.is_some());
    let mut state = state.unwrap();
    assert_eq!(state["version"], SNAPSHOT_VERSION);
    state.as_object_mut().unwrap().remove("version");
    let (migrated, repeated) = section.render_diff(Known(&state));
    assert!(repeated.is_none());
    assert_eq!(migrated.unwrap()["usage"], state["usage"]);
    state["version"] = serde_json::json!(SNAPSHOT_VERSION + 1);
    assert!(section.render_diff(Known(&state)).1.is_none());
}
