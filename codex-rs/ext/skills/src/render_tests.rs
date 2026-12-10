use super::*;
use crate::HostSkillsSnapshot;
use crate::catalog::SkillAuthority;
use crate::catalog::SkillPackageId;
use crate::catalog::SkillResourceId;
use crate::provider::HostSkillProvider;
use crate::provider::SkillListQuery;
use crate::provider::SkillProvider;
use codex_exec_server::FileSystemEnvironmentAccessor;
use codex_exec_server::LOCAL_FS;
use codex_extension_api::ContextualUserFragment;
use codex_protocol::protocol::SkillScope;
use codex_protocol_test_support::ContentItemTestExt;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
use tokio::sync::Semaphore;

use crate::catalog_prompt::render_available_skills_body;
use crate::loader::HostSkillRoot;
use crate::loader::load_and_merge_host_skill_roots;

fn render_combined_available_skills(
    executor_catalog: &SkillCatalog,
    cloud_catalog: &SkillCatalog,
    host_catalog: &SkillCatalog,
    budget: SkillMetadataBudget,
    include_skills_usage_instructions: bool,
) -> RenderedSkillCatalogs {
    render_prepared_skill_catalogs(
        &PreparedSkillCatalog::new(
            executor_catalog,
            SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE,
        ),
        &PreparedSkillCatalog::new(
            cloud_catalog,
            SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE,
        ),
        &PreparedSkillCatalog::new(host_catalog, SkillCatalogRenderPolicy::CORE_COMPATIBLE),
        budget,
        include_skills_usage_instructions,
    )
}

#[test]
fn edits_beyond_the_catalog_description_cap_keep_the_same_fingerprint() {
    let prefix = "a".repeat(MAX_CATALOG_SKILL_DESCRIPTION_CHARS);
    let fingerprint = |suffix| {
        let catalog = SkillCatalog {
            entries: vec![entry(
                "release-notes",
                &format!("{prefix}{suffix}"),
                /*short_description*/ None,
            )],
            ..SkillCatalog::default()
        };
        let prepared =
            PreparedSkillCatalog::new(&catalog, SkillCatalogRenderPolicy::CORE_COMPATIBLE);
        let rendered = prepared
            .render(
                SkillMetadataBudget::Characters(8_000),
                /*include_skills_usage_instructions*/ false,
            )
            .unwrap();
        prepared
            .entries_for_render(
                &rendered, /*grants*/ None, /*repository_environment*/ None,
            )
            .into_values()
            .next()
            .unwrap()
            .snapshot
            .fingerprint
    };
    assert_eq!(fingerprint("draft"), fingerprint("published"));
}

#[test]
fn skill_prompt_contents_are_bounded_at_utf8_boundaries() {
    let contents = format!("{}é", "a".repeat(MAX_SKILL_PROMPT_BYTES - 1));

    let (bounded, truncated) = truncate_main_prompt_contents(&contents);

    assert_eq!(bounded.len(), MAX_SKILL_PROMPT_BYTES - 1);
    assert_eq!(truncated, true);
}

#[test]
fn prebudget_dedup_can_choose_full_locators_over_preserved_aliases() {
    let hidden_root = format!("skill://executor/{}", "long-package-root/".repeat(40));
    let mut hidden = entry(
        "demo:hidden",
        "Hidden duplicate.",
        /*short_description*/ None,
    )
    .with_alias_root(hidden_root.clone());
    hidden.authority.kind = SkillSourceKind::Executor;
    hidden.id = SkillPackageId(format!("{hidden_root}/hidden"));
    let mut visible = entry(
        "other:visible",
        "Keep this description.",
        /*short_description*/ None,
    )
    .with_alias_root("skill://short");
    visible.authority.kind = SkillSourceKind::Executor;
    visible.id = SkillPackageId("skill://short/visible".to_string());
    let executor = SkillCatalog {
        is_partial: false,
        entries: vec![hidden.clone(), visible],
        warnings: Vec::new(),
    };
    hidden.authority.kind = SkillSourceKind::Cloud;
    let cloud = SkillCatalog {
        is_partial: false,
        entries: vec![hidden],
        warnings: Vec::new(),
    };
    let mut prepared =
        PreparedSkillCatalog::new(&executor, SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE);
    prepared.prefer_cloud_skills(&cloud);
    let rendered = prepared
        .render(
            SkillMetadataBudget::Characters(300),
            /*include_skills_usage_instructions*/ false,
        )
        .expect("remaining executor skill should render");
    assert!(rendered.skill_root_lines.is_empty());
    assert_eq!(
        rendered.skill_lines,
        vec![
            "- other:visible: Keep this description. (executor package: skill://short/visible)"
                .to_string(),
        ]
    );
    assert_eq!(
        rendered.report,
        SkillRenderReport {
            total_count: 1,
            included_count: 1,
            ..Default::default()
        }
    );
}

fn entry(name: &str, description: &str, short_description: Option<&str>) -> SkillCatalogEntry {
    entry_with_path(
        name,
        description,
        short_description,
        &format!("/skills/{name}/SKILL.md"),
    )
}

fn entry_with_path(
    name: &str,
    description: &str,
    short_description: Option<&str>,
    path: &str,
) -> SkillCatalogEntry {
    SkillCatalogEntry::new(
        SkillPackageId(path.to_string()),
        SkillAuthority::new(SkillSourceKind::Host, "host"),
        name,
        description,
        SkillResourceId::new(path),
    )
    .with_short_description(short_description.map(str::to_string))
}

