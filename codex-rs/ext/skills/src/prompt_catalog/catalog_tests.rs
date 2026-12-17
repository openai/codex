#![cfg(test)]

use super::*;
use crate::SkillsExtensionConfig;
use crate::catalog::SkillAuthority;
use crate::catalog::SkillCatalog;
use crate::catalog::SkillCatalogEntry;
use crate::catalog::SkillPackageId;
use crate::catalog::SkillResourceId;
use crate::render::SkillMetadataBudget;
use crate::step_state::CatalogStatus;
use crate::step_state::SkillStepCatalog;
use codex_protocol::protocol::SKILLS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::SKILLS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol_test_support::ContentItemTestExt;
use codex_utils_string::approx_token_count;
use pretty_assertions::assert_eq;

#[test]
fn layouts_differ_only_in_whether_they_show_plugin_children() {
    let step = super::entries_tests::fixture(/*mask*/ 7);
    let entries = catalog_entries(
        &super::entries_tests::notes_metadata(),
        &step,
        &BTreeMap::new(),
        &CatalogAccess::default(),
    );
    for (layout, suffix) in [
        (SkillCatalogLayout::Descriptions, ""),
        (SkillCatalogLayout::DescriptionsAndNames, " | find"),
    ] {
        let listing = budget::render(
            &entries,
            layout,
            SkillMetadataBudget::Tokens(1000),
            /*include_usage*/ false,
        );
        let text = listing.body.unwrap();
        assert_eq!(listing.report.included_count, 4);
        assert!(text.contains("- `r0` = `/skills`"));
        assert!(!text.contains("private"));
        let row = text
            .lines()
            .find(|line| line.starts_with("- notes ["))
            .unwrap();
        assert_eq!(
            row,
            format!("- notes [r0/notes:find/SKILL.md] (plugin, 1 skill) - Organize notes.{suffix}")
        );
    }
}

#[test]
fn grouped_pathless_skills_show_each_name_once() {
    let mut step = super::entries_tests::fixture(/*mask*/ 1);
    let mut host = step.host_catalog.clone().unwrap();
    let template = host.entries[0].clone();
    let names = (1..=15)
        .map(|i| format!("action-{i:02}"))
        .collect::<Vec<_>>();
    host.entries.extend(names.iter().map(|name| {
        let mut skill = template.clone();
        skill.name = format!("notes:{name}");
        skill.id = SkillPackageId(format!("skill://host/{}", skill.name));
        skill
    }));
    let access = CatalogAccess {
        pathless_host: Some(host),
        ..Default::default()
    };
    let plugin = "- notes (plugin, 16 skills) - Organize notes.";
    for (layout, expected) in [
        (SkillCatalogLayout::Descriptions, plugin.to_owned()),
        (
            SkillCatalogLayout::DescriptionsAndNames,
            format!("{plugin} | {}, find", names.join(", ")),
        ),
    ] {
        step.catalog_layout = layout;
        let entries = catalog_entries(
            &super::entries_tests::notes_metadata(),
            &step,
            &BTreeMap::new(),
            &access,
        );
        let listing = budget::render(
            &entries,
            layout,
            SkillMetadataBudget::Tokens(1000),
            /*include_usage*/ false,
        );
        assert_eq!(listing.report.omitted_count, 0);
        let body = listing.body.unwrap();
        let rows = body
            .lines()
            .filter(|line| line.starts_with("- "))
            .collect::<Vec<_>>();
        assert_eq!(rows, [expected.as_str(), "- search"]);
    }
}

#[test]
fn same_named_host_plugins_keep_distinct_handles_only_in_the_names_layout() {
    let mut step = super::entries_tests::fixture(/*mask*/ 1);
    let mut host = step.host_catalog.clone().unwrap();
    host.entries = ["personal", "work"]
        .map(|market| {
            let mut skill = host.entries[0].clone();
            skill.id = SkillPackageId(format!("/{market}/notes/find/SKILL.md"));
            skill.plugin_id = Some(format!("notes@{market}"));
            skill.remote_plugin_id = None;
            skill.plugin_description = Some(market.into());
            skill
        })
        .into();
    step.apply_host_read_names(&mut host);
    let personal = host.entries[0].read_locator();
    let work = host.entries[1].read_locator();
    let access = CatalogAccess {
        pathless_host: Some(host),
        ..Default::default()
    };
    let mut rows = |layout| {
        step.catalog_layout = layout;
        catalog_entries(&PluginIndex::default(), &step, &BTreeMap::new(), &access)
            .iter()
            .map(|entry| budget::Row::new(entry).line(layout, ENTRY_TOKENS))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        rows(SkillCatalogLayout::DescriptionsAndNames),
        [
            format!("- notes [skills.read {personal}] (plugin, 1 skill) - personal | find\n"),
            format!("- notes [skills.read {work}] (plugin, 1 skill) - work | find\n"),
        ]
    );
    assert_eq!(
        rows(SkillCatalogLayout::Descriptions),
        [
            "- notes [host] (plugin, 1 skill) - personal\n",
            "- notes [host] (plugin, 1 skill) - work\n",
        ]
    );
}

