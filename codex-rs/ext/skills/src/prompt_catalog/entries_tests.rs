#![cfg(test)]

use super::*;
use crate::SkillsExtensionConfig;
use crate::catalog::SkillAuthority;
use crate::catalog::SkillCatalog;
use crate::catalog::SkillCatalogEntry;
use crate::catalog::SkillPackageId;
use crate::catalog::SkillResourceId;
use crate::step_state::CatalogStatus;
use crate::step_state::SkillStepCatalog;
use codex_extension_api::PluginIdentity;
use codex_utils_plugins::PluginMetadata;
use codex_utils_plugins::PluginPriority;
use pretty_assertions::assert_eq;

pub(super) fn fixture(mask: u32) -> SkillsStepState {
    fixture_for_discovery(mask, /*discovery_v2*/ false)
}

pub(super) fn fixture_for_discovery(mask: u32, discovery_v2: bool) -> SkillsStepState {
    let mut host = SkillCatalog::default();
    let mut cloud = SkillCatalog::default();
    let mut executor = SkillCatalog::default();
    for (bit, kind, label) in [
        (1, SkillSourceKind::Host, "host"),
        (2, SkillSourceKind::Cloud, "cloud"),
        (4, SkillSourceKind::Executor, "executor"),
    ] {
        if mask & bit == 0 {
            continue;
        }
        for (name, plugin) in [
            ("notes:find", true),
            ("notes:private", true),
            ("search", false),
        ] {
            let package = format!("skill://{label}/{name}");
            let mut entry = SkillCatalogEntry::new(
                SkillPackageId(package.clone()),
                SkillAuthority::new(kind.clone(), label),
                name,
                "Search the notes.",
                SkillResourceId::new(format!("{package}/SKILL.md")),
            );
            if plugin {
                entry.plugin_id = Some(
                    if bit == 1 {
                        "notes@local"
                    } else {
                        "notes-remote"
                    }
                    .to_owned(),
                );
                entry.remote_plugin_id = Some("notes-remote".to_owned());
            }
            if name == "notes:private" {
                entry = entry.hidden_from_prompt();
            }
            if bit == 1 {
                entry = entry
                    .with_display_path(format!("/skills/{name}/SKILL.md"))
                    .with_alias_root("/skills");
                host.entries.push(entry);
            } else {
                if bit == 2 {
                    cloud.entries.push(entry);
                } else {
                    executor.entries.push(entry);
                }
            }
        }
    }
    SkillsStepState {
        catalog_layout: Default::default(),
        discovery_v2,
        tools_enabled: mask & 6 != 0,
        host_catalog: Some(host),
        host_reads: None,
        catalog: SkillStepCatalog::new(
            (mask & 2 != 0).then_some(cloud),
            executor,
            discovery_v2,
            Default::default(),
        ),
        cloud_status: CatalogStatus::Enabled,
        config: SkillsExtensionConfig {
            include_instructions: true,
            catalog_layout: Default::default(),
            catalog_deltas_enabled: false,
            omit_descriptions: true,
            max_context_tokens: None,
            bundled_skills_enabled: false,
            cloud_skill_enabled: true,
        },
    }
}

pub(super) fn notes_metadata() -> PluginIndex {
    PluginIndex {
        plugins: [(
            "notes@local".to_owned(),
            PluginMetadata {
                description: Some("Organize notes.".to_owned()),
                remote_id: Some("notes-remote".to_owned()),
                ..Default::default()
            },
        )]
        .into(),
    }
}

