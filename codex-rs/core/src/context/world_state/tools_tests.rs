use super::LISTED_NAMES_ONLY;
use super::MAX_NAMESPACE_DESCRIPTION_CHARS;
use super::MAX_RENDERED_FRAGMENT_BYTES;
use super::NamespaceFormat;
use super::OMITTED_NAMES_ONLY;
use super::ToolsState;
use crate::context::world_state::PreviousSectionState;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSnapshot;
use crate::context::world_state::test_support::FragmentSectionTestExt as _;
use crate::context::world_state::test_support::render_section_cases;
use codex_extension_api::ExtensionMetrics;
use codex_otel::THREAD_TOOLS_FRAGMENT_BYTES_METRIC;
use codex_otel::THREAD_TOOLS_METRIC_BUCKETS;
use codex_otel::THREAD_TOOLS_NAMESPACES_TOTAL_METRIC;
use codex_protocol_test_support::ContentItemTestExt;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;

#[test]
fn snapshots_description_truncation() {
    let description = "Search project documents by title, owner, date, or status. Read matching documents with their summaries, source links, and recent activity. Create documents, update their contents, and organize results into collections for follow-up.";
    let tools = ToolsState::new(
        (0..20).map(|index| {
            (
                format!("project_{index:02}_documents"),
                description.to_string(),
            )
        }),
        NamespaceFormat::WithDescriptions,
        Arc::new(RecordingMetrics::default()),
    );

    insta::assert_snapshot!(render_section_cases(&[(
        PreviousSectionState::Absent,
        PreviousSectionState::Known(&tools),
    )]));
}

#[test]
fn snapshots_namespace_omission() {
    let tools = ToolsState::new(
        (0..80).map(|index| {
            (
                format!("mcp__codex_apps__workspace_{index:02}_project_documents_and_search"),
                "Search project documents.".to_string(),
            )
        }),
        NamespaceFormat::WithDescriptions,
        Arc::new(RecordingMetrics::default()),
    );

    insta::assert_snapshot!(render_section_cases(&[(
        PreviousSectionState::Absent,
        PreviousSectionState::Known(&tools),
    )]));
}

#[test]
fn renders_first_line_of_namespace_descriptions() {
    let tools = ToolsState::new(
        [
            (
                "app".to_string(),
                "  control the Codex App  \nAdditional instructions.".to_string(),
            ),
            (
                "gmail".to_string(),
                "access your Google Gmail Account & labels".to_string(),
            ),
            ("hotline".to_string(), String::new()),
        ],
        NamespaceFormat::WithDescriptions,
        Arc::new(RecordingMetrics::default()),
    );

    let rendered = tools
        .render_fragment_diff(PreviousSectionState::Absent)
        .1
        .expect("tools state should render")
        .render()
        .expect_text();

    assert_eq!(
        rendered,
        "<tools>\nDeferred tool namespaces:\n- app: control the Codex App\n- gmail: access your Google Gmail Account & labels\n- hotline\n</tools>"
    );
}

#[test]
fn renders_added_removed_and_updated_namespace_descriptions() {
    let metrics = Arc::new(RecordingMetrics::default());
    let tools = ToolsState::new(
        [
            ("app".to_string(), "control the Codex App".to_string()),
            ("kept".to_string(), "unchanged".to_string()),
            (
                "gmail".to_string(),
                "access your Google Gmail Account".to_string(),
            ),
        ],
        NamespaceFormat::WithDescriptions,
        metrics.clone(),
    );
    let previous = BTreeMap::from([
        ("kept".to_string(), "unchanged".to_string()),
        ("gmail".to_string(), "old Gmail description".to_string()),
        (
            "hotline".to_string(),
            "access hotline information".to_string(),
        ),
    ]);

    let (snapshot, fragment) = tools.render_fragment_diff(PreviousSectionState::Known(&previous));
    let rendered = fragment
        .expect("tools state delta should render")
        .render()
        .expect_text();

    assert_eq!(
        rendered,
        "<tools>\nAdded deferred tool namespaces:\n- app: control the Codex App\n- gmail: access your Google Gmail Account\nRemoved deferred tool namespaces:\n- hotline: access hotline information\n</tools>"
    );

    // Delta samples count the emitted additions/removals, excluding unchanged entries.
    assert_eq!(
        metrics.take(),
        expected_metrics("delta", (3, &rendered), (3, &rendered))
    );
    assert!(
        tools
            .render_fragment_diff(PreviousSectionState::Known(&snapshot.unwrap()))
            .1
            .is_none()
    );
    assert!(metrics.take().is_empty());
}