#[test]
fn same_named_plugins_keep_unique_handles_when_child_names_are_clipped() {
    let mut step = super::entries_tests::fixture(/*mask*/ 1);
    step.catalog_layout = SkillCatalogLayout::DescriptionsAndNames;
    let mut host = step.host_catalog.clone().unwrap();
    let template = host.entries[0].clone();
    host.entries.clear();
    for (market, unique) in [("personal", "save"), ("work", "send")] {
        let shared = (1..=8).map(|i| format!("action-{i:02}"));
        for name in shared.chain([unique.to_owned()]) {
            let mut skill = template.clone();
            skill.name = format!("notes:{name}");
            skill.id = SkillPackageId(format!("/{market}/notes/{name}/SKILL.md"));
            skill.plugin_id = Some(format!("notes@{market}"));
            skill.remote_plugin_id = None;
            skill.plugin_description = Some(format!("{market:.<60}").into());
            host.entries.push(skill);
        }
    }
    step.apply_host_read_names(&mut host);
    let access = CatalogAccess {
        pathless_host: Some(host),
        ..Default::default()
    };
    let entries = catalog_entries(&PluginIndex::default(), &step, &BTreeMap::new(), &access);
    let rows = entries
        .iter()
        .map(|entry| budget::Row::new(entry).line(step.catalog_layout, ENTRY_TOKENS))
        .collect::<Vec<_>>();
    let [personal, work] = rows.as_slice() else {
        panic!("expected both notes plugins: {rows:?}");
    };
    assert!(personal.contains("skills.read notes:save]"), "{personal}");
    assert!(work.contains("skills.read notes:send]"), "{work}");
}

#[test]
fn grouped_pathless_standalone_keeps_its_qualified_read_handle() {
    let mut step = super::entries_tests::fixture(/*mask*/ 3);
    step.catalog_layout = SkillCatalogLayout::DescriptionsAndNames;
    let mut host = step.host_catalog.clone().unwrap();
    step.apply_host_read_names(&mut host);
    let handle = host.entries[2].read_locator();
    let access = CatalogAccess {
        omit_package_paths: true,
        pathless_host: Some(host),
        ..Default::default()
    };
    let entries = catalog_entries(
        &super::entries_tests::notes_metadata(),
        &step,
        &BTreeMap::new(),
        &access,
    );
    let listing = budget::render(
        &entries,
        step.catalog_layout,
        SkillMetadataBudget::Tokens(1000),
        /*include_usage*/ false,
    );
    let body = listing.body.unwrap();
    let rows = body
        .lines()
        .filter(|line| line.starts_with("- "))
        .collect::<Vec<_>>();
    assert_eq!(
        rows,
        [
            "- notes (plugin, 1 skill) - Organize notes. | find",
            "- search [cloud]",
            &format!("- search [skills.read {handle}]"),
        ]
    );
}

#[test]
fn both_layouts_only_omit_descriptions_for_standalone_skills() {
    let mut step = super::entries_tests::fixture(/*mask*/ 7);
    for omit_descriptions in [false, true] {
        step.config.omit_descriptions = omit_descriptions;
        let entries = catalog_entries(
            &super::entries_tests::notes_metadata(),
            &step,
            &BTreeMap::new(),
            &CatalogAccess::default(),
        );
        for layout in [
            SkillCatalogLayout::Descriptions,
            SkillCatalogLayout::DescriptionsAndNames,
        ] {
            let listing = budget::render(
                &entries,
                layout,
                SkillMetadataBudget::Tokens(1000),
                /*include_usage*/ false,
            );
            let body = listing.body.unwrap();
            assert!(body.contains("Organize notes."));
            assert_eq!(body.matches("- search [").count(), 3);
            assert_eq!(
                body.matches("Search the notes.").count(),
                if omit_descriptions { 0 } else { 3 }
            );
        }
    }
}