#[test]
fn ordering_follows_render_policy() {
    let catalog = SkillCatalog {
        is_partial: false,
        entries: [
            ("repo-zeta", SkillScope::Repo, "/skills/repo-zeta/SKILL.md"),
            (
                "user-alpha",
                SkillScope::User,
                "/skills/user-alpha/SKILL.md",
            ),
            (
                "system-zeta",
                SkillScope::System,
                "/skills/system-zeta/SKILL.md",
            ),
            (
                "admin-alpha",
                SkillScope::Admin,
                "/skills/admin-alpha/SKILL.md",
            ),
            (
                "repo-alpha",
                SkillScope::Repo,
                "/skills/repo-alpha-z/SKILL.md",
            ),
            (
                "repo-alpha",
                SkillScope::Repo,
                "/skills/repo-alpha-a/SKILL.md",
            ),
        ]
        .into_iter()
        .map(|(name, scope, path)| {
            entry_with_path(name, "Description.", /*short_description*/ None, path)
                .with_prompt_scope(scope)
        })
        .collect(),
        warnings: Vec::new(),
    };

    let render = |policy| {
        available_skills_fragment(
            &catalog,
            /*include_skills_usage_instructions*/ false,
            policy,
            SkillMetadataBudget::Characters(usize::MAX),
        )
        .expect("catalog should render")
        .body()
        .expect_text()
    };

    assert_eq!(
        render(SkillCatalogRenderPolicy::CORE_COMPATIBLE),
        render_available_skills_body(
            SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE.prompt(SkillPromptKind::Unaliased),
            &[],
            &[
                "- system-zeta: Description. (file: /skills/system-zeta/SKILL.md)".to_string(),
                "- admin-alpha: Description. (file: /skills/admin-alpha/SKILL.md)".to_string(),
                "- repo-alpha: Description. (file: /skills/repo-alpha-a/SKILL.md)".to_string(),
                "- repo-alpha: Description. (file: /skills/repo-alpha-z/SKILL.md)".to_string(),
                "- repo-zeta: Description. (file: /skills/repo-zeta/SKILL.md)".to_string(),
                "- user-alpha: Description. (file: /skills/user-alpha/SKILL.md)".to_string(),
            ],
        )
    );
    assert_eq!(
        render(SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE),
        render_available_skills_body(
            SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE.prompt(SkillPromptKind::Unaliased),
            &[],
            &[
                "- repo-zeta: Description. (file: /skills/repo-zeta/SKILL.md)".to_string(),
                "- user-alpha: Description. (file: /skills/user-alpha/SKILL.md)".to_string(),
                "- system-zeta: Description. (file: /skills/system-zeta/SKILL.md)".to_string(),
                "- admin-alpha: Description. (file: /skills/admin-alpha/SKILL.md)".to_string(),
                "- repo-alpha: Description. (file: /skills/repo-alpha-z/SKILL.md)".to_string(),
                "- repo-alpha: Description. (file: /skills/repo-alpha-a/SKILL.md)".to_string(),
            ],
        )
    );
}

#[test]
fn description_selection_follows_render_policy() {
    let catalog = SkillCatalog {
        is_partial: false,
        entries: vec![
            entry("shortened", "full description", Some("short description")),
            entry(
                "fallback",
                "fallback description",
                /*short_description*/ None,
            ),
        ],
        warnings: Vec::new(),
    };

    let core = available_skills_fragment(
        &catalog,
        /*include_skills_usage_instructions*/ false,
        SkillCatalogRenderPolicy::CORE_COMPATIBLE,
        SkillMetadataBudget::Characters(8_000),
    )
    .expect("catalog should render");
    let extension = available_skills_fragment(
        &catalog,
        /*include_skills_usage_instructions*/ false,
        SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE,
        SkillMetadataBudget::Characters(8_000),
    )
    .expect("catalog should render");

    assert_eq!(
        core.body().expect_text(),
        render_available_skills_body(
            SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE.prompt(SkillPromptKind::Unaliased),
            &[],
            &[
                "- fallback: fallback description (file: /skills/fallback/SKILL.md)".to_string(),
                "- shortened: full description (file: /skills/shortened/SKILL.md)".to_string(),
            ],
        )
    );
    assert_eq!(
        extension.body().expect_text(),
        render_available_skills_body(
            SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE.prompt(SkillPromptKind::Unaliased),
            &[],
            &[
                "- shortened: short description (file: /skills/shortened/SKILL.md)".to_string(),
                "- fallback: fallback description (file: /skills/fallback/SKILL.md)".to_string(),
            ],
        )
    );
}

#[test]
fn catalog_budget_uses_context_percentage_or_character_fallback() {
    assert_eq!(
        skill_metadata_budget(Some(100_000), /*max_context_tokens*/ None),
        SkillMetadataBudget::Tokens(2_000)
    );
    assert_eq!(
        skill_metadata_budget(Some(400_000), /*max_context_tokens*/ None),
        SkillMetadataBudget::Tokens(8_000)
    );
    assert_eq!(
        skill_metadata_budget(
            /*context_window*/ None, /*max_context_tokens*/ None
        ),
        SkillMetadataBudget::Characters(8_000)
    );
    assert_eq!(
        skill_metadata_budget(Some(100_000), NonZeroUsize::new(5_000)),
        SkillMetadataBudget::Tokens(5_000)
    );
    assert_eq!(
        skill_metadata_budget(/*context_window*/ None, NonZeroUsize::new(50_000)),
        SkillMetadataBudget::Tokens(10_000)
    );
}