#[test]
fn names_only_budget_includes_framing_and_is_shared_across_delta_groups() {
    // Both rows fit exactly in a 1 KiB snapshot, including the tags and heading.
    let namespace = "界".repeat(/*n*/ 325);
    let metrics = Arc::new(RecordingMetrics::default());
    let tools = ToolsState::new(
        [
            ("a".to_string(), "First service".to_string()),
            (namespace.clone(), "Second service".to_string()),
        ],
        NamespaceFormat::NamesOnly,
        metrics.clone(),
    );
    let rendered = tools
        .render_fragment_diff(PreviousSectionState::Absent)
        .1
        .expect("initial hint")
        .render()
        .expect_text();
    assert_eq!(
        metrics.take(),
        expected_metrics("snapshot", (2, &rendered), (2, &rendered))
    );
    assert_eq!(
        (rendered.len(), rendered),
        (
            1024,
            format!("<tools>\nDeferred tool namespaces:\n- a\n- {namespace}\n</tools>")
        )
    );

    let previous = BTreeMap::from([("removed".to_string(), "Old service".to_string())]);
    let delta = tools
        .render_fragment_diff(PreviousSectionState::Known(&previous))
        .1
        .expect("namespace changes")
        .render()
        .expect_text();
    assert_eq!(
        (delta.len(), delta),
        (
            1024,
            format!("<tools>\nRemoved:\n- removed\nAdded:\n- a\n- {namespace}\n</tools>")
        )
    );
}

#[test]
fn names_only_shortens_both_headings_before_omitting_any_names() {
    let previous = (0..20)
        .map(|i| (format!("{i:043}"), String::new()))
        .collect::<BTreeMap<_, _>>();
    let added = "a".repeat(/*n*/ 60);
    let metrics = Arc::new(RecordingMetrics::default());
    let tools = ToolsState::new(
        [(added.clone(), String::new())],
        NamespaceFormat::NamesOnly,
        metrics.clone(),
    );
    let (_, delta) = tools.render_fragment_diff(PreviousSectionState::Known(&previous));
    let rows = previous
        .keys()
        .map(|name| format!("- {name}\n"))
        .collect::<String>();
    let before = format!(
        "<tools>\nRemoved deferred tool namespaces:\n{rows}Added deferred tool namespaces:\n- {added}\n</tools>"
    );
    let after = format!("<tools>\nRemoved:\n{rows}Added:\n- {added}\n</tools>");
    assert_eq!(delta.unwrap().render().expect_text(), after);
    assert_eq!(
        metrics.take(),
        expected_metrics("delta", (21, &before), (21, &after))
    );
}

#[test]
fn names_only_never_displaces_a_removal_for_an_addition_count() {
    let metrics = Arc::new(RecordingMetrics::default());
    let previous = (0..20)
        .map(|i| (format!("{i:043}"), String::new()))
        .chain([("z".repeat(/*n*/ 59), String::new())])
        .collect::<BTreeMap<_, _>>();
    let initial = ToolsState::new(previous, NamespaceFormat::NamesOnly, metrics.clone());
    let (checkpoint, _) = initial.render_fragment_diff(PreviousSectionState::Absent);
    let previous = checkpoint.unwrap();
    assert!(previous.values().all(|value| value == LISTED_NAMES_ONLY));
    let tools = ToolsState::new(
        [("a".repeat(/*n*/ 60), String::new())],
        NamespaceFormat::NamesOnly,
        metrics,
    );
    let rows = previous
        .keys()
        .map(|name| format!("- {name}\n"))
        .collect::<String>();
    let (_, delta) = tools.render_fragment_diff(PreviousSectionState::Known(&previous));
    assert_eq!(
        delta.unwrap().render().expect_text(),
        format!("<tools>\nRemoved:\n{rows}1 more added\n</tools>")
    );

    // A catalog accumulated across turns can fill the entire hint with removals.
    let full = "r".repeat(/*n*/ 996);
    let previous = BTreeMap::from([(full.clone(), String::new())]);
    let (_, delta) = tools.render_fragment_diff(PreviousSectionState::Known(&previous));
    let text = delta.unwrap().render().expect_text();
    assert_eq!(
        (text.len(), text),
        (1024, format!("<tools>\nRemoved:\n- {full}\n</tools>"))
    );
}

