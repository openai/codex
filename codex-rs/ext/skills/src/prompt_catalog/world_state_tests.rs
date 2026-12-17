#![cfg(test)]

use super::*;
use crate::prompt_catalog::entries_tests::fixture;
use codex_extension_api::PreviousWorldStateSection::Absent;
use codex_extension_api::PreviousWorldStateSection::Known;
use codex_extension_api::PreviousWorldStateSection::Unknown;
use pretty_assertions::assert_eq;

#[test]
fn authority_labels_follow_plugin_name_collisions() {
    use crate::catalog::SkillSourceKind;
    use crate::prompt_catalog::catalog_entries;

    let mut step = fixture(/*mask*/ 6);
    let project = |step: &SkillsStepState| {
        catalog_entries(
            &PluginIndex::default(),
            step,
            &BTreeMap::new(),
            &CatalogAccess::default(),
        )
    };
    let shared = project(&step);
    let mut snapshot = CatalogSnapshot::default();
    let layout = SkillCatalogLayout::Descriptions;
    let budget = SkillMetadataBudget::Tokens(1000);
    let initial = snapshot.update(&shared, layout, budget).unwrap();
    assert!(initial.contains("- notes (plugin, 1 skill)"));

    // A local plugin now has the same name as the Cloud plugin.
    for skill in &mut step.catalog.merged.entries {
        if skill.authority.kind == SkillSourceKind::Executor && skill.plugin_id.is_some() {
            skill.plugin_id = Some("notes@local".into());
            skill.remote_plugin_id = None;
        }
    }
    let distinct = project(&step);
    assert!(
        snapshot
            .update(&distinct, layout, SkillMetadataBudget::Tokens(0))
            .is_none()
    );
    let update = snapshot.update(&distinct, layout, budget).unwrap();
    assert!(update.contains("- notes [cloud] (plugin, 1 skill)"));
    assert!(update.contains("- notes [executor] (plugin, 1 skill)"));
    assert!(snapshot.update(&distinct, layout, budget).is_none());
    let restored = snapshot.update(&shared, layout, budget).unwrap();
    assert!(restored.contains("- notes (plugin, 1 skill)"));
}

#[test]
fn switching_to_read_by_name_removes_remote_locations_from_grouped_updates() {
    for mask in [2, 4] {
        let step = fixture(mask);
        let layout = SkillCatalogLayout::DescriptionsAndNames;
        let budget = SkillMetadataBudget::Tokens(1000);
        let project = |access| {
            super::super::catalog_entries(&PluginIndex::default(), &step, &BTreeMap::new(), &access)
        };
        let mut snapshot = CatalogSnapshot::default();
        let paths = project(CatalogAccess::default());
        let names = project(CatalogAccess {
            omit_package_paths: true,
            ..Default::default()
        });
        let first = snapshot.update(&paths, layout, budget).unwrap();
        assert!(first.contains("skill://"), "{first}");
        let update = snapshot.update(&names, layout, budget).unwrap();
        assert_eq!(
            update,
            "\n## Added or updated plugins and skills\n- search\n"
        );
        assert_eq!(snapshot.update(&names, layout, budget), None);
        assert_eq!(
            snapshot
                .update(&paths, layout, budget)
                .unwrap()
                .lines()
                .last(),
            first.lines().last()
        );
    }
}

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
            assert!(body.contains("- notes (plugin, 3 skills) - x"));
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