#[test]
fn tight_catalog_keeps_defaults_before_alphabetically_earlier_user_plugins() {
    let entries = super::entries_tests::prioritized_entries();
    for layout in [
        SkillCatalogLayout::Descriptions,
        SkillCatalogLayout::DescriptionsAndNames,
    ] {
        let render = |entries, cap| {
            budget::render(
                entries,
                layout,
                SkillMetadataBudget::Characters(cap),
                /*include_usage*/ false,
            )
        };
        let minimum = render(&entries[..2], usize::MAX).body.unwrap();
        let cap = minimum.replace(" | work", "").len()
            + SKILLS_INSTRUCTIONS_OPEN_TAG.len()
            + SKILLS_INSTRUCTIONS_CLOSE_TAG.len();
        let listing = render(&entries, cap);
        assert_eq!(
            listing.shown.keys().copied().collect::<Vec<_>>(),
            [
                "plugin:xray@openai-primary-runtime",
                "plugin:yankee@openai-bundled"
            ]
        );
    }
}

#[test]
fn both_caps_preserve_names_and_share_remaining_space() {
    let make_entry = |name: &str| Entry {
        name: name.to_owned(),
        description: "é".repeat(400),
        routes: [(
            "cloud".into(),
            ["child-a", "child-b", "longer-child-name"]
                .map(str::to_owned)
                .into(),
        )]
        .into(),
        ..Default::default()
    };
    let entries = [make_entry("alpha"), make_entry("bravo")];
    let mut saw_two_names_only = false;
    let mut saw_suffix_omitted = false;
    let mut observed_child_lists = BTreeSet::new();
    for limit in 0..250 {
        let Some(body) = budget::render(
            &entries,
            SkillCatalogLayout::DescriptionsAndNames,
            SkillMetadataBudget::Tokens(limit),
            /*include_usage*/ false,
        )
        .body
        else {
            continue;
        };
        assert!(
            approx_token_count(&format!(
                "{SKILLS_INSTRUCTIONS_OPEN_TAG}{body}{SKILLS_INSTRUCTIONS_CLOSE_TAG}"
            )) <= limit
        );
        let rows = body
            .lines()
            .filter(|line| line.starts_with("- "))
            .collect::<Vec<_>>();
        assert!(
            rows.iter()
                .all(|row| approx_token_count(&format!("{row}\n")) <= 100)
        );
        if rows.len() == 1 {
            assert_eq!(rows[0], "- alpha (plugin, 3 skills)");
            saw_suffix_omitted = true;
        } else {
            assert_eq!(rows[0].matches('é').count(), rows[1].matches('é').count());
            saw_two_names_only |= rows.iter().all(|row| !row.contains(" - "));
        }
        for row in rows {
            assert!(row.contains("(plugin, 3 skills)"), "{row}");
            observed_child_lists.insert(row.split_once(" | ").map(|(_, names)| names.to_owned()));
            let chars = row.matches('é').count();
            assert!(chars * 2 + "alpha - ".len() <= 64 * 4);
            if row.contains("child-a") {
                assert!(row.contains("... | "));
                assert_eq!(chars, (64 * 4 - "alpha - ...".len()) / 2);
            }
        }
    }
    assert!(saw_two_names_only && saw_suffix_omitted);
    assert_eq!(
        observed_child_lists,
        [
            None,
            Some("child-a (+2 more)".to_owned()),
            Some("child-a, child-b (+1 more)".to_owned()),
            Some("child-a, child-b, longer-child-name".to_owned()),
        ]
        .into()
    );
}