#[test]
fn host_only_prompts_preserve_existing_behavior_with_and_without_aliases() {
    let root = "/Users/test/.codex/plugins/cache/openai-curated/host-plugin/1.0.0/skills-with-a-long-shared-root";
    let unaliased_catalog = SkillCatalog {
        is_partial: false,
        entries: [
            ("alpha", "Alpha skill."),
            ("beta", "Beta skill."),
            ("gamma", "Gamma skill."),
        ]
        .into_iter()
        .map(|(name, description)| {
            entry(name, description, /*short_description*/ None)
                .with_display_path(format!("{root}/{name}/SKILL.md"))
        })
        .collect(),
        warnings: Vec::new(),
    };
    let catalog = SkillCatalog {
        is_partial: false,
        entries: [
            ("alpha", "Alpha skill."),
            ("beta", "Beta skill."),
            ("gamma", "Gamma skill."),
        ]
        .into_iter()
        .map(|(name, description)| {
            entry(name, description, /*short_description*/ None)
                .with_display_path(format!("{root}/{name}/SKILL.md"))
                .with_alias_root(root)
        })
        .collect(),
        warnings: Vec::new(),
    };

    let unaliased = available_skills_fragment(
        &unaliased_catalog,
        /*include_skills_usage_instructions*/ true,
        SkillCatalogRenderPolicy::CORE_COMPATIBLE,
        SkillMetadataBudget::Characters(usize::MAX),
    )
    .expect("unaliased host catalog should render");
    insta::assert_snapshot!(unaliased.body().expect_text(), @r###"

    ## Skills
    A skill is a set of instructions provided through a `SKILL.md` source. Below is the list of skills that can be used. Each entry includes a name, description, and source locator. `file` locators are on the host filesystem, `executor package` locators are owned by their execution environment, `cloud package` locators are opaque package identifiers, and `custom resource` locators use their provider's access mechanism.
    ### Available skills
    - alpha: Alpha skill. (file: /Users/test/.codex/plugins/cache/openai-curated/host-plugin/1.0.0/skills-with-a-long-shared-root/alpha/SKILL.md)
    - beta: Beta skill. (file: /Users/test/.codex/plugins/cache/openai-curated/host-plugin/1.0.0/skills-with-a-long-shared-root/beta/SKILL.md)
    - gamma: Gamma skill. (file: /Users/test/.codex/plugins/cache/openai-curated/host-plugin/1.0.0/skills-with-a-long-shared-root/gamma/SKILL.md)
    ### How to use skills
    - Discovery: The list above is the skills available in this session (name + description + source locator). `file` entries live on the host filesystem, `executor package` and `cloud package` entries are accessed directly through `skills.read`, and `custom resource` entries use their provider's access mechanism.
    - Trigger rules: If the user names a skill (with `$SkillName` or plain text) OR the task clearly matches a skill's description shown above, you must use that skill for that turn. Multiple mentions mean use them all. Do not carry skills across turns unless re-mentioned.
    - Missing/blocked: If a named skill isn't in the list or its source can't be read, say so briefly and continue with the best fallback.
    - How to use a skill (progressive disclosure):
      1) After deciding to use a skill, the main agent must read its `SKILL.md` completely before taking task actions. For a `file` entry, open the listed path. For an `executor package` or `cloud package`, pass the listed locator directly to `skills.read` as `package`; root aliases are resolved automatically. Omit `resource` to read `SKILL.md` directly without calling `skills.list`. If a read is paginated, follow `next_cursor` until EOF.
      2) When `SKILL.md` references another resource, use the same access mechanism. For executor and cloud skills, pass the complete package-contained resource identifier with the same package to `skills.read`; do not treat `skill://` identifiers as filesystem paths.
      3) If `SKILL.md` points to extra folders such as `references/`, use its routing instructions to identify the resources required for the task. The main agent must read each required instruction or reference file itself before acting on it. Do not delegate reading, summarizing, or interpreting skill instructions to a subagent. Subagents may still perform task work when the selected skill allows it.
      4) For filesystem-backed skills, prefer running or patching provided scripts instead of retyping large code blocks. For executor and cloud skills, use `skills.read` and the available tools; do not invent a local path.
      5) Reuse provided assets or templates through the same source access mechanism instead of recreating them.
    - Coordination and sequencing:
      - If multiple skills apply, choose the minimal set that covers the request and state the order you'll use them.
      - Announce which skill(s) you're using and why (one short line). If you skip an obvious skill, say why.
    - Context hygiene:
      - Progressive disclosure applies to selecting relevant files, not partially reading a selected instruction file. Do not load unrelated references, scripts, or assets.
      - Avoid deep reference-chasing: prefer opening only files directly linked from `SKILL.md` unless you're blocked.
      - When variants exist (frameworks, providers, domains), pick only the relevant reference file(s) and note that choice.
    - Safety and fallback: If a skill can't be applied cleanly (missing files, unclear instructions), state the issue, pick the next-best approach, and continue.
    "###);

    let aliased = available_skills_fragment(
        &catalog,
        /*include_skills_usage_instructions*/ true,
        SkillCatalogRenderPolicy::CORE_COMPATIBLE,
        SkillMetadataBudget::Characters(200),
    )
    .expect("aliased host catalog should render");
    insta::assert_snapshot!(aliased.body().expect_text(), @r###"

    ## Skills
    A skill is a set of local instructions to follow that is stored in a `SKILL.md` file. Below is the list of skills that can be used. Each entry includes a name, description, and a short path that can be expanded into an absolute path using the skill roots table.
    ### Skill roots
    - `r0` = `/Users/test/.codex/plugins/cache/openai-curated/host-plugin/1.0.0/skills-with-a-long-shared-root`
    ### Available skills
    - alpha: Alpha skill. (file: r0/alpha/SKILL.md)
    - beta: Beta skill. (file: r0/beta/SKILL.md)
    - gamma: Gamma skill. (file: r0/gamma/SKILL.md)
    ### How to use skills
    - Discovery: The list above is the skills available in this session (name + description + short path). Skill bodies live on disk at the listed paths after expanding the matching alias from `### Skill roots`.
    - Trigger rules: If the user names a skill (with `$SkillName` or plain text) OR the task clearly matches a skill's description shown above, you must use that skill for that turn. Multiple mentions mean use them all. Do not carry skills across turns unless re-mentioned.
    - Missing/blocked: If a named skill isn't in the list or the path can't be read, say so briefly and continue with the best fallback.
    - How to use a skill (progressive disclosure):
      1) After deciding to use a skill, the main agent must expand the listed short `path` with the matching alias from `### Skill roots`, then open and read its `SKILL.md` completely before taking task actions. If a read is truncated or paginated, continue until EOF.
      2) When `SKILL.md` references relative paths (e.g., `scripts/foo.py`), resolve them relative to the directory containing that expanded `SKILL.md` first, and only consider other paths if needed.
      3) If `SKILL.md` points to extra folders such as `references/`, use its routing instructions to identify the files required for the task. The main agent must read each required instruction or reference file itself before acting on it. Do not delegate reading, summarizing, or interpreting skill instructions to a subagent. Subagents may still perform task work when the selected skill allows it.
      4) If `scripts/` exist, prefer running or patching them instead of retyping large code blocks.
      5) If `assets/` or templates exist, reuse them instead of recreating from scratch.
    - Coordination and sequencing:
      - If multiple skills apply, choose the minimal set that covers the request and state the order you'll use them.
      - Announce which skill(s) you're using and why (one short line). If you skip an obvious skill, say why.
    - Context hygiene:
      - Progressive disclosure applies to selecting relevant files, not partially reading a selected instruction file. Do not load unrelated references, scripts, or assets.
      - Avoid deep reference-chasing: prefer opening only files directly linked from `SKILL.md` unless you're blocked.
      - When variants exist (frameworks, providers, domains), pick only the relevant reference file(s) and note that choice.
    - Safety and fallback: If a skill can't be applied cleanly (missing files, unclear instructions), state the issue, pick the next-best approach, and continue.
    "###);

    for (catalog, compress) in [
        (&unaliased_catalog, false),
        (&catalog, false),
        (&catalog, true),
    ] {
        for omit in [false, true] {
            let policy = SkillCatalogRenderPolicy::CORE_COMPATIBLE
                .with_host_path_compression(compress)
                .with_omitted_descriptions(omit);
            let render = |policy| {
                PreparedSkillCatalog::new(catalog, policy)
                    .render(
                        SkillMetadataBudget::Characters(8_000),
                        /*include_skills_usage_instructions*/ true,
                    )
                    .unwrap()
            };
            let paths = render(policy);
            let names = render(policy.with_pathless_host_skills(/*pathless_host_skills*/ true));
            assert_eq!(names.prompt.kind, paths.prompt.kind);
            assert!(names.skill_root_lines.is_empty());
            let body = names
                .into_fragment(/*include_skills_usage_instructions*/ true)
                .unwrap()
                .body()
                .expect_text();
            assert!(body.contains("skills.read"));
            assert!(body.contains("until EOF"));
            assert!(!body.contains("### Skill roots"));
            assert!(!body.contains("(file:"));
            assert!(!body.contains("the listed path"));
            assert_eq!(body.contains("Alpha skill."), !omit);
        }
    }
}