#[test]
fn names_only_keeps_listed_removals_before_unlisted_names_and_counts() {
    let mut previous = (0..20)
        .map(|i| (format!("{i:043}"), String::new()))
        .chain([("z".repeat(/*n*/ 73), String::new())])
        .collect::<BTreeMap<_, _>>();
    let rows = previous
        .keys()
        .map(|name| format!("- {name}\n"))
        .collect::<String>();
    previous.insert("a".repeat(/*n*/ 60), OMITTED_NAMES_ONLY.to_string());
    previous.insert("keep".to_string(), String::new());
    let tools = ToolsState::new(
        [("keep".to_string(), String::new())],
        NamespaceFormat::NamesOnly,
        Arc::new(RecordingMetrics::default()),
    );
    let (_, delta) = tools.render_fragment_diff(PreviousSectionState::Known(&previous));
    assert_eq!(
        delta.unwrap().render().expect_text(),
        format!("<tools>\nRemoved:\n{rows}</tools>")
    );
}

#[test]
fn restoring_descriptions_reports_disconnects_before_retrying_omitted_names() {
    let metrics = Arc::new(RecordingMetrics::default());
    let mut names = (0..100)
        .map(|i| (format!("{i:060}"), "Service".to_string()))
        .collect::<BTreeMap<_, _>>();
    let initial = ToolsState::new(names.clone(), NamespaceFormat::NamesOnly, metrics.clone());
    let (previous, _) = initial.render_fragment_diff(PreviousSectionState::Absent);
    let previous = previous.unwrap();
    let (removed, _) = names.pop_first().unwrap();
    let expected_rows = names
        .keys()
        .take(/*n*/ 63)
        .map(|name| format!("- {name}\n"))
        .collect::<String>();
    let restored = ToolsState::new(names, NamespaceFormat::WithDescriptions, metrics);
    let (next, delta) = restored.render_fragment_diff(PreviousSectionState::Known(&previous));
    assert_eq!(
        delta.unwrap().render().expect_text(),
        format!("<tools>\nRemoved:\n- {removed}\nAdded:\n{expected_rows}36 more added\n</tools>")
    );
    let (_, unchanged) = restored.render_fragment_diff(PreviousSectionState::Known(&next.unwrap()));
    assert!(unchanged.is_none());
}

#[test]
fn rollback_preserves_a_listed_name_across_an_omitted_description_update() {
    let metrics = Arc::new(RecordingMetrics::default());
    let first = "y".repeat(/*n*/ 60);
    let last = "z".repeat(/*n*/ 60);
    let initial = ToolsState::new(
        [
            (first.clone(), String::new()),
            (last.clone(), String::new()),
        ],
        NamespaceFormat::NamesOnly,
        metrics.clone(),
    );
    let (listed, _) = initial.render_fragment_diff(PreviousSectionState::Absent);

    // Both names were listed. The first disconnects while the second's
    // description falls outside the expanded hint behind the new names.
    let mut names = (0..100)
        .map(|i| (format!("{i:060}"), String::new()))
        .collect::<BTreeMap<_, _>>();
    names.insert(last.clone(), "Service".to_string());
    let restored = ToolsState::new(names, NamespaceFormat::WithDescriptions, metrics.clone());
    let (next, delta) =
        restored.render_fragment_diff(PreviousSectionState::Known(&listed.unwrap()));
    let text = delta.unwrap().render().expect_text();
    assert!(text.starts_with(&format!("<tools>\nRemoved:\n- {first}\nAdded:\n")));
    let next = next.unwrap();
    let (_, unchanged) = restored.render_fragment_diff(PreviousSectionState::Known(&next));
    assert!(unchanged.is_none());

    // The previously listed name still takes priority over unlisted names
    // when another batch disconnects.
    let remaining = ToolsState::new(
        [("0".repeat(/*n*/ 60), String::new())],
        NamespaceFormat::WithDescriptions,
        metrics,
    );
    let (_, delta) = remaining.render_fragment_diff(PreviousSectionState::Known(&next));
    let text = delta.unwrap().render().expect_text();
    assert!(
        text.lines()
            .any(|line| line.strip_prefix("- ") == Some(last.as_str()))
    );
    assert!(text.len() <= MAX_RENDERED_FRAGMENT_BYTES);
}