#[test]
fn groups_only_visible_skills_by_plugin_across_sources() {
    for (mask, discovery_v2) in (0_u32..8).flat_map(|mask| [(mask, false), (mask, true)]) {
        let entries = catalog_entries(
            &notes_metadata(),
            &fixture_for_discovery(mask, discovery_v2),
            &BTreeMap::new(),
            &CatalogAccess::default(),
        );
        if mask == 0 {
            assert!(entries.is_empty());
            continue;
        }
        assert_eq!(entries.len(), 1 + mask.count_ones() as usize);
        let notes = entries.iter().find(|e| e.name == "notes").unwrap();
        assert_eq!(notes.id, "plugin:notes-remote");
        assert_eq!(notes.children(), ["find"].into());
        assert_eq!(notes.description, "Organize notes.");
        assert_eq!(notes.routes.len(), mask.count_ones() as usize);
        assert_eq!(notes.roots.contains_key("r0"), mask & 1 != 0);
        let alternate = discovery_v2 && mask & 6 == 6;
        assert_eq!(
            notes
                .routes
                .contains_key("executor via skills.installations"),
            alternate
        );
        assert_eq!(
            notes.routes.contains_key("executor"),
            mask & 4 != 0 && !alternate
        );
        assert_eq!(
            entries.iter().filter(|e| e.name == "search").count(),
            mask.count_ones() as usize
        );
    }
}

pub(super) fn prioritized_entries() -> Vec<Entry> {
    let remote = SkillCatalog {
        entries: [
            "zulu@curated",
            "alpha@curated",
            "yankee@openai-bundled",
            "xray@openai-primary-runtime",
            "bravo@curated",
        ]
        .into_iter()
        .map(|id| {
            let (name, _) = id.split_once('@').unwrap();
            SkillCatalogEntry::new(
                SkillPackageId(format!("skill://{name}/work")),
                SkillAuthority::new(SkillSourceKind::Cloud, "cloud"),
                format!("{name}:work"),
                "",
                SkillResourceId::new(format!("skill://{name}/work/SKILL.md")),
            )
            .with_plugin_id(Some(id.to_owned()))
        })
        .collect(),
        ..Default::default()
    };
    let mut step = fixture(/*mask*/ 0);
    step.catalog = SkillStepCatalog::new(
        /*cloud*/ None,
        remote,
        /*discovery_v2*/ false,
        Default::default(),
    );
    let plugins = PluginIndex {
        plugins: [(
            "zulu@curated".into(),
            PluginMetadata {
                priority: PluginPriority::MarketplaceDefault,
                ..Default::default()
            },
        )]
        .into(),
    };
    catalog_entries(&plugins, &step, &BTreeMap::new(), &CatalogAccess::default())
}

#[test]
fn defaults_precede_alphabetically_earlier_user_plugins() {
    let entries = prioritized_entries();
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        ["xray", "yankee", "zulu", "alpha", "bravo"]
    );
}

#[test]
fn private_siblings_do_not_change_published_paths_or_aliases() {
    let mut step = fixture(/*mask*/ 1);
    let root = "/home/plugins/cache/market/notes/1.0/skills";
    let skill = step.host_catalog.as_ref().unwrap().entries[0]
        .clone()
        .with_alias_root(root)
        .with_display_path(format!("{root}/find/SKILL.md"));
    let mut sibling = skill
        .clone()
        .with_display_path(format!("{root}/private/SKILL.md"));
    sibling.name = "notes:private".into();
    sibling.prompt_visible = false;
    step.host_catalog.as_mut().unwrap().entries = vec![skill];
    let project = |step: &SkillsStepState, roots: &BTreeMap<String, String>| {
        catalog_entries(&notes_metadata(), step, roots, &CatalogAccess::default()).remove(0)
    };
    let first = project(&step, &BTreeMap::new());
    assert_eq!(
        first.routes.keys().map(String::as_str).collect::<Vec<_>>(),
        ["r0/notes/1.0/skills/find/SKILL.md"]
    );
    step.host_catalog.as_mut().unwrap().entries.push(sibling);
    let second = project(&step, &first.roots);
    assert_eq!(second.routes, first.routes);
    assert_eq!(second.roots, first.roots);
}