#[test]
fn a_single_standalone_skill_saves_space_including_its_root_table() {
    let catalog = SkillCatalog {
        entries: vec![
            entry(
                "outline",
                "Draft an outline.",
                /*short_description*/ None,
            )
            .with_alias_root("/skills"),
        ],
        ..SkillCatalog::default()
    };
    let render = |policy| {
        available_skills_fragment(
            &catalog,
            /*include_skills_usage_instructions*/ false,
            policy,
            SkillMetadataBudget::Characters(8_000),
        )
        .expect("standalone catalog")
        .body()
        .expect_text()
    };
    let policy = SkillCatalogRenderPolicy::CORE_COMPATIBLE;
    let original = render(policy);
    let compact = render(policy.with_host_path_compression(/*compress_host_paths*/ true));
    assert!(compact.contains("- `r0` = `/skills`"));
    assert!(compact.contains("- outline [r0]: Draft an outline."));
    assert!(compact.len() < original.len());
}

#[test]
fn compact_paths_use_the_exact_host_folder_and_preserve_distinct_roots() {
    let user = "/Users/test/.codex/skills";
    let repo = "/work/project/.agents/skills";
    let catalog = SkillCatalog {
        entries: [
            (user, "review", "review"),
            (repo, "review", "review"),
            (user, "drive:sheets", "sheets"),
            (user, "docs:db:migrate", "migrate"),
            (user, ":orphan", "orphan"),
            (user, "check", "nested/check"),
            (user, "docs:guide", "Guide"),
            (user, "summary", "summarize"),
        ]
        .into_iter()
        .map(|(root, name, folder)| {
            entry_with_path(
                name,
                "Instructions",
                /*short_description*/ None,
                &format!("{root}/{folder}/SKILL.md"),
            )
            .with_alias_root(root)
        })
        .collect(),
        ..SkillCatalog::default()
    };
    let policy = SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE
        .with_host_path_compression(/*compress_host_paths*/ true);
    let rendered = render_available_skills(
        &catalog,
        policy,
        SkillMetadataBudget::Characters(8_000),
        /*include_skills_usage_instructions*/ false,
        /*alias_plan*/ None,
    )
    .unwrap();
    assert_eq!(
        rendered.skill_root_lines,
        [format!("- `r0` = `{user}`"), format!("- `r1` = `{repo}`"),]
    );
    assert_eq!(
        rendered.skill_lines,
        [
            "- review [r0]: Instructions",
            "- review [r1]: Instructions",
            "- drive:sheets [r0]: Instructions",
            "- docs:db:migrate: Instructions (file: r0/migrate/SKILL.md)",
            "- :orphan: Instructions (file: r0/orphan/SKILL.md)",
            "- check: Instructions (file: r0/nested/check/SKILL.md)",
            "- docs:guide: Instructions (file: r0/Guide/SKILL.md)",
            "- summary: Instructions (file: r0/summarize/SKILL.md)",
        ]
    );
}

#[test]
fn compact_intro_keeps_mixed_host_skills_within_the_catalog_budget() {
    let root = format!("/{}", "long-skills-root/".repeat(8).trim_end_matches('/'));
    let catalog = SkillCatalog {
        entries: [
            ("notes:release-notes", "release-notes/SKILL.md"),
            ("review", "review/SKILL.md"),
            ("test", "test/SKILL.md"),
            ("renamed", "original/SKILL.md"),
            ("nested", "extras/nested/SKILL.md"),
            ("readme", "readme/INSTRUCTIONS.md"),
        ]
        .into_iter()
        .map(|(name, relative_path)| {
            entry_with_path(
                name,
                "Description.",
                /*short_description*/ None,
                &format!("{root}/{relative_path}"),
            )
            .with_alias_root(root.clone())
        })
        .collect(),
        ..SkillCatalog::default()
    };
    let budget = SkillMetadataBudget::Tokens(90);
    let rendered = render_available_skills(
        &catalog,
        SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE
            .with_host_path_compression(/*compress_host_paths*/ true)
            .with_omitted_descriptions(/*omit_descriptions*/ true),
        budget,
        /*include_skills_usage_instructions*/ false,
        /*alias_plan*/ None,
    )
    .expect("bounded host catalog");
    assert_eq!(
        rendered.skill_lines,
        [
            "- notes:release-notes [r0]",
            "- review [r0]",
            "- test [r0]",
            "- renamed: (file: r0/original/SKILL.md)",
            "- nested: (file: r0/extras/nested/SKILL.md)",
            "- readme: (file: r0/readme/INSTRUCTIONS.md)",
        ]
    );
    assert!(
        rendered.metadata_cost(budget, /*include_skills_usage_instructions*/ false)
            <= budget.limit()
    );
}

#[test]
fn compact_description_budget_includes_the_separator() {
    // The first character fills the last estimated token exactly. Counting only
    // one byte for ": " would let the following ASCII character spill over.
    let skill = entry("test", "éab", /*short_description*/ None);
    let policy = SkillCatalogRenderPolicy::CORE_COMPATIBLE
        .with_host_path_compression(/*compress_host_paths*/ true);
    for budget in [
        SkillMetadataBudget::Characters(0),
        SkillMetadataBudget::Tokens(0),
    ] {
        let line = SkillLine::with_locator(&skill, policy, "r0/test/SKILL.md".to_string());
        let limit = metadata_line_cost(budget, "- test [r0]: é");
        let rendered = render_skill_lines(vec![line], budget.with_limit(limit));
        assert_eq!(rendered.lines, ["- test [r0]: é"]);
    }
}

#[test]
fn path_aliases_are_used_without_budget_pressure_when_they_reduce_prompt_size() {
    let root = "/Users/test/.codex/plugins/cache/openai-curated/example/hash/skills";
    let catalog = SkillCatalog {
        is_partial: false,
        entries: vec![
            entry("alpha", "Alpha skill.", /*short_description*/ None)
                .with_display_path(format!("{root}/alpha/SKILL.md"))
                .with_alias_root(root),
            entry("beta", "Beta skill.", /*short_description*/ None)
                .with_display_path(format!("{root}/beta/SKILL.md"))
                .with_alias_root(root),
        ],
        warnings: Vec::new(),
    };

    let fragment = available_skills_fragment(
        &catalog,
        /*include_skills_usage_instructions*/ false,
        SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE,
        SkillMetadataBudget::Characters(usize::MAX),
    )
    .expect("catalog should render");

    assert!(fragment.body().expect_text().contains("### Skill roots"));
    assert!(
        fragment
            .body()
            .expect_text()
            .contains("(file: r0/alpha/SKILL.md)")
    );
}

