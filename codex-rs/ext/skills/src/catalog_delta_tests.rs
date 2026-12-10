use super::*;
use crate::catalog::SkillAuthority;
use crate::catalog::SkillCatalog;
use crate::catalog::SkillCatalogEntry;
use crate::catalog::SkillPackageId;
use crate::catalog::SkillResourceId;
use crate::catalog::SkillSourceKind;
use crate::render::PreparedSkillCatalog;
use crate::render::SkillCatalogRenderPolicy;
use pretty_assertions::assert_eq;

fn host_delta(names: &[&str], pathless: bool) -> CatalogDelta {
    let root = "/work/project/.agents/skills";
    let catalog = SkillCatalog {
        entries: names
            .iter()
            .map(|&name| {
                let folder = if name == "legacy" { "other" } else { name };
                let path = format!("{root}/{folder}/SKILL.md");
                SkillCatalogEntry::new(
                    SkillPackageId(path.clone()),
                    SkillAuthority::new(SkillSourceKind::Host, "host"),
                    name,
                    "Instructions",
                    SkillResourceId::new(path),
                )
                .with_alias_root(root)
            })
            .collect(),
        ..SkillCatalog::default()
    };
    let policy = SkillCatalogRenderPolicy::CORE_COMPATIBLE
        .with_omitted_descriptions(/*omit_descriptions*/ true)
        .with_pathless_host_skills(pathless)
        .with_host_path_compression(/*compress_host_paths*/ true);
    let prepared = PreparedSkillCatalog::new(&catalog, policy);
    let mut rendered = prepared
        .render(
            SkillMetadataBudget::Characters(8_000),
            /*include_skills_usage_instructions*/ false,
        )
        .unwrap();
    rendered.entries = prepared.entries_for_render(
        &rendered, /*grants*/ None, /*repository_environment*/ None,
    );
    CatalogDelta {
        rendered: Some(rendered),
        include_usage: false,
        tracks_grants: true,
        allocation: None,
    }
}

#[test]
fn switching_to_names_explains_reads_once_and_omits_roots_from_updates() {
    let initial = build_initial_catalog("Host", host_delta(&["notes"], /*pathless*/ false));
    let mut remaining = SkillMetadataBudget::Characters(8_000);
    let update = build_catalog_update(
        "Host",
        &host_delta(&["notes"], /*pathless*/ true),
        initial.snapshot,
        &mut remaining,
    );
    assert_eq!(
        update.body,
        Some(format!(
            "\n## Host skills update\n{HOST_READ_INSTRUCTIONS}\n### Added or updated skills:\n- notes\n"
        ))
    );
    let next = build_catalog_update(
        "Host",
        &host_delta(&["notes", "docs"], /*pathless*/ true),
        update.snapshot,
        &mut remaining,
    );
    assert_eq!(
        next.body.as_deref(),
        Some("\n## Host skills update\n### Added or updated skills:\n- docs\n")
    );
    let unchanged = build_catalog_update(
        "Host",
        &host_delta(&["notes", "docs"], /*pathless*/ true),
        next.snapshot,
        &mut remaining,
    );
    assert_eq!(unchanged.body, None);
}

#[test]
fn losing_host_reads_restores_only_previously_shown_paths_at_zero_budget() {
    let initial = build_initial_catalog("Host", host_delta(&["notes"], /*pathless*/ true));
    let mut remaining = SkillMetadataBudget::Characters(0);
    let delta = host_delta(&["notes", "docs"], /*pathless*/ false);
    let update = build_catalog_update("Host", &delta, initial.snapshot, &mut remaining);
    let body = update.body.unwrap();
    assert!(body.contains(COMPACT_HOST_PATHS), "{body}");
    assert!(body.contains("/work/project/.agents/skills"), "{body}");
    assert!(body.contains("- notes [r0]"), "{body}");
    assert!(!body.contains("- docs"), "{body}");
    assert_eq!(remaining, SkillMetadataBudget::Characters(0));
    let unchanged = build_catalog_update("Host", &delta, update.snapshot, &mut remaining);
    assert_eq!(unchanged.body, None);
}

#[test]
fn first_compact_path_in_an_update_explains_the_shorthand_once() {
    let delta = |names: &[&str]| host_delta(names, /*pathless*/ false);
    let initial = build_initial_catalog("Host", delta(&["legacy"]));
    assert!(!initial.body.unwrap().contains(COMPACT_HOST_PATHS));
    let expected = format!(
        "\n## Host skills update\n{COMPACT_HOST_PATHS}\n### Added or updated skills:\n- notes [r0]\n"
    );
    let mut remaining = SkillMetadataBudget::Characters(expected.chars().count());
    let update = build_catalog_update(
        "Host",
        &delta(&["legacy", "notes"]),
        initial.snapshot,
        &mut remaining,
    );
    assert_eq!(update.body, Some(expected));
    assert_eq!(remaining, SkillMetadataBudget::Characters(0));

    let next = build_catalog_update(
        "Host",
        &delta(&["legacy", "notes", "docs"]),
        update.snapshot,
        &mut SkillMetadataBudget::Characters(8_000),
    );
    assert_eq!(
        next.body.as_deref(),
        Some("\n## Host skills update\n### Added or updated skills:\n- docs [r0]\n")
    );
}

#[test]
fn update_spends_budget_only_on_accepted_rows_and_their_new_roots() {
    let mut draft = UpdateDraft {
        message: CatalogMessage::Update {
            heading: "\n## Cloud skills update\n".to_string(),
        },
        skill_lines: Vec::new(),
        root_lines: Vec::new(),
    };
    let skill = |line: &str, alias: &str, root: &str| CatalogSkill {
        snapshot: SkillEntrySnapshot {
            fingerprint: String::new(),
            shown: false,
            grant: None,
        },
        line: line.to_string(),
        host_path_line: None,
        root: Some(AliasRoot {
            name: alias.to_string(),
            value: root.into(),
        }),
    };
    let notes = skill(
        "- release-notes: (cloud package: c0/notes)",
        "c0",
        "skill://writing",
    );
    let docs = skill("- docs: (cloud package: c0/docs)", "c0", "skill://writing");
    let expected = "\n## Cloud skills update\n### Skill roots\nThese mappings replace earlier mappings for the same aliases.\n- `c0` = `skill://writing`\n### Added or updated skills:\n- release-notes: (cloud package: c0/notes)\n- docs: (cloud package: c0/docs)\n";
    let mut remaining = SkillMetadataBudget::Characters(expected.chars().count());
    let mut snapshot = CatalogSnapshot::default();
    let large = skill(&"a".repeat(remaining.limit()), "c1", "skill://design");

    assert!(!draft.try_append_skill(
        &large,
        &mut snapshot,
        &mut remaining,
        /*restored_path*/ None
    ));
    assert!(draft.try_append_skill(
        &notes,
        &mut snapshot,
        &mut remaining,
        /*restored_path*/ None
    ));
    assert!(draft.try_append_skill(
        &docs,
        &mut snapshot,
        &mut remaining,
        /*restored_path*/ None
    ));

    assert_eq!(draft.into_body("Cloud").as_deref(), Some(expected));
    assert_eq!(
        snapshot.roots,
        BTreeMap::from([("c0".into(), "skill://writing".into())])
    );
    assert_eq!(snapshot.usage.characters, expected.chars().count());
    assert_eq!(remaining, SkillMetadataBudget::Characters(0));
}