#[test]
fn share_a_directory_only_when_every_sibling_is_visible() {
    let mut step = fixture(/*mask*/ 1);
    let host = step.host_catalog.as_mut().unwrap();
    host.entries.truncate(2);
    host.entries[1].prompt_visible = true;
    let routes = |step: &SkillsStepState| {
        catalog_entries(
            &notes_metadata(),
            step,
            &BTreeMap::new(),
            &CatalogAccess::default(),
        )
        .remove(0)
        .routes
        .into_keys()
        .collect::<BTreeSet<_>>()
    };
    assert_eq!(routes(&step), ["r0".to_string()].into());
    step.host_catalog.as_mut().unwrap().entries[0].has_filtered_siblings = true;
    assert_eq!(
        routes(&step),
        [
            "r0/notes:find/SKILL.md".to_string(),
            "r0/notes:private/SKILL.md".to_string(),
        ]
        .into()
    );
    step.host_catalog.as_mut().unwrap().entries[0].has_filtered_siblings = false;
    step.host_catalog.as_mut().unwrap().entries[1].enabled = false;
    assert_eq!(routes(&step), ["r0/notes:find/SKILL.md".to_string()].into());
}

#[test]
fn visible_catalog_keeps_distinct_children_and_their_locations_before_rendering() {
    for discovery_v2 in [false, true] {
        let step = fixture_for_discovery(/*mask*/ 7, discovery_v2);
        let index = notes_metadata();
        let catalog = VisibleSkillCatalog::new(
            &index,
            step.catalog
                .merged
                .entries
                .iter()
                .chain(&step.host_catalog.as_ref().unwrap().entries),
        );
        assert_eq!(catalog.plugins.len(), 1);
        let plugin = &catalog.plugins[0];
        assert_eq!(
            plugin.identity,
            PluginIdentity::Remote {
                remote_plugin_id: "notes-remote".into()
            }
        );
        assert_eq!(plugin.name, "notes");
        assert_eq!(plugin.description, Some("Organize notes."));
        assert!(!plugin.installed_by_default);
        assert_eq!(plugin.skills.len(), 1);
        let locations = &plugin.skills["find"];
        assert_eq!(locations.len(), if discovery_v2 { 2 } else { 3 });
        assert_eq!(locations[0].sources.len(), usize::from(discovery_v2));
        assert_eq!(
            catalog
                .standalone_skills
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            ["search"; 3]
        );
    }
}

#[test]
fn conflicting_installations_do_not_claim_an_unidentified_local_plugin() {
    let step = fixture(/*mask*/ 1);
    let host = &step.host_catalog.as_ref().unwrap().entries;
    let local = host[0]
        .clone()
        .with_remote_plugin_id(/*remote_plugin_id*/ None);
    let other = host[0]
        .clone()
        .with_remote_plugin_id(Some("other-remote".into()));
    let index = notes_metadata();
    let catalog = VisibleSkillCatalog::new(
        &index,
        [&local, &other, &host[0], &host[2], &host[2]].into_iter(),
    );
    assert_eq!(catalog.standalone_skills.len(), 1);
    assert_eq!(catalog.plugins.len(), 3);
    let unknown = catalog
        .plugins
        .iter()
        .find(|plugin| matches!(plugin.identity, PluginIdentity::Local { .. }))
        .unwrap();
    assert_eq!(unknown.description, None);
    assert_eq!(unknown.skills["find"].len(), 1);
}

#[test]
fn colliding_skill_names_keep_their_own_authorized_locations() {
    let mut step = fixture(/*mask*/ 1);
    let host = step.host_catalog.as_mut().unwrap();
    host.entries.truncate(2);
    host.entries.push(host.entries[1].clone());
    for (entry, namespace) in host.entries.iter_mut().zip(["demo", "team"]) {
        entry.name = format!("{namespace}:deploy");
        entry.prompt_visible = true;
        *entry = entry
            .clone()
            .with_display_path(format!("/skills/{namespace}/SKILL.md"));
    }
    let entry = catalog_entries(
        &notes_metadata(),
        &step,
        &BTreeMap::new(),
        &CatalogAccess::default(),
    )
    .remove(0);
    assert_eq!(
        entry.routes["r0/demo/SKILL.md"],
        ["demo:deploy".to_string()].into()
    );
    assert_eq!(
        entry.routes["r0/team/SKILL.md"],
        ["team:deploy".to_string()].into()
    );
}