#[test]
fn grouped_updates_only_emit_visible_changes_within_the_remaining_window_budget() {
    use codex_extension_api::PreviousWorldStateSection::Absent;
    use codex_extension_api::PreviousWorldStateSection::Known;
    use std::sync::Arc;

    for layout in [
        SkillCatalogLayout::Descriptions,
        SkillCatalogLayout::DescriptionsAndNames,
    ] {
        let section = |children: &[&str], description: &str, limit| {
            let entries = children
                .iter()
                .map(|name| {
                    let mut skill = SkillCatalogEntry::new(
                        SkillPackageId(format!("skill://notes/{name}")),
                        SkillAuthority::new(SkillSourceKind::Cloud, "cloud"),
                        format!("notes:{name}"),
                        "Child instructions.",
                        SkillResourceId::new(format!("skill://notes/{name}/SKILL.md")),
                    )
                    .with_remote_plugin_id(Some("notes-id".into()));
                    skill.plugin_description = Some(description.into());
                    skill
                })
                .collect();
            let step = SkillsStepState {
                catalog_layout: Default::default(),
                discovery_v2: false,
                tools_enabled: true,
                host_catalog: None,
                host_reads: None,
                catalog: SkillStepCatalog::new(
                    /*cloud*/ None,
                    SkillCatalog {
                        entries,
                        ..Default::default()
                    },
                    /*discovery_v2*/ false,
                    Default::default(),
                ),
                cloud_status: CatalogStatus::Enabled,
                config: SkillsExtensionConfig {
                    include_instructions: true,
                    catalog_layout: Default::default(),
                    catalog_deltas_enabled: false,
                    omit_descriptions: false,
                    max_context_tokens: None,
                    bundled_skills_enabled: false,
                    cloud_skill_enabled: true,
                },
            };
            grouped_world_state_section(
                layout,
                Arc::default(),
                CatalogAccess::default(),
                Arc::new(step),
                SkillMetadataBudget::Tokens(limit),
                /*include_usage*/ false,
                /*metrics*/ None,
            )
        };
        let long = "A long description ".repeat(30);
        let initial = section(&["find", "save"], &long, 1000);
        let (snapshot, first) = initial.render_diff(Absent);
        let snapshot = snapshot.unwrap();
        let first = first.unwrap();
        let clipped_edit = section(&["find", "save"], &format!("{long}new ending"), 1000);
        assert!(clipped_edit.render_diff(Known(&snapshot)).1.is_none());
        let removed = section(&["save"], &long, 1000);
        let (snapshot, update) = removed.render_diff(Known(&snapshot));
        assert!(update.is_none());
        let snapshot = snapshot.unwrap();
        let edited = section(&["save"], "Save notes.", 1000);
        let (updated, update) = edited.render_diff(Known(&snapshot));
        let update = update.unwrap();
        assert!(
            update
                .body()
                .clone()
                .expect_text()
                .contains("notes (plugin, 1 skill) - Save notes.")
        );
        assert!(edited.render_diff(Known(&updated.unwrap())).1.is_none());
        let cost = |body: &str| {
            approx_token_count(&format!(
                "{SKILLS_INSTRUCTIONS_OPEN_TAG}{body}{SKILLS_INSTRUCTIONS_CLOSE_TAG}"
            ))
        };
        let limit =
            cost(&first.body().clone().expect_text()) + cost(&update.body().clone().expect_text());
        for (cap, fits) in [(limit - 1, false), (limit, true)] {
            let (state, delta) =
                section(&["save"], "Save notes.", cap).render_diff(Known(&snapshot));
            assert_eq!(delta.is_some(), fits);
            if fits {
                let added = section(&["save", "publish"], "Save notes.", cap);
                assert!(added.render_diff(Known(&state.unwrap())).1.is_none());
                assert!(
                    added
                        .render_diff(Absent)
                        .1
                        .unwrap()
                        .body()
                        .clone()
                        .expect_text()
                        .contains("(plugin, 2 skills)")
                );
            }
        }
    }
}

#[test]
fn an_unrepresentable_locator_does_not_hide_the_rest_of_the_catalog() {
    let entries = [
        Entry {
            id: "oversized".into(),
            name: "a".into(),
            routes: [("p".repeat(410), BTreeSet::new())].into(),
            ..Default::default()
        },
        Entry {
            id: "visible".into(),
            name: "b".into(),
            routes: [("cloud".into(), BTreeSet::new())].into(),
            ..Default::default()
        },
    ];
    let listing = budget::render(
        &entries,
        SkillCatalogLayout::Descriptions,
        SkillMetadataBudget::Tokens(1000),
        /*include_usage*/ false,
    );
    assert_eq!(listing.ceiling, ENTRY_TOKENS);
    assert_eq!(
        listing.shown.keys().copied().collect::<Vec<_>>(),
        ["visible"]
    );
    assert_eq!(listing.report.omitted_count, 1);
}

#[test]
fn requested_usage_instructions_are_included_in_the_catalog_budget() {
    let entries = [Entry {
        name: "notes".into(),
        routes: [("cloud".into(), BTreeSet::new())].into(),
        ..Default::default()
    }];
    let render = |cap, usage| {
        budget::render(
            &entries,
            SkillCatalogLayout::Descriptions,
            SkillMetadataBudget::Characters(cap),
            usage,
        )
        .body
    };
    let minimum = render(usize::MAX, true).unwrap();
    assert!(minimum.contains("### How to use skills"));
    assert!(minimum.contains("- Trigger rules:"));
    let exact = minimum.chars().count()
        + SKILLS_INSTRUCTIONS_OPEN_TAG.len()
        + SKILLS_INSTRUCTIONS_CLOSE_TAG.len();
    assert_eq!(render(exact, true), Some(minimum));
    assert!(render(exact - 1, true).is_none());
    assert!(
        !render(exact - 1, false)
            .unwrap()
            .contains("### How to use skills")
    );
}