#[test]
fn path_aliases_retain_every_skill_under_budget_pressure() {
    let root = "/Users/test/.codex/plugins/cache/openai-curated/example/hash1234567890/skills-with-a-very-long-shared-prefix";
    let entries = (0..12)
        .map(|index| {
            let name = format!("shared-root-skill-{index}");
            entry(&name, "Description.", /*short_description*/ None)
                .with_display_path(format!("{root}/skill-{index}/SKILL.md"))
                .with_alias_root(root)
        })
        .collect::<Vec<_>>();
    let catalog = SkillCatalog {
        is_partial: false,
        entries,
        warnings: Vec::new(),
    };
    let visible_entries = catalog.entries.iter().collect::<Vec<_>>();
    let plan = build_alias_plan(&visible_entries).expect("alias plan should build");
    let table_cost = aliased_metadata_overhead_cost(
        SkillMetadataBudget::Characters(usize::MAX),
        SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE.prompt(SkillPromptKind::HostAliases),
        &plan.root_lines(),
        /*include_skills_usage_instructions*/ true,
    );
    let alias_minimum = visible_entries.iter().fold(table_cost, |cost, entry| {
        cost.saturating_add(
            SkillLine::with_locator(
                entry,
                SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE,
                render_skill_locator_with_aliases(entry, &plan, &mut HashSet::new()),
            )
            .minimum_cost(SkillMetadataBudget::Characters(usize::MAX)),
        )
    });
    let absolute_minimum = visible_entries.iter().fold(0usize, |cost, entry| {
        cost.saturating_add(
            SkillLine::new(entry, SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE)
                .minimum_cost(SkillMetadataBudget::Characters(usize::MAX)),
        )
    });
    assert!(alias_minimum < absolute_minimum);

    let fragment = available_skills_fragment(
        &catalog,
        /*include_skills_usage_instructions*/ true,
        SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE,
        SkillMetadataBudget::Characters(alias_minimum),
    )
    .expect("catalog should render");
    let body = fragment.body().expect_text();

    assert!(body.contains(&format!("- `r0` = `{root}`")));
    assert!(body.contains("(file: r0/skill-0/SKILL.md)"));
    assert!(body.contains("(file: r0/skill-11/SKILL.md)"));
    assert!(body.contains("Skill bodies live on disk at the listed paths after expanding"));
    assert!(!body.contains("additional skills omitted"));

    // With descriptions omitted, alias overhead is 30 tokens and each row is 8.
    // Charging the description-bearing intro rounds overhead up to 31 and drops both rows.
    let root = format!("/{}", "a".repeat(250));
    let catalog = SkillCatalog {
        entries: ["one", "two"]
            .into_iter()
            .map(|name| {
                entry_with_path(
                    name,
                    "Full description.",
                    Some("Short description."),
                    &format!("{root}/{name}/SKILL.md"),
                )
                .with_alias_root(root.clone())
            })
            .collect(),
        ..SkillCatalog::default()
    };
    let budget = SkillMetadataBudget::Tokens(46);
    let rendered = render_available_skills(
        &catalog,
        SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE
            .with_omitted_descriptions(/*omit_descriptions*/ true),
        budget,
        /*include_skills_usage_instructions*/ true,
        /*alias_plan*/ None,
    )
    .expect("both skills should fit using aliases");
    assert_eq!(
        (
            rendered.metadata_cost(budget, /*include_skills_usage_instructions*/ true),
            rendered.skill_lines,
            rendered.report
        ),
        (
            46,
            vec![
                "- one: (file: r0/one/SKILL.md)".to_string(),
                "- two: (file: r0/two/SKILL.md)".to_string(),
            ],
            SkillRenderReport {
                total_count: 2,
                included_count: 2,
                ..SkillRenderReport::default()
            }
        )
    );
}

#[test]
fn executor_aliases_preserve_literal_backslashes_in_package_ids() {
    let root = r"skill://executor/workspace/foo\bar/skills";
    let package = format!("{root}/demo");
    let entry = SkillCatalogEntry::new(
        SkillPackageId(package.clone()),
        SkillAuthority::new(SkillSourceKind::Executor, "env-1"),
        "demo",
        "Description.",
        SkillResourceId::new(format!("{package}/SKILL.md")),
    )
    .with_alias_root(root);
    let plan = build_alias_plan(&[&entry]).expect("alias plan should build");

    assert_eq!(
        render_skill_locator_with_aliases(&entry, &plan, &mut HashSet::new()),
        "e0/demo"
    );
}

#[tokio::test]
async fn host_alias_roots_follow_core_discovery_order() -> Result<(), Box<dyn std::error::Error>> {
    let access = FileSystemEnvironmentAccessor::unrestricted(&LOCAL_FS);
    let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let parent = std::env::temp_dir().join(format!(
        "codex-skills-extension-alias-order-{}-{unique}",
        std::process::id()
    ));
    let user_root_path = parent.join("user-root");
    let system_root_path = parent.join("system-root");
    for (root, name) in [
        (&user_root_path, "user-skill"),
        (&user_root_path, "another-user-skill"),
        (&system_root_path, "system-skill"),
        (&system_root_path, "another-system-skill"),
    ] {
        let skill_dir = root.join(name);
        std::fs::create_dir_all(&skill_dir)?;
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {name}\n---\n"),
        )?;
    }
    let user_root = AbsolutePathBuf::try_from(std::fs::canonicalize(&user_root_path)?)?;
    let system_root = AbsolutePathBuf::try_from(std::fs::canonicalize(&system_root_path)?)?;
    let outcome = load_and_merge_host_skill_roots(
        vec![
            HostSkillRoot::host(user_root.clone(), SkillScope::User, &access),
            HostSkillRoot::host(system_root.clone(), SkillScope::System, &access),
        ],
        &Semaphore::new(/*permits*/ 2),
        /*restriction_product*/ None,
        /*plugin_skill_snapshots*/ None,
    )
    .await;
    let catalog = HostSkillProvider::new()
        .list(SkillListQuery {
            turn_id: Some("turn-1".to_string()),
            executor_roots: Vec::new(),
            host_snapshot: Some(Arc::new(HostSkillsSnapshot::new(Arc::new(outcome)))),
            include_plugin_descriptions: false,
            include_host_skills: true,
            include_bundled_skills: false,
            include_cloud_skills: false,
            mcp_resources: None,
            executor_capability_discovery: None,
            executor_capability_discovery_v2: None,
        })
        .await?;
    let mut entries = catalog.entries.iter().collect::<Vec<_>>();
    SkillCatalogRenderPolicy::CORE_COMPATIBLE.order_entries(&mut entries);
    let actual = build_alias_plan(&entries)
        .expect("alias plan should build")
        .root_lines();
    std::fs::remove_dir_all(parent)?;

    assert_eq!(
        actual,
        vec![
            format!(
                "- `r0` = `{}`",
                user_root.to_string_lossy().replace('\\', "/")
            ),
            format!(
                "- `r1` = `{}`",
                system_root.to_string_lossy().replace('\\', "/")
            ),
        ]
    );
    Ok(())
}