#[test]
fn rollback_spends_space_freed_by_shorter_headings_on_descriptions() {
    let metrics = Arc::new(RecordingMetrics::default());
    let mut names = (0..64)
        .map(|i| (format!("{i:060}"), "Description".to_string()))
        .collect::<BTreeMap<_, _>>();
    let initial = ToolsState::new(names.clone(), NamespaceFormat::NamesOnly, metrics.clone());
    let (listed, _) = initial.render_fragment_diff(PreviousSectionState::Absent);
    let (removed, _) = names.pop_first().unwrap();
    // The shorter headings leave 32 bytes for two descriptions and a prefix.
    let rows = names
        .keys()
        .enumerate()
        .map(|(i, name)| {
            let suffix = match i {
                0 | 1 => ": Description",
                2 => ": D...",
                _ => "",
            };
            format!("- {name}{suffix}\n")
        })
        .collect::<String>();
    let restored = ToolsState::new(names, NamespaceFormat::WithDescriptions, metrics);
    let (_, delta) = restored.render_fragment_diff(PreviousSectionState::Known(&listed.unwrap()));
    assert_eq!(
        delta.unwrap().render().expect_text(),
        format!("<tools>\nRemoved:\n- {removed}\nAdded:\n{rows}</tools>")
    );
}

#[test]
fn names_only_prioritizes_removals_and_reconsiders_omitted_names_on_rollback() {
    // Without reserving the removal, the first addition fills the smaller budget.
    let removed = "r".repeat(/*n*/ 60);
    let large = "a".repeat(/*n*/ 930);
    let small = "b".repeat(/*n*/ 100);
    let mut resumed: WorldStateSnapshot = serde_json::from_value(serde_json::json!({
        "tools": { (removed.as_str()): "Old description" }
    }))
    .unwrap();
    let namespaces = [
        (large.clone(), String::new()),
        (small.clone(), String::new()),
    ];
    let metrics = Arc::new(RecordingMetrics::default());
    let mut names_only = WorldState::default();
    names_only.add_section(ToolsState::new(
        namespaces.clone(),
        NamespaceFormat::NamesOnly,
        metrics.clone(),
    ));
    let (snapshot, delta) = names_only.render_history_fragment_diff(Some(&resumed), &[]);
    let [change] = delta.as_slice() else {
        panic!("expected one namespace update");
    };
    assert_eq!(
        change.render().expect_text(),
        format!("<tools>\nRemoved:\n- {removed}\nAdded:\n- {small}\n1 more added\n</tools>")
    );

    resumed.apply_merge_patch(&snapshot.merge_patch_from(&resumed).unwrap());
    assert_eq!(resumed, snapshot);
    // Older clients must still be able to read the whole section.
    let legacy: BTreeMap<String, String> =
        serde_json::from_value(snapshot.into_object().remove("tools").unwrap()).unwrap();
    // Search could have shown the omitted service while it was connected.
    let remaining = ToolsState::new(
        [(small.clone(), String::new())],
        NamespaceFormat::NamesOnly,
        metrics.clone(),
    );
    let (_, removal) = remaining.render_fragment_diff(PreviousSectionState::Known(&legacy));
    assert_eq!(
        removal.unwrap().render().expect_text(),
        format!("<tools>\nRemoved deferred tool namespaces:\n- {large}\n</tools>")
    );
    // When both disconnect, only the previously listed service fits.
    let disconnected = ToolsState::new([], NamespaceFormat::NamesOnly, metrics.clone());
    let (_, removal) = disconnected.render_fragment_diff(PreviousSectionState::Known(&legacy));
    assert_eq!(
        removal.unwrap().render().expect_text(),
        format!(
            "<tools>\nRemoved:\n- {small}\n1 more removed\nNo deferred tool namespaces remain.\n</tools>"
        )
    );
    let (_, unchanged) = names_only.render_history_fragment_diff(Some(&resumed), &[]);
    assert!(unchanged.is_empty());
    let mut restored = WorldState::default();
    restored.add_section(ToolsState::new(
        namespaces,
        NamespaceFormat::WithDescriptions,
        metrics,
    ));
    let (_, delta) = restored.render_history_fragment_diff(Some(&resumed), &[]);
    let [change] = delta.as_slice() else {
        panic!("expected the omitted namespace on rollback");
    };
    assert_eq!(
        change.render().expect_text(),
        format!("<tools>\nAdded deferred tool namespaces:\n- {large}\n</tools>")
    );
}