#[test]
fn grouped_catalog_shows_mixed_sources_with_usage() {
    let step =
        super::entries_tests::fixture_for_discovery(/*mask*/ 7, /*discovery_v2*/ true);
    let entries = catalog_entries(
        &super::entries_tests::notes_metadata(),
        &step,
        &BTreeMap::new(),
        &CatalogAccess::default(),
    );
    let listing = budget::render(
        &entries,
        SkillCatalogLayout::DescriptionsAndNames,
        SkillMetadataBudget::Tokens(2_000),
        /*include_usage*/ true,
    );
    let body = listing.body.unwrap();
    assert!(body.contains("executor via skills.installations"));
    insta::assert_snapshot!(
        "grouped_skills_with_usage",
        format!("{SKILLS_INSTRUCTIONS_OPEN_TAG}{body}{SKILLS_INSTRUCTIONS_CLOSE_TAG}")
    );
}

#[test]
fn minimum_plugin_row_counts_every_represented_skill_in_either_layout() {
    let entries = [Entry {
        name: "notes".into(),
        routes: [("cloud".into(), ["a".into(), "b".into(), "c".into()].into())].into(),
        ..Entry::default()
    }];
    let render = |layout, limit| {
        budget::render(
            &entries,
            layout,
            SkillMetadataBudget::Characters(limit),
            /*include_usage*/ false,
        )
    };
    let minimum = render(SkillCatalogLayout::Descriptions, usize::MAX)
        .body
        .unwrap();
    let limit = minimum.chars().count()
        + SKILLS_INSTRUCTIONS_OPEN_TAG.len()
        + SKILLS_INSTRUCTIONS_CLOSE_TAG.len();
    for layout in [
        SkillCatalogLayout::Descriptions,
        SkillCatalogLayout::DescriptionsAndNames,
    ] {
        let listing = render(layout, limit);
        assert_eq!(listing.report.included_count, 3);
        assert_eq!(listing.report.omitted_count, 0);
        assert_eq!(listing.printed_names, 0);
        assert_eq!(listing.plugin_rows, 1);
        assert_eq!(listing.body.as_deref(), Some(minimum.as_str()));
    }
}

#[test]
fn a_disabled_sibling_keeps_the_other_skills_discoverable_within_the_row_budget() {
    let mut step = super::entries_tests::fixture(/*mask*/ 1);
    let host = step.host_catalog.as_mut().unwrap();
    let template = host.entries[0].clone();
    host.entries = (0..30)
        .map(|i| {
            let mut skill = template
                .clone()
                .with_display_path(format!("/skills/s{i:02}/SKILL.md"));
            skill.name = format!("notes:s{i:02}");
            skill.enabled = i != 0;
            skill
        })
        .collect();
    let entries = catalog_entries(
        &super::entries_tests::notes_metadata(),
        &step,
        &BTreeMap::new(),
        &CatalogAccess::default(),
    );
    for layout in [
        SkillCatalogLayout::Descriptions,
        SkillCatalogLayout::DescriptionsAndNames,
    ] {
        let listing = budget::render(
            &entries,
            layout,
            SkillMetadataBudget::Tokens(1000),
            /*include_usage*/ false,
        );
        let body = listing.body.unwrap();
        let line = body
            .lines()
            .find(|line| line.starts_with("- notes ["))
            .unwrap();
        assert!(line.contains("(plugin, 29 skills)"));
        assert!(approx_token_count(&format!("{line}\n")) <= 100);
        let paths = line.split_once('[').unwrap().1.split_once(']').unwrap().0;
        let expected = (1..=listing.report.included_count)
            .map(|i| format!("r0/s{i:02}/SKILL.md"))
            .collect::<Vec<_>>();
        assert_eq!(paths, expected.join(", "));
        assert!(listing.report.included_count > 0 && listing.report.omitted_count > 0);
        assert_eq!(
            listing.report.included_count + listing.report.omitted_count,
            29
        );
        assert!(!body.contains("s00"));
    }
}