#[test]
fn mixed_catalogs_keep_absolute_authority_aware_rendering_under_budget_pressure() {
    let root = "/Users/test/.codex/plugins/cache/openai-curated/example/hash1234567890/skills-with-a-very-long-shared-prefix";
    let mut entries = (0..12)
        .map(|index| {
            let name = format!("host-skill-{index}");
            entry(&name, "Description.", /*short_description*/ None)
                .with_display_path(format!("{root}/skill-{index}/SKILL.md"))
                .with_alias_root(root)
        })
        .collect::<Vec<_>>();
    entries.push(
        SkillCatalogEntry::new(
            SkillPackageId("executor-skill".to_string()),
            SkillAuthority::new(SkillSourceKind::Executor, "env-1"),
            "executor-skill",
            "Description.",
            SkillResourceId::new("skill://executor/demo/SKILL.md"),
        )
        .with_display_path("skill://executor/demo/SKILL.md"),
    );
    let catalog = SkillCatalog {
        is_partial: false,
        entries,
        warnings: Vec::new(),
    };
    let visible_entries = catalog.entries.iter().collect::<Vec<_>>();
    let absolute_minimum = visible_entries.iter().fold(0usize, |cost, entry| {
        cost.saturating_add(
            SkillLine::new(entry, SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE)
                .minimum_cost(SkillMetadataBudget::Characters(usize::MAX)),
        )
    });

    assert!(build_alias_plan(&visible_entries).is_none());

    let fragment = available_skills_fragment(
        &catalog,
        /*include_skills_usage_instructions*/ true,
        SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE,
        SkillMetadataBudget::Characters(absolute_minimum),
    )
    .expect("catalog should render");
    let body = fragment.body().expect_text();

    assert!(!body.contains("### Skill roots"));
    assert!(body.contains(&format!("(file: {root}/skill-0/SKILL.md)")));
    assert!(body.contains("(executor package: executor-skill)"));
    assert!(body.contains("For a `file` entry, open the listed path."));
    assert!(!body.contains("additional skills omitted"));
}

#[test]
fn mixed_catalog_reserves_executor_omission_marker_by_omitting_host_first() {
    let host_catalog = SkillCatalog {
        is_partial: false,
        entries: vec![entry_with_path(
            "h", "", /*short_description*/ None, "/h",
        )],
        warnings: Vec::new(),
    };
    let executor_entry = |name: &str, resource: &str| {
        SkillCatalogEntry::new(
            SkillPackageId(resource.to_string()),
            SkillAuthority::new(SkillSourceKind::Executor, "env-1"),
            name,
            "",
            SkillResourceId::new(resource),
        )
        .with_display_path(resource)
    };
    let executor_catalog = SkillCatalog {
        is_partial: false,
        entries: vec![
            executor_entry("e1", "skill://executor/one"),
            executor_entry(
                "e2",
                "skill://executor/this-resource-is-intentionally-too-long",
            ),
        ],
        warnings: Vec::new(),
    };

    let RenderedSkillCatalogs { host, executor, .. } = render_combined_available_skills(
        &executor_catalog,
        &SkillCatalog::default(),
        &host_catalog,
        SkillMetadataBudget::Tokens(28),
        /*include_skills_usage_instructions*/ false,
    );
    let host = host.expect("host catalog should render");
    let executor = executor.expect("executor catalog should render");

    assert_eq!(
        host.report,
        SkillRenderReport {
            total_count: 1,
            included_count: 0,
            omitted_count: 1,
            truncated_description_chars: 0,
            truncated_description_count: 0,
        }
    );
    assert_eq!(
        executor.report,
        SkillRenderReport {
            total_count: 2,
            included_count: 1,
            omitted_count: 1,
            truncated_description_chars: 0,
            truncated_description_count: 0,
        }
    );
    assert_eq!(
        executor.skill_lines,
        vec![
            "- e1: (executor package: skill://executor/one)".to_string(),
            "- 1 additional skill omitted from this bounded skills list.".to_string(),
        ]
    );
    assert!(
        host.into_fragment(/*include_skills_usage_instructions*/ false)
            .is_none()
    );
}

#[test]
fn mixed_catalogs_alias_all_skill_sources_under_budget_pressure() {
    let executor_root =
        "skill://executor-environment-with-a-long-shared-root/workspaces/project/.agents/skills";
    let cloud_root = "skill://plugin_connector_1p_2330815c823c8191941e5dc465bb899f";
    let host_root = "/Users/test/.codex/plugins/cache/openai-curated/example/hash1234567890/skills";
    let catalog =
        |source: SkillSourceKind, authority: &str, root: &str, prefix: &str| SkillCatalog {
            is_partial: false,
            entries: (0..3)
                .map(|index| {
                    let name = format!("{prefix}-{index}");
                    let package = format!("{root}/{name}");
                    let locator = match source {
                        SkillSourceKind::Cloud => package.clone(),
                        SkillSourceKind::Host
                        | SkillSourceKind::Executor
                        | SkillSourceKind::Custom(_) => format!("{package}/SKILL.md"),
                    };
                    SkillCatalogEntry::new(
                        SkillPackageId(package),
                        SkillAuthority::new(source.clone(), authority),
                        name,
                        "Description.",
                        SkillResourceId::new(locator.clone()),
                    )
                    .with_display_path(locator)
                    .with_alias_root(root)
                })
                .collect(),
            warnings: Vec::new(),
        };
    let executor_catalog = catalog(
        SkillSourceKind::Executor,
        "executor-environment",
        executor_root,
        "executor",
    );
    let cloud_catalog = catalog(SkillSourceKind::Cloud, "codex_apps", cloud_root, "cloud");
    let host_catalog = catalog(SkillSourceKind::Host, "host", host_root, "host");

    let rendered = render_combined_available_skills(
        &executor_catalog,
        &cloud_catalog,
        &host_catalog,
        SkillMetadataBudget::Characters(900),
        /*include_skills_usage_instructions*/ true,
    );
    let executor = rendered.executor.expect("executor catalog should render");
    let cloud = rendered.cloud.expect("cloud catalog should render");
    let host = rendered.host.expect("host catalog should render");

    assert_eq!(
        executor.skill_root_lines,
        vec![format!("- `e0` = `{executor_root}`")]
    );
    assert_eq!(
        cloud.skill_root_lines,
        vec![format!("- `c0` = `{cloud_root}`")]
    );
    assert_eq!(
        host.skill_root_lines,
        vec![format!("- `r0` = `{host_root}`")]
    );
    assert!(
        executor
            .skill_lines
            .iter()
            .any(|line| line.contains("(executor package: e0/executor-0)"))
    );
    assert!(
        cloud
            .skill_lines
            .iter()
            .any(|line| line.contains("(cloud package: c0/cloud-0)"))
    );
    assert!(
        host.skill_lines
            .iter()
            .any(|line| line.contains("(file: r0/host-0/SKILL.md)"))
    );
    assert_eq!(
        (
            executor.report.included_count,
            cloud.report.included_count,
            host.report.included_count,
        ),
        (3, 3, 3)
    );
}