#[test]
fn rollback_retries_names_that_still_overflow_only_when_the_catalog_changes() {
    let first = "a".repeat(/*n*/ 2500);
    let second = "b".repeat(/*n*/ 2500);
    let mut namespaces = BTreeMap::from([
        (first.clone(), String::new()),
        (second.clone(), String::new()),
    ]);
    let metrics = Arc::new(RecordingMetrics::default());
    let compact = ToolsState::new(
        namespaces.clone(),
        NamespaceFormat::NamesOnly,
        metrics.clone(),
    );
    let (snapshot, _) = compact.render_fragment_diff(PreviousSectionState::Absent);
    let full = ToolsState::new(
        namespaces.clone(),
        NamespaceFormat::WithDescriptions,
        metrics.clone(),
    );
    let (snapshot, delta) =
        full.render_fragment_diff(PreviousSectionState::Known(&snapshot.unwrap()));
    assert_eq!(
        delta.unwrap().render().expect_text(),
        format!(
            "<tools>\nAdded deferred tool namespaces:\n- {first}\n... 1 additional namespaces omitted.\n</tools>"
        )
    );
    let (snapshot, delta) =
        full.render_fragment_diff(PreviousSectionState::Known(&snapshot.unwrap()));
    assert!(delta.is_none());

    namespaces.insert("new".to_string(), String::new());
    let updated = ToolsState::new(namespaces, NamespaceFormat::WithDescriptions, metrics);
    let (_, delta) = updated.render_fragment_diff(PreviousSectionState::Known(&snapshot.unwrap()));
    assert_eq!(
        delta.unwrap().render().expect_text(),
        format!("<tools>\nAdded deferred tool namespaces:\n- {second}\n- new\n</tools>")
    );
}

#[test]
fn names_only_deltas_ignore_descriptions_from_earlier_checkpoints() {
    let previous = BTreeMap::from([
        ("kept".to_string(), "Old description".to_string()),
        ("removed".to_string(), "Removed description".to_string()),
    ]);
    let namespaces = BTreeMap::from([
        ("added".to_string(), "New service".to_string()),
        ("kept".to_string(), "Updated description".to_string()),
    ]);
    let metrics = Arc::new(RecordingMetrics::default());
    let tools = ToolsState::new(
        namespaces.clone(),
        NamespaceFormat::NamesOnly,
        metrics.clone(),
    );

    let (snapshot, delta) = tools.render_fragment_diff(PreviousSectionState::Known(&previous));
    let rendered = delta.expect("namespace changes").render().expect_text();
    assert_eq!(
        rendered,
        "<tools>\nRemoved deferred tool namespaces:\n- removed\nAdded deferred tool namespaces:\n- added\n</tools>"
    );
    assert_eq!(
        metrics.take(),
        expected_metrics("delta", (2, &rendered), (2, &rendered))
    );
    let snapshot = snapshot.unwrap();
    assert_eq!(
        snapshot,
        BTreeMap::from([
            ("added".to_string(), LISTED_NAMES_ONLY.to_string()),
            ("kept".to_string(), "Old description".to_string()),
        ])
    );
    let (unchanged, delta) = tools.render_fragment_diff(PreviousSectionState::Known(&snapshot));
    assert!(delta.is_none());
    assert_eq!(unchanged.as_ref(), Some(&snapshot));

    let restored = ToolsState::new(namespaces, NamespaceFormat::WithDescriptions, metrics)
        .render_fragment_diff(PreviousSectionState::Known(&snapshot))
        .1;
    assert_eq!(
        restored
            .expect("restored descriptions")
            .render()
            .expect_text(),
        "<tools>\nAdded deferred tool namespaces:\n- added: New service\n- kept: Updated description\n</tools>"
    );
}

#[test]
fn toggling_names_only_preserves_descriptions_already_in_context() {
    let namespaces = BTreeMap::from([("app".to_string(), "Existing description".to_string())]);
    let metrics = Arc::new(RecordingMetrics::default());
    let tools = ToolsState::new(
        namespaces.clone(),
        NamespaceFormat::WithDescriptions,
        metrics.clone(),
    );
    let names_only = ToolsState::new(namespaces.clone(), NamespaceFormat::NamesOnly, metrics);

    let (checkpoint, delta) =
        names_only.render_fragment_diff(PreviousSectionState::Known(&namespaces));
    assert!(delta.is_none());
    let (restored, delta) =
        tools.render_fragment_diff(PreviousSectionState::Known(&checkpoint.unwrap()));
    assert!(delta.is_none());
    assert_eq!(restored, Some(namespaces));
}

#[test]
fn caps_namespace_descriptions_by_character_count() {
    let exact_description = "🦀".repeat(MAX_NAMESPACE_DESCRIPTION_CHARS);
    let capped_description = format!("{}...", "🦀".repeat(MAX_NAMESPACE_DESCRIPTION_CHARS - 3));
    let tools = ToolsState::new(
        [
            ("exact".to_string(), exact_description.clone()),
            (
                "over".to_string(),
                "🦀".repeat(MAX_NAMESPACE_DESCRIPTION_CHARS + 1),
            ),
        ],
        NamespaceFormat::WithDescriptions,
        Arc::new(RecordingMetrics::default()),
    );

    let (snapshot, fragment) = tools.render_fragment_diff(PreviousSectionState::Absent);
    assert_eq!(
        snapshot.unwrap(),
        BTreeMap::from([
            ("exact".to_string(), exact_description.clone()),
            ("over".to_string(), capped_description.clone()),
        ])
    );
    assert_eq!(
        fragment
            .expect("tools state should render")
            .render()
            .expect_text(),
        format!(
            "<tools>\nDeferred tool namespaces:\n- exact: {exact_description}\n- over: {capped_description}\n</tools>"
        )
    );
}