#[test]
fn mixed_catalog_prefers_executor_inclusion_over_total_aliased_inclusion() {
    let root = format!("/{}", "r".repeat(219));
    let host_catalog = SkillCatalog {
        is_partial: false,
        entries: ["h1", "h2"]
            .into_iter()
            .map(|name| {
                entry(name, "", /*short_description*/ None)
                    .with_display_path(format!("{root}/{name}/SKILL.md"))
                    .with_alias_root(root.as_str())
            })
            .collect(),
        warnings: Vec::new(),
    };
    let executor_entry = |name: &str, resource: &str| {
        SkillCatalogEntry::new(
            SkillPackageId(resource.to_string()),
            SkillAuthority::new(SkillSourceKind::Executor, "env-1"),
            name,
            "",
            SkillResourceId::new(resource),
        )
        .with_display_path(resource)
    };
    let executor_catalog = SkillCatalog {
        is_partial: false,
        entries: vec![
            executor_entry("e1", "skill://executor/one"),
            executor_entry("e2", &format!("skill://{}", "e".repeat(132))),
        ],
        warnings: Vec::new(),
    };
    let cloud_resource = "skill://cloud/one";
    let cloud_catalog = SkillCatalog {
        is_partial: false,
        entries: vec![
            SkillCatalogEntry::new(
                SkillPackageId("c1".to_string()),
                SkillAuthority::new(SkillSourceKind::Cloud, "codex_apps"),
                "c1",
                "",
                SkillResourceId::new(cloud_resource),
            )
            .with_display_path(cloud_resource),
        ],
        warnings: Vec::new(),
    };

    let RenderedSkillCatalogs {
        host,
        executor,
        cloud,
    } = render_combined_available_skills(
        &executor_catalog,
        &cloud_catalog,
        &host_catalog,
        SkillMetadataBudget::Tokens(74),
        /*include_skills_usage_instructions*/ false,
    );
    let host = host.expect("host catalog should render");
    let executor = executor.expect("executor catalog should render");
    let cloud = cloud.expect("cloud catalog should render");

    assert_eq!(
        executor.report,
        SkillRenderReport {
            total_count: 2,
            included_count: 2,
            omitted_count: 0,
            truncated_description_chars: 0,
            truncated_description_count: 0,
        }
    );
    assert_eq!(
        host.report,
        SkillRenderReport {
            total_count: 2,
            included_count: 0,
            omitted_count: 2,
            truncated_description_chars: 0,
            truncated_description_count: 0,
        }
    );
    assert_eq!(cloud.report.total_count, 1);
    assert_eq!(host.skill_root_lines, Vec::<String>::new());
}

#[tokio::test]
async fn singleton_plugin_versions_share_the_marketplace_alias_root()
-> Result<(), Box<dyn std::error::Error>> {
    let access = FileSystemEnvironmentAccessor::unrestricted(&LOCAL_FS);
    let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let parent = std::env::temp_dir().join(format!(
        "codex-skills-extension-marketplace-alias-{}-{unique}",
        std::process::id()
    ));
    let marketplace_path = parent.join("plugins/cache/openai-curated");
    let mut roots = Vec::new();
    for (plugin, version) in [("github", "hash123"), ("slack", "hash456")] {
        let root = marketplace_path.join(plugin).join(version).join("skills");
        let skill_dir = root.join(plugin);
        std::fs::create_dir_all(&skill_dir)?;
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {plugin}\ndescription: {plugin} skill.\n---\n"),
        )?;
        roots.push(HostSkillRoot::host(
            AbsolutePathBuf::try_from(std::fs::canonicalize(root)?)?,
            SkillScope::User,
            &access,
        ));
    }
    let marketplace_root = dunce::canonicalize(&marketplace_path)?
        .to_string_lossy()
        .replace('\\', "/");
    let outcome = load_and_merge_host_skill_roots(
        roots,
        &Semaphore::new(/*permits*/ 2),
        /*restriction_product*/ None,
        /*plugin_skill_snapshots*/ None,
    )
    .await;
    let catalog = HostSkillProvider::new()
        .list(SkillListQuery {
            turn_id: Some("turn-1".to_string()),
            executor_roots: Vec::new(),
            host_snapshot: Some(Arc::new(HostSkillsSnapshot::new(Arc::new(outcome)))),
            include_plugin_descriptions: false,
            include_host_skills: true,
            include_bundled_skills: false,
            include_cloud_skills: false,
            mcp_resources: None,
            executor_capability_discovery: None,
            executor_capability_discovery_v2: None,
        })
        .await?;
    let entries = catalog.entries.iter().collect::<Vec<_>>();
    let plan = build_alias_plan(&entries).expect("alias plan should build");
    let github = entries
        .iter()
        .find(|entry| entry.name == "github")
        .ok_or("GitHub skill should be discovered")?;
    let slack = entries
        .iter()
        .find(|entry| entry.name == "slack")
        .ok_or("Slack skill should be discovered")?;

    assert_eq!(
        plan.root_lines(),
        vec![format!("- `r0` = `{marketplace_root}`")]
    );
    assert_eq!(
        render_skill_locator_with_aliases(github, &plan, &mut HashSet::new()),
        "r0/github/hash123/skills/github/SKILL.md"
    );
    assert_eq!(
        render_skill_locator_with_aliases(slack, &plan, &mut HashSet::new()),
        "r0/slack/hash456/skills/slack/SKILL.md"
    );

    std::fs::remove_dir_all(parent)?;
    Ok(())
}