#[test]
fn records_fragment_metrics_after_description_normalization_and_truncation() {
    let metrics = Arc::new(RecordingMetrics::default());
    let namespaces = (0..100)
        .map(|index| {
            (
                format!("namespace_{index}"),
                format!("{}\nsecond line", "界&<>'\"".repeat(100)),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let normalized_entries = namespaces
        .keys()
        .map(|name| format!("- {name}: {}界...\n", "界&<>'\"".repeat(41)))
        .collect::<String>();
    // Before the byte cap, after first-line/250-character description normalization.
    let before = format!("<tools>\nDeferred tool namespaces:\n{normalized_entries}</tools>");
    let tools = ToolsState::new(
        namespaces,
        NamespaceFormat::WithDescriptions,
        metrics.clone(),
    );
    let rendered = tools
        .render_fragment_diff(PreviousSectionState::Absent)
        .1
        .expect("tools state should render")
        .render()
        .expect_text();

    assert!(rendered.len() <= MAX_RENDERED_FRAGMENT_BYTES);
    let included = rendered
        .lines()
        .filter(|line| line.starts_with("- "))
        .count();
    assert_eq!(included, 100);
    assert_eq!(
        metrics.take(),
        expected_metrics("snapshot", (100, &before), (included, &rendered))
    );
}

#[test]
fn retains_all_names_before_sharing_description_bytes() {
    let tools = ToolsState::new(
        (0..100).map(|index| {
            (
                format!("namespace_{index}"),
                "&".repeat(MAX_NAMESPACE_DESCRIPTION_CHARS),
            )
        }),
        NamespaceFormat::WithDescriptions,
        Arc::new(RecordingMetrics::default()),
    );

    let (snapshot, fragment) = tools.render_fragment_diff(PreviousSectionState::Absent);
    let rendered = fragment
        .expect("tools state should render")
        .render()
        .expect_text();

    let entries = snapshot
        .unwrap()
        .keys()
        .enumerate()
        .map(|(index, namespace)| {
            // Name-only rows leave 2,564 bytes: 200 separator bytes, 300 ellipsis
            // bytes, and 20 ampersands per namespace, plus one for the first 64.
            let description = "&".repeat(if index < 64 { 21 } else { 20 });
            format!("- {namespace}: {description}...\n")
        })
        .collect::<String>();

    assert_eq!(
        (rendered.len(), rendered),
        (
            MAX_RENDERED_FRAGMENT_BYTES,
            format!("<tools>\nDeferred tool namespaces:\n{entries}</tools>")
        )
    );
}

#[test]
fn retains_names_that_fit_without_reserving_an_omission_notice() {
    let namespaces = (0..80)
        .map(|index| format!("service_{index:02}_{}", "x".repeat(/*n*/ 36)))
        .collect::<Vec<_>>();
    let tools = ToolsState::new(
        namespaces
            .iter()
            .map(|namespace| (namespace.clone(), String::new())),
        NamespaceFormat::WithDescriptions,
        Arc::new(RecordingMetrics::default()),
    );
    let rendered = tools
        .render_fragment_diff(PreviousSectionState::Absent)
        .1
        .expect("tools state should render")
        .render()
        .expect_text();
    let entries = namespaces
        .iter()
        .map(|namespace| format!("- {namespace}\n"))
        .collect::<String>();

    assert_eq!(
        (rendered.len(), rendered),
        (
            4042,
            format!("<tools>\nDeferred tool namespaces:\n{entries}</tools>")
        )
    );
}

#[test]
fn preserves_raw_names_and_complete_unicode_at_the_budget_boundary() {
    // Name-only rows leave 14 bytes. Each description gets five bytes, leaving
    // two for its UTF-8 prefix after reserving the ellipsis. The second prefix
    // cannot fit a crab, so it renders only the ellipsis.
    let namespace = format!("a{}", "<".repeat(/*n*/ 4032));
    let tools = ToolsState::new(
        [
            (namespace.clone(), "&🦀x".to_string()),
            ("z".to_string(), "🦀&y".to_string()),
        ],
        NamespaceFormat::WithDescriptions,
        Arc::new(RecordingMetrics::default()),
    );

    let rendered = tools
        .render_fragment_diff(PreviousSectionState::Absent)
        .1
        .expect("tools state should render")
        .render()
        .expect_text();

    assert_eq!(
        (rendered.len(), rendered),
        (
            MAX_RENDERED_FRAGMENT_BYTES - 3,
            format!("<tools>\nDeferred tool namespaces:\n- {namespace}: &...\n- z: ...\n</tools>")
        )
    );
}

#[test]
fn redistributes_description_space_after_short_and_empty_descriptions() {
    // The names leave 12 bytes: three for `: X`, nine for `: abcd...`.
    let namespace = "a".repeat(/*n*/ 4031);
    let tools = ToolsState::new(
        [
            (namespace.clone(), "abcdefgh".to_string()),
            ("b".to_string(), "X".to_string()),
            ("c".to_string(), String::new()),
        ],
        NamespaceFormat::WithDescriptions,
        Arc::new(RecordingMetrics::default()),
    );

    let rendered = tools
        .render_fragment_diff(PreviousSectionState::Absent)
        .1
        .expect("tools state should render")
        .render()
        .expect_text();

    assert_eq!(
        rendered,
        format!(
            "<tools>\nDeferred tool namespaces:\n- {namespace}: abcd...\n- b: X\n- c\n</tools>"
        )
    );
}

#[test]
fn reserves_names_and_shares_descriptions_across_added_and_removed_groups() {
    // Both groups' names leave 15 bytes, shared between descriptions and ellipses.
    let namespace = "a".repeat(/*n*/ 3992);
    let tools = ToolsState::new(
        [(namespace.clone(), "AAAAAAAA".to_string())],
        NamespaceFormat::WithDescriptions,
        Arc::new(RecordingMetrics::default()),
    );
    let previous = BTreeMap::from([("z".to_string(), "ZZZZZZZZ".to_string())]);

    let rendered = tools
        .render_fragment_diff(PreviousSectionState::Known(&previous))
        .1
        .expect("tools state delta should render")
        .render()
        .expect_text();

    assert_eq!(
        rendered,
        format!(
            "<tools>\nAdded deferred tool namespaces:\n- {namespace}: AAA...\nRemoved deferred tool namespaces:\n- z: ZZ...\n</tools>"
        )
    );
}

#[test]
fn omits_whole_names_per_group_only_after_dropping_every_description() {
    let retained_namespace = "b".repeat(/*n*/ 3870);
    let tools = ToolsState::new(
        [
            ("a".repeat(/*n*/ 4000), "oversized namespace".to_string()),
            (retained_namespace.clone(), "large namespace".to_string()),
            (
                "c".repeat(/*n*/ 100),
                "another omitted namespace".to_string(),
            ),
            ("d".to_string(), "short namespace".to_string()),
        ],
        NamespaceFormat::WithDescriptions,
        Arc::new(RecordingMetrics::default()),
    );
    let previous = BTreeMap::from([
        (
            "y".repeat(/*n*/ 100),
            "omitted removed namespace".to_string(),
        ),
        ("z".to_string(), "short removed namespace".to_string()),
    ]);

    let rendered = tools
        .render_fragment_diff(PreviousSectionState::Known(&previous))
        .1
        .expect("tools state delta should render")
        .render()
        .expect_text();

    assert_eq!(
        rendered,
        format!(
            "<tools>\nAdded deferred tool namespaces:\n- {retained_namespace}\n- d\n... 2 additional namespaces omitted.\nRemoved deferred tool namespaces:\n- z\n... 1 additional namespaces omitted.\n</tools>"
        )
    );
}

#[test]
fn reserves_the_empty_state_notice_when_all_namespaces_are_removed() {
    // The names and empty-state notice leave 15 bytes for descriptions and ellipses.
    let namespace = "a".repeat(/*n*/ 3988);
    let previous = BTreeMap::from([
        (namespace.clone(), "long namespace".to_string()),
        ("z".to_string(), "short namespace".to_string()),
    ]);

    let rendered = ToolsState::new(
        [],
        NamespaceFormat::WithDescriptions,
        Arc::new(RecordingMetrics::default()),
    )
    .render_fragment_diff(PreviousSectionState::Known(&previous))
    .1
    .expect("final tools state delta should render")
    .render()
    .expect_text();

    assert_eq!(
        (rendered.len(), rendered),
        (
            MAX_RENDERED_FRAGMENT_BYTES,
            format!(
                "<tools>\nRemoved deferred tool namespaces:\n- {namespace}: lon...\n- z: sh...\nNo deferred tool namespaces remain.\n</tools>"
            )
        )
    );
}

#[derive(Default)]
struct RecordingMetrics {
    samples: Mutex<BTreeMap<(String, String, String), RecordedHistogram>>,
}

#[derive(Debug, PartialEq)]
struct RecordedHistogram {
    value: i64,
    boundaries: Vec<f64>,
}

impl ExtensionMetrics for RecordingMetrics {
    fn counter(&self, name: &str, _inc: i64, _tags: &[(&str, &str)]) {
        panic!("unexpected counter: {name}");
    }

    fn histogram_with_boundaries(
        &self,
        name: &str,
        value: i64,
        boundaries: &[f64],
        tags: &[(&str, &str)],
    ) {
        let [("stage", stage), ("kind", kind)] = tags else {
            panic!("unexpected tags: {tags:?}")
        };
        self.samples.lock().expect("metric samples lock").insert(
            (name.to_string(), (*stage).to_string(), (*kind).to_string()),
            RecordedHistogram {
                value,
                boundaries: boundaries.to_vec(),
            },
        );
    }

    fn histogram(&self, name: &str, _value: i64, _tags: &[(&str, &str)]) {
        panic!("expected explicit boundaries for {name}");
    }
}

impl RecordingMetrics {
    fn take(&self) -> BTreeMap<(String, String, String), RecordedHistogram> {
        std::mem::take(&mut *self.samples.lock().expect("metric samples lock"))
    }
}

fn expected_metrics(
    kind: &str,
    before: (usize, &str),
    after: (usize, &str),
) -> BTreeMap<(String, String, String), RecordedHistogram> {
    [("before", before), ("after", after)]
        .into_iter()
        .flat_map(|(stage, (count, text))| {
            [
                (THREAD_TOOLS_NAMESPACES_TOTAL_METRIC, count),
                (THREAD_TOOLS_FRAGMENT_BYTES_METRIC, text.len()),
            ]
            .map(|(name, value)| {
                (
                    (name.to_string(), stage.to_string(), kind.to_string()),
                    RecordedHistogram {
                        value: value as i64,
                        boundaries: THREAD_TOOLS_METRIC_BUCKETS.to_vec(),
                    },
                )
            })
        })
        .collect()
}