#[test]
fn omission_notice_follows_render_policy_and_is_charged_to_catalog_budget() {
    let catalog = SkillCatalog {
        is_partial: false,
        entries: (0..20)
            .map(|index| {
                entry(
                    &format!("skill-{index:02}"),
                    "A description long enough to put the catalog under budget pressure.",
                    /*short_description*/ None,
                )
            })
            .collect(),
        warnings: Vec::new(),
    };
    let core_fragment = available_skills_fragment(
        &catalog,
        /*include_skills_usage_instructions*/ false,
        SkillCatalogRenderPolicy::CORE_COMPATIBLE,
        SkillMetadataBudget::Tokens(100),
    )
    .expect("core-compatible catalog should render");
    let fragment = available_skills_fragment(
        &catalog,
        /*include_skills_usage_instructions*/ false,
        SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE,
        SkillMetadataBudget::Tokens(100),
    )
    .expect("catalog should render");
    let rendered_metadata_cost = fragment
        .body()
        .expect_text()
        .lines()
        .filter(|line| line.starts_with("- "))
        .map(|line| approx_token_count(&format!("{line}\n")))
        .sum::<usize>();

    assert!(
        !core_fragment
            .body()
            .expect_text()
            .contains("additional skills omitted")
    );
    assert!(
        fragment
            .body()
            .expect_text()
            .contains("additional skills omitted")
    );
    assert!(rendered_metadata_cost <= 100);
}

#[test]
fn character_fallback_counts_multibyte_metadata_by_characters() {
    let description = "💡".repeat(MAX_CATALOG_SKILL_DESCRIPTION_CHARS);
    let catalog = SkillCatalog {
        is_partial: false,
        entries: vec![
            entry(
                "multibyte-one",
                &description,
                /*short_description*/ None,
            ),
            entry(
                "multibyte-two",
                &description,
                /*short_description*/ None,
            ),
        ],
        warnings: Vec::new(),
    };

    let fragment = available_skills_fragment(
        &catalog,
        /*include_skills_usage_instructions*/ false,
        SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE,
        SkillMetadataBudget::Characters(8_000),
    )
    .expect("catalog should render");

    assert!(fragment.body().expect_text().contains("multibyte-one"));
    assert!(fragment.body().expect_text().contains("multibyte-two"));
    assert!(
        !fragment
            .body()
            .expect_text()
            .contains("additional skills omitted")
    );
}

#[test]
fn catalog_report_counts_partial_description_truncation() {
    let catalog = SkillCatalog {
        is_partial: false,
        entries: vec![entry(
            "partial",
            "abcdefghij",
            /*short_description*/ None,
        )],
        warnings: Vec::new(),
    };
    let expected_line = "- partial: abcd (file: /skills/partial/SKILL.md)";
    let budget = SkillMetadataBudget::Characters(metadata_line_cost(
        SkillMetadataBudget::Characters(usize::MAX),
        expected_line,
    ));

    let render = render_available_skills(
        &catalog,
        SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE,
        budget,
        /*include_skills_usage_instructions*/ false,
        /*alias_plan*/ None,
    )
    .expect("catalog should render");
    assert_eq!(
        render.report,
        SkillRenderReport {
            total_count: 1,
            included_count: 1,
            omitted_count: 0,
            truncated_description_chars: 6,
            truncated_description_count: 1,
        }
    );
    let fragment = render
        .into_fragment(/*include_skills_usage_instructions*/ false)
        .expect("partial description should render");
    assert!(fragment.body().expect_text().contains(expected_line));
}

#[test]
fn catalog_emits_omission_marker_when_every_minimum_skill_line_exceeds_budget() {
    let oversized = entry(
        "oversized",
        &"x".repeat(MAX_CATALOG_SKILL_DESCRIPTION_CHARS),
        /*short_description*/ None,
    )
    .with_display_path(format!("skill://{}", "x".repeat(512)));
    let catalog = SkillCatalog {
        is_partial: false,
        entries: vec![oversized],
        warnings: Vec::new(),
    };

    let expected_report = SkillRenderReport {
        total_count: 1,
        included_count: 0,
        omitted_count: 1,
        truncated_description_chars: MAX_CATALOG_SKILL_DESCRIPTION_CHARS,
        truncated_description_count: 1,
    };
    let core_render = render_available_skills(
        &catalog,
        SkillCatalogRenderPolicy::CORE_COMPATIBLE,
        SkillMetadataBudget::Tokens(100),
        /*include_skills_usage_instructions*/ false,
        /*alias_plan*/ None,
    )
    .expect("core-compatible report should render");
    assert_eq!(core_render.report, expected_report);
    assert_eq!(
        core_render
            .report
            .warning_message(/*catalog_deltas_enabled*/ false)
            .as_deref(),
        Some(
            "Exceeded skills context budget. All skill descriptions were removed and 1 additional skill was not included in the model-visible skills list."
        )
    );
    assert_eq!(
        core_render
            .report
            .warning_message(/*catalog_deltas_enabled*/ true)
            .as_deref(),
        Some(
            "Exceeded skills context budget. Some skills were not included in the model-visible skills list."
        )
    );
    let core_fragment = core_render
        .into_fragment(/*include_skills_usage_instructions*/ false)
        .expect("core-compatible rendering should preserve an empty skills fragment");
    assert!(core_fragment.body().expect_text().contains("## Skills"));
    assert!(!core_fragment.body().expect_text().contains("- oversized:"));
    let render = render_available_skills(
        &catalog,
        SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE,
        SkillMetadataBudget::Tokens(100),
        /*include_skills_usage_instructions*/ false,
        /*alias_plan*/ None,
    )
    .expect("catalog should render");
    assert_eq!(render.report, expected_report);
    let fragment = render
        .into_fragment(/*include_skills_usage_instructions*/ false)
        .expect("omission marker should fit");

    assert!(!fragment.body().expect_text().contains("- oversized:"));
    assert!(
        fragment
            .body()
            .expect_text()
            .contains("- 1 additional skill omitted from this bounded skills list.")
    );
}

#[test]
fn catalog_preserves_report_when_no_fragment_fits_budget() {
    let oversized = entry(
        "oversized",
        &"x".repeat(MAX_CATALOG_SKILL_DESCRIPTION_CHARS),
        /*short_description*/ None,
    )
    .with_display_path(format!("skill://{}", "x".repeat(512)));
    let catalog = SkillCatalog {
        is_partial: false,
        entries: vec![oversized],
        warnings: Vec::new(),
    };

    let render = render_available_skills(
        &catalog,
        SkillCatalogRenderPolicy::EXTENSION_COMPATIBLE,
        SkillMetadataBudget::Tokens(1),
        /*include_skills_usage_instructions*/ false,
        /*alias_plan*/ None,
    )
    .expect("catalog should produce a report");
    assert_eq!(
        render.report,
        SkillRenderReport {
            total_count: 1,
            included_count: 0,
            omitted_count: 1,
            truncated_description_chars: MAX_CATALOG_SKILL_DESCRIPTION_CHARS,
            truncated_description_count: 1,
        }
    );
    assert!(
        render
            .into_fragment(/*include_skills_usage_instructions*/ false)
            .is_none()
    );
}
