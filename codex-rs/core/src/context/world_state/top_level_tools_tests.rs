//! Catalog diffs preserve unchanged definitions, including tools inside namespaces.

use super::*;
use crate::context::world_state::test_support::render_section_cases;
use crate::context_manager::updates::merge_world_state_updates;
use crate::session::extension_metrics::from_session_telemetry;
use codex_code_mode::ExecDefinition;
use codex_code_mode::ToolCatalogFormat;
use codex_models_manager::model_info::model_info_from_slug;
use codex_otel::MetricsClient;
use codex_otel::MetricsConfig;
use codex_otel::SessionTelemetry;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionSource;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use opentelemetry_sdk::metrics::data::ScopeMetrics;
use pretty_assertions::assert_eq;
use serde_json::json;

impl TopLevelToolsState {
    fn new(
        messages: ResolvedIncrementalToolMessages,
        definitions: Vec<Value>,
        metrics: Option<Arc<dyn ExtensionMetrics>>,
    ) -> Result<Self> {
        let declarations = ToolDeclarations::new(Arc::from([]), definitions)?;
        Ok(Self {
            messages,
            declarations: Arc::new(declarations),
            tool_router: None,
            code_mode_available: false,
            metrics,
            direct_tool_namespace_updates: false,
            retained_declarations: Vec::new(),
            incremental_exec_tools: false,
            exec_definitions: None,
        })
    }

    fn with_incremental_exec_tools(
        mut self,
        exec_definitions: Option<Arc<ExecDefinitions>>,
    ) -> Self {
        self.incremental_exec_tools = true;
        self.exec_definitions = exec_definitions;
        self
    }
}

#[test]
fn reuse_requires_the_same_ordered_tool_specs_within_a_turn() {
    let turn = ExtensionData::new("turn");
    let search = |parameters| ToolSpec::ToolSearch {
        execution: "client".into(),
        description: "Search tools.".into(),
        parameters,
    };
    let namespace = ToolSpec::Namespace(codex_tools::ResponsesApiNamespace {
        name: "files".into(),
        description: "File tools.".into(),
        tools: vec![],
    });
    let original = search(codex_tools::JsonSchema::default());
    let specs = [original.clone(), namespace.clone()];
    let first = ToolDeclarations::for_specs(Arc::from(specs.clone()), &turn).unwrap();
    let same = ToolDeclarations::for_specs(Arc::from(specs.clone()), &turn).unwrap();
    assert!(Arc::ptr_eq(&first, &same));
    let other =
        ToolDeclarations::for_specs(Arc::from(specs), &ExtensionData::new("other")).unwrap();
    assert!(!Arc::ptr_eq(&first, &other));

    let reversed =
        ToolDeclarations::for_specs(Arc::from([namespace.clone(), original]), &turn).unwrap();
    assert_eq!(
        reversed.definitions,
        first.definitions.iter().rev().cloned().collect::<Vec<_>>()
    );

    let changed = search(codex_tools::JsonSchema::string(/*description*/ None));
    let updated =
        ToolDeclarations::for_specs(Arc::from([namespace.clone(), changed]), &turn).unwrap();
    assert_ne!(updated.hashes, reversed.hashes);
    assert!(ToolDeclarations::for_specs(Arc::from([namespace.clone(), namespace]), &turn).is_err());
    let restored = ToolDeclarations::for_specs(Arc::clone(&updated.specs), &turn).unwrap();
    assert!(Arc::ptr_eq(&updated, &restored));
}

fn declaration(name: &str) -> Value {
    json!({"type": "function", "name": name, "description": "Look up a value.",
        "parameters": {"type": "object", "properties": {}}})
}

fn item(tools: Vec<Value>) -> ResponseItem {
    ResponseItem::AdditionalTools {
        id: None,
        role: "developer".to_string(),
        tools: Arc::from(tools),
    }
}

fn namespace(name: &str, tools: Vec<Value>) -> Value {
    json!({"type": "namespace", "name": name, "description": "Tools.", "tools": tools})
}

fn restored_notice(text: &str) -> ResponseItem {
    let content = AnnotatedContent::text(
        text,
        ContentItemKind(IncrementalToolsUpdate::DIRECT_NAMESPACES_RESTORED.to_string()),
        ContentItemMetadata::harness(),
    );
    RenderedFragment::new("developer", content).into()
}

fn make_exec_definitions(entries: Vec<ExecDefinition>) -> Arc<ExecDefinitions> {
    Arc::new(ExecDefinitions {
        entries,
        ..Default::default()
    })
}

fn exec_declaration(description: &str, grammar: &str) -> Value {
    json!({"type": "namespace", "name": "functions", "description": "",
        "tools": [{"type": "custom", "name": "exec", "description": description,
            "format": {"type": "grammar", "syntax": "lark", "definition": grammar}}]})
}

#[test]
fn snapshots_catalog_transitions() {
    use PreviousSectionState::Absent;
    use PreviousSectionState::Known;

    let search = json!({"type": "tool_search", "execution": "client",
        "description": "Search tools.",
        "parameters": {"type": "object", "properties": {}}});
    let web = json!({"type": "web_search", "external_web_access": true});
    let original = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![search.clone()],
        /*metrics*/ None,
    )
    .unwrap();
    let mut changed = search;
    changed["parameters"]["properties"] = json!({"query": {"type": "string"}});
    let updated = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![changed, web.clone()],
        /*metrics*/ None,
    )
    .unwrap();
    let only_web = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![web],
        /*metrics*/ None,
    )
    .unwrap();
    let empty = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        Vec::new(),
        /*metrics*/ None,
    )
    .unwrap();

    insta::assert_snapshot!(render_section_cases(&[
        (Absent, Known(&original)),
        (Known(&original), Known(&original)),
        (Known(&original), Known(&updated)),
        (Known(&updated), Known(&only_web)),
        (Known(&only_web), Known(&empty)),
        (Known(&empty), Known(&original)),
    ]));
}

#[tokio::test]
async fn snapshots_namespace_transitions() {
    use PreviousSectionState::Absent;
    use PreviousSectionState::Known;

    let metrics = MetricsClient::new(
        MetricsConfig::in_memory(
            "test",
            "tool-updates",
            env!("CARGO_PKG_VERSION"),
            InMemoryMetricExporter::default(),
        )
        .with_runtime_reader(),
    )
    .unwrap();
    let telemetry = from_session_telemetry(
        SessionTelemetry::new(
            ThreadId::new(),
            "test-model",
            "test-model",
            /*account_id*/ None,
            /*account_email*/ None,
            /*auth_mode*/ None,
            "test".to_string(),
            /*log_user_prompts*/ false,
            "test".to_string(),
            SessionSource::Cli,
        )
        .with_metrics_without_metadata_tags(metrics.clone()),
    );
    let original = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![
            namespace(
                "functions",
                vec![
                    declaration("unchanged"),
                    declaration("removed"),
                    declaration("changed"),
                ],
            ),
            namespace("other", vec![declaration("lookup")]),
        ],
        Some(Arc::clone(&telemetry)),
    )
    .unwrap();
    let mut changed = declaration("changed");
    changed["parameters"]["properties"] = json!({"query": {"type": "string"}});
    let updated = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![
            namespace(
                "functions",
                vec![declaration("unchanged"), changed, declaration("added")],
            ),
            namespace("other", vec![declaration("lookup")]),
        ],
        Some(Arc::clone(&telemetry)),
    )
    .unwrap();
    let mut only_other = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![namespace("other", vec![declaration("lookup")])],
        Some(Arc::clone(&telemetry)),
    )
    .unwrap();
    let only_functions = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![namespace("functions", vec![declaration("unchanged")])],
        Some(Arc::clone(&telemetry)),
    )
    .unwrap();
    let mut empty = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        Vec::new(),
        Some(Arc::clone(&telemetry)),
    )
    .unwrap();
    let restored = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![namespace(
            "functions",
            vec![declaration("unchanged"), declaration("restored")],
        )],
        Some(Arc::clone(&telemetry)),
    )
    .unwrap();

    insta::assert_snapshot!(render_section_cases(&[
        (Absent, Known(&original)),
        (Known(&original), Known(&original)),
        (Known(&original), Known(&updated)),
        (Known(&updated), Known(&only_other)),
        (Known(&only_other), Known(&original)),
        // A whole namespace and individual members can disappear in the same update.
        (Known(&updated), Known(&only_functions)),
        (Known(&updated), Known(&empty)),
        // An empty catalog is known state; do not repeat its removal notice.
        (Known(&empty), Known(&empty)),
        // Restoration declares both an old member and one that has never been available.
        (Known(&empty), Known(&restored)),
    ]));

    // A name-only round trip counts the same additions and removals as full declarations.
    let (before, initial) = only_other.render_diff(Absent);
    let history = merge_world_state_updates(initial);
    empty.prepare_direct_tool_namespace_updates(/*previous*/ None, std::iter::empty());
    let withdrawn = empty.render_diff(Known(&before.unwrap())).0.unwrap();
    let mut baseline = WorldStateSnapshot::default();
    baseline.insert_section(TopLevelToolsState::ID, json!(withdrawn));
    only_other.prepare_direct_tool_namespace_updates(Some(&baseline), history.iter());
    let (_, updates) = only_other.render_diff(Known(&withdrawn));
    assert_eq!(
        merge_world_state_updates(updates),
        vec![restored_notice(
            "<tools>\nRestored direct tool namespaces (call directly again):\n- other\n</tools>",
        )]
    );

    // Host policy can allow wait before it allows exec. The empty exec catalog
    // remains a known baseline even if a direct namespace was withdrawn.
    let exec_state = |definitions| {
        TopLevelToolsState::new(
            /*messages*/ Default::default(),
            definitions,
            Some(Arc::clone(&telemetry)),
        )
        .unwrap()
        .with_incremental_exec_tools(Some(make_exec_definitions(Vec::new())))
    };
    let exec = exec_declaration("Execute tools.", "grammar");
    let mut visible = exec.clone();
    visible["tools"]
        .as_array_mut()
        .unwrap()
        .push(declaration("wait"));
    let mut hidden = visible.clone();
    hidden["tools"].as_array_mut().unwrap().remove(0);
    let mut waiting = exec_state(vec![hidden.clone()]);
    let mut ready = exec_state(vec![visible.clone()]);
    let baseline = waiting.render_diff(Absent).0.unwrap();
    let expected = vec![
        ContextualUserFragment::into(IncrementalToolsUpdate(
            ready.messages.tool_update_hint.as_cow(),
        )),
        item(vec![exec]),
    ];
    assert_eq!(
        merge_world_state_updates(ready.render_diff(Known(&baseline)).1),
        expected
    );

    let before = exec_state(vec![
        hidden,
        namespace("other", vec![declaration("lookup")]),
    ])
    .render_diff(Absent)
    .0
    .unwrap();
    waiting.prepare_direct_tool_namespace_updates(/*previous*/ None, std::iter::empty());
    let checkpoint = json!(waiting.render_diff(Known(&before)).0.unwrap());
    assert!(checkpoint[WITHDRAWN_NAMESPACES_KEY]["other"].is_string());
    let restored = serde_json::from_value(checkpoint).unwrap();
    ready.prepare_direct_tool_namespace_updates(/*previous*/ None, std::iter::empty());
    let (current, updates) = ready.render_diff(Known(&restored));
    assert_eq!(merge_world_state_updates(updates), expected);
    assert!(ready.render_diff(Known(&current.unwrap())).1.is_empty());

    // A withdrawal without a granular baseline must not force a second full declaration.
    let mut whole = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![visible],
        /*metrics*/ None,
    )
    .unwrap();
    whole.prepare_direct_tool_namespace_updates(/*previous*/ None, std::iter::empty());
    let checkpoint = json!(whole.render_diff(Known(&before)).0.unwrap());
    let restored = serde_json::from_value(checkpoint).unwrap();
    assert!(ready.render_diff(Known(&restored)).1.is_empty());

    let snapshot = metrics.snapshot().unwrap();
    let counter = snapshot
        .scope_metrics()
        .flat_map(ScopeMetrics::metrics)
        .find(|metric| metric.name() == TOOL_INCREMENTAL_UPDATES_METRIC)
        .expect("tool update counter");
    let AggregatedMetrics::U64(MetricData::Sum(sum)) = counter.data() else {
        panic!("tool updates must be a counter");
    };
    let counts = sum
        .data_points()
        .map(|point| {
            let tags = point
                .attributes()
                .map(|attribute| (attribute.key.as_str(), attribute.value.as_str().to_string()))
                .collect::<BTreeMap<_, _>>();
            assert_eq!(tags.len(), 2);
            (
                (tags["action"].clone(), tags["tool"].clone()),
                point.value(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    // Initial/full snapshots and unchanged catalogs contribute nothing; namespace
    // headers do not count, and removing a whole namespace counts each member.
    assert_eq!(
        counts,
        [
            ("added", "functions.added", 1),
            ("added", "functions.changed", 1),
            ("added", "functions.exec", 2),
            ("added", "functions.removed", 1),
            ("added", "functions.restored", 1),
            ("added", "functions.unchanged", 2),
            ("added", "other.lookup", 1),
            ("removed", "functions.added", 3),
            ("removed", "functions.changed", 3),
            ("removed", "functions.removed", 1),
            ("removed", "functions.unchanged", 2),
            ("removed", "other.lookup", 4),
            ("schema_changed", "functions.changed", 1),
        ]
        .into_iter()
        .map(|(action, tool, count)| ((action.to_string(), tool.to_string()), count))
        .collect()
    );
    let histogram = snapshot
        .scope_metrics()
        .flat_map(ScopeMetrics::metrics)
        .find(|metric| metric.name() == TOOL_SPEC_DESCRIPTION_BYTES_METRIC)
        .expect("tool description byte histogram");
    let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = histogram.data() else {
        panic!("tool description bytes must be a histogram");
    };
    assert_eq!(
        histogram
            .data_points()
            .map(|point| (
                point
                    .attributes()
                    .map(|tag| (tag.key.as_str(), tag.value.to_string()))
                    .collect::<Vec<_>>(),
                point.count(),
                point.sum(),
            ))
            .collect::<Vec<_>>(),
        vec![(
            vec![("tool", "functions.changed".to_string())],
            1,
            "Look up a value.".len() as f64
        )],
    );
    // Granular exec entries have separate metrics; full catalogs never count as entry deltas.
    let [exec_original, exec_updated] = [
        [
            ("Tool: tools.a", "Original a."),
            ("Tool: tools.b", "Original b."),
            ("Namespace instructions: example", "Original guidance."),
        ],
        [
            ("Tool: tools.a", "Updated a: é."),
            ("Tool: tools.c", "Added c."),
            ("Namespace instructions: example", "Updated guidance."),
        ],
    ]
    .map(|entries| {
        TopLevelToolsState::new(
            /*messages*/ Default::default(),
            vec![exec_declaration("Full exec catalog.", "grammar")],
            Some(Arc::clone(&telemetry)),
        )
        .unwrap()
        .with_incremental_exec_tools(Some(make_exec_definitions(
            entries
                .into_iter()
                .map(|(key, description)| ExecDefinition {
                    key: key.to_string(),
                    description: description.to_string(),
                })
                .collect(),
        )))
    });
    let initial = exec_original.render_diff(Absent).0.unwrap();
    let (updated, updates) = exec_updated.render_diff(Known(&initial));
    let rendered = merge_world_state_updates(updates);
    let ResponseItem::Message { content, .. } = &rendered[0] else {
        panic!("exec update must be a message");
    };
    let ContentItem::InputText { text } = &content[0] else {
        panic!("exec update must contain text");
    };
    let update_bytes = text.len();
    let hidden = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        Vec::new(),
        Some(telemetry),
    )
    .unwrap()
    .with_incremental_exec_tools(/*exec_definitions*/ None);
    let hidden = hidden.render_diff(Known(&updated.unwrap())).0.unwrap();
    // Returning to the original catalog sends a full declaration and withdraws c.
    let restored = exec_original.render_diff(Known(&hidden)).0.unwrap();
    assert!(exec_original.render_diff(Known(&restored)).1.is_empty());

    let snapshot = metrics.snapshot().unwrap();
    let counter = snapshot
        .scope_metrics()
        .flat_map(ScopeMetrics::metrics)
        .find(|metric| metric.name() == EXEC_TOOL_ENTRY_UPDATES_METRIC)
        .expect("exec entry update counter");
    let AggregatedMetrics::U64(MetricData::Sum(sum)) = counter.data() else {
        panic!("exec entry updates must be a counter");
    };
    assert_eq!(
        sum.data_points()
            .map(|point| {
                let tags = point
                    .attributes()
                    .map(|tag| (tag.key.as_str(), tag.value.to_string()))
                    .collect::<BTreeMap<_, _>>();
                assert_eq!(tags.len(), 1);
                (tags["action"].clone(), point.value())
            })
            .collect::<BTreeMap<_, _>>(),
        [
            ("added".to_string(), 1),
            ("schema_changed".to_string(), 2),
            ("removed".to_string(), 2),
        ]
        .into_iter()
        .collect(),
    );
    let histogram = snapshot
        .scope_metrics()
        .flat_map(ScopeMetrics::metrics)
        .find(|metric| metric.name() == EXEC_TOOL_UPDATE_BYTES_METRIC)
        .expect("exec update byte histogram");
    let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = histogram.data() else {
        panic!("exec update bytes must be a histogram");
    };
    assert_eq!(
        histogram
            .data_points()
            .map(|point| (point.attributes().count(), point.count(), point.sum()))
            .collect::<Vec<_>>(),
        vec![(0, 1, update_bytes as f64)],
    );
    metrics.shutdown().unwrap();
}

#[test]
fn initial_catalog_preserves_order_and_unchanged_catalog_emits_nothing() {
    let definitions = vec![
        namespace("zebra", vec![declaration("lookup")]),
        namespace("alpha", vec![declaration("lookup")]),
        namespace("exec", vec![declaration("lookup")]),
    ];
    let state = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        definitions.clone(),
        /*metrics*/ None,
    )
    .unwrap();
    let (snapshot, updates) = state.render_diff(PreviousSectionState::Absent);
    assert_eq!(
        merge_world_state_updates(updates),
        vec![item(definitions.clone())]
    );
    let (_, updates) = state.render_diff(PreviousSectionState::Unknown);
    assert_eq!(
        merge_world_state_updates(updates),
        vec![item(definitions.clone())]
    );
    let snapshot = snapshot.unwrap();
    let saved = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(
        saved
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec![
            "alpha",
            "alpha.lookup",
            "exec",
            "exec.lookup",
            "zebra",
            "zebra.lookup"
        ]
    );
    let snapshot: TopLevelToolsSnapshot = serde_json::from_value(saved).unwrap();
    let (unchanged_snapshot, updates) = state.render_diff(PreviousSectionState::Known(&snapshot));
    assert_eq!(unchanged_snapshot, Some(snapshot.clone()));
    assert!(updates.is_empty());

    let reworded = TopLevelToolsState::new(
        ResolvedIncrementalToolMessages {
            tool_update_hint: "New wording".into(),
            removed_tools_header: "Removed".into(),
            ..Default::default()
        },
        definitions,
        /*metrics*/ None,
    )
    .unwrap();
    let (reworded_snapshot, updates) = reworded.render_diff(PreviousSectionState::Known(&snapshot));
    assert_eq!(reworded_snapshot, Some(snapshot));
    assert!(updates.is_empty());
}

#[test]
fn empty_catalog_is_persisted_and_can_add_tools_again() {
    let definitions = vec![namespace("functions", vec![declaration("lookup")])];
    let original = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        definitions.clone(),
        /*metrics*/ None,
    )
    .unwrap();
    let previous = original
        .render_diff(PreviousSectionState::Absent)
        .0
        .unwrap();
    let empty = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        Vec::new(),
        /*metrics*/ None,
    )
    .unwrap();
    let (snapshot, updates) = empty.render_diff(PreviousSectionState::Known(&previous));
    assert_eq!(
        snapshot,
        Some(TopLevelToolsSnapshot::ToolsOnly(BTreeMap::new()))
    );
    assert_eq!(
        merge_world_state_updates(updates),
        vec![ContextualUserFragment::into(RemovedTools {
            messages: Default::default(),
            namespaces: vec!["functions".to_string()],
            ..Default::default()
        })]
    );
    let (_, updates) = original.render_diff(PreviousSectionState::Known(&snapshot.unwrap()));
    assert_eq!(
        merge_world_state_updates(updates),
        vec![
            ContextualUserFragment::into(IncrementalToolsUpdate(
                ResolvedIncrementalToolMessages::default()
                    .tool_update_hint
                    .as_cow()
            )),
            item(definitions),
        ]
    );
}

#[test]
fn namespace_diff_contains_only_changed_and_added_tools() {
    let original = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![
            namespace(
                "functions",
                vec![
                    declaration("changed"),
                    declaration("unchanged"),
                    declaration("removed"),
                ],
            ),
            namespace("other", vec![declaration("changed")]),
        ],
        /*metrics*/ None,
    )
    .unwrap();
    let snapshot = original
        .render_diff(PreviousSectionState::Absent)
        .0
        .unwrap();
    let mut changed = declaration("changed");
    changed["parameters"]["properties"] = json!({"query": {"type": "string"}});
    let added = declaration("added");
    let current = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![
            namespace(
                "functions",
                vec![changed.clone(), declaration("unchanged"), added.clone()],
            ),
            namespace("other", vec![declaration("changed")]),
        ],
        /*metrics*/ None,
    )
    .unwrap();
    let (snapshot, updates) = current.render_diff(PreviousSectionState::Known(&snapshot));
    let expected = namespace("functions", vec![changed, added]);
    assert_eq!(
        merge_world_state_updates(updates),
        vec![
            ContextualUserFragment::into(IncrementalToolsUpdate(
                ResolvedIncrementalToolMessages::default()
                    .tool_update_hint
                    .as_cow()
            )),
            item(vec![expected]),
            ContextualUserFragment::into(RemovedTools {
                messages: Default::default(),
                tools: vec!["functions.removed".to_string()],
                ..Default::default()
            }),
        ]
    );
    assert!(
        current
            .render_diff(PreviousSectionState::Known(&snapshot.unwrap()))
            .1
            .is_empty()
    );
}

#[test]
fn name_only_return_requires_the_latest_retained_declaration_for_each_namespace() {
    let books = namespace("books", vec![declaration("read")]);
    let maps = namespace("maps", vec![declaration("locate")]);
    let mut title = declaration("title");
    title["description"] = json!("Show the revised title.");
    let revised = namespace("library", vec![title.clone(), declaration("notes")]);
    let partial = namespace("library", vec![title]);
    let initial_library = namespace("library", vec![declaration("title"), declaration("notes")]);
    let state = |definitions| {
        TopLevelToolsState::new(
            /*messages*/ Default::default(),
            definitions,
            /*metrics*/ None,
        )
        .unwrap()
    };
    let mut returning = state(vec![books.clone(), maps.clone(), partial.clone()]);
    let before = state(vec![books.clone(), maps.clone(), revised])
        .render_diff(PreviousSectionState::Absent)
        .0
        .unwrap();
    let mut empty = state(Vec::new());
    empty.prepare_direct_tool_namespace_updates(/*previous*/ None, std::iter::empty());
    let withdrawn = empty
        .render_diff(PreviousSectionState::Known(&before))
        .0
        .unwrap();
    let mut baseline = WorldStateSnapshot::default();
    baseline.insert_section(TopLevelToolsState::ID, json!(withdrawn));

    // The latest library delta exactly matches the returning subset, but notes was
    // also active at withdrawal. A search supersedes books. Only maps can return by name.
    let history = [
        item(vec![books.clone(), maps, initial_library]),
        item(vec![partial.clone()]),
        ResponseItem::ToolSearchOutput {
            id: None,
            call_id: Some("find-books".into()),
            status: "completed".into(),
            execution: "client".into(),
            tools: vec![namespace("books", vec![declaration("borrow")])],
            internal_chat_message_metadata_passthrough: None,
        },
    ];
    returning.prepare_direct_tool_namespace_updates(Some(&baseline), history.iter());
    let (_, updates) = returning.render_diff(PreviousSectionState::Known(&withdrawn));
    let (prefix, remaining) = super::super::split_prefix_updates(updates);
    assert_eq!(
        prefix,
        vec![
            ContextualUserFragment::into(IncrementalToolsUpdate(
                returning.messages.tool_update_hint.as_cow()
            )),
            item(vec![books, partial]),
            restored_notice(
                "<tools>\nRestored direct tool namespaces (call directly again):\n- maps\n</tools>",
            ),
        ]
    );
    assert!(remaining.is_empty());
}

#[test]
fn new_namespaces_share_one_notice_before_their_declarations() {
    let original = namespace("original", vec![declaration("lookup")]);
    let state = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![original.clone()],
        /*metrics*/ None,
    )
    .unwrap();
    let previous = state.render_diff(PreviousSectionState::Absent).0.unwrap();
    let additions = vec![
        namespace("second", vec![declaration("lookup")]),
        namespace("third", vec![declaration("lookup")]),
    ];
    let mut state = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        std::iter::once(original).chain(additions.clone()).collect(),
        /*metrics*/ None,
    )
    .unwrap();
    let (snapshot, updates) = state.render_diff(PreviousSectionState::Known(&previous));
    let (prefix, remaining) = super::super::split_prefix_updates(updates);
    assert_eq!(
        prefix,
        vec![
            ContextualUserFragment::into(IncrementalToolsUpdate(
                ResolvedIncrementalToolMessages::default()
                    .tool_update_hint
                    .as_cow()
            )),
            item(additions.clone()),
        ]
    );
    assert!(remaining.is_empty());
    state.messages.tool_update_hint = "".into();
    let (_, updates) = state.render_diff(PreviousSectionState::Known(&previous));
    let (prefix, remaining) = super::super::split_prefix_updates(updates);
    assert_eq!(prefix, vec![item(additions)]);
    assert!(remaining.is_empty());
    assert!(
        state
            .render_diff(PreviousSectionState::Known(&snapshot.unwrap()))
            .1
            .is_empty()
    );
}

#[test_case::test_case(
    None,
    "Updated namespace guidance.",
    "Updated instructions for the functions namespace:\nUpdated namespace guidance."
)]
#[test_case::test_case(
    Some(("Catalog {name}: ", "Cleared {name}.")),
    "Literal {name} and {instructions}.",
    "Catalog functions: Literal {name} and {instructions}."
)]
#[test_case::test_case(
    Some(("", "Cleared {name}.")),
    "Runtime instructions.",
    "Runtime instructions."
)]
#[test_case::test_case(
    Some(("Catalog {name}: ", "Cleared {name}.")),
    "",
    "Cleared functions."
)]
#[test_case::test_case(Some(("Catalog {name}: ", "")), "", "")]
fn namespace_description_change_does_not_repeat_unchanged_tools(
    wording: Option<(&str, &str)>,
    instructions: &str,
    expected: &str,
) {
    let original = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![namespace("functions", vec![declaration("lookup")])],
        /*metrics*/ None,
    )
    .unwrap();
    let snapshot = original
        .render_diff(PreviousSectionState::Absent)
        .0
        .unwrap();
    let mut updated = namespace("functions", vec![declaration("lookup")]);
    updated["description"] = json!(instructions);
    let mut messages = ResolvedIncrementalToolMessages::default();
    if let Some((prefix, cleared_template)) = wording {
        messages.namespace_instructions_prefix = prefix.into();
        messages.namespace_instructions_cleared = cleared_template.into();
    }
    let current = TopLevelToolsState::new(messages, vec![updated], /*metrics*/ None).unwrap();
    let (snapshot, updates) = current.render_diff(PreviousSectionState::Known(&snapshot));
    assert_eq!(
        merge_world_state_updates(updates),
        if expected.is_empty() {
            Vec::new()
        } else {
            vec![ContextualUserFragment::into(
                DeveloperInstructions::new(expected).with_metadata(
                    codex_protocol::models::ContentItemMetadata::tool(Some(
                        codex_protocol::models::ContentItemNamespace::Functions,
                    )),
                ),
            )]
        }
    );
    assert!(
        current
            .render_diff(PreviousSectionState::Known(&snapshot.unwrap()))
            .1
            .is_empty()
    );
}

#[test]
fn tool_type_change_keeps_the_callable_name_available() {
    let original = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![namespace(
            "functions",
            vec![declaration("lookup"), declaration("removed")],
        )],
        /*metrics*/ None,
    )
    .unwrap();
    let snapshot = original
        .render_diff(PreviousSectionState::Absent)
        .0
        .unwrap();
    let custom = json!({"type": "custom", "name": "lookup", "description": "Look up a value.",
        "format": {"type": "text"}});
    let updated = namespace("functions", vec![custom]);
    let current = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![updated.clone()],
        /*metrics*/ None,
    )
    .unwrap();
    let (_, updates) = current.render_diff(PreviousSectionState::Known(&snapshot));
    assert_eq!(
        merge_world_state_updates(updates),
        vec![
            ContextualUserFragment::into(IncrementalToolsUpdate(
                ResolvedIncrementalToolMessages::default()
                    .tool_update_hint
                    .as_cow()
            )),
            item(vec![updated]),
            ContextualUserFragment::into(RemovedTools {
                messages: Default::default(),
                tools: vec!["functions.removed".to_string()],
                ..Default::default()
            }),
        ]
    );
}

#[test]
fn namespace_removals_emit_one_notice() {
    let original = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![
            namespace(
                "functions",
                vec![
                    declaration("lookup"),
                    declaration("removed"),
                    declaration("also_removed"),
                ],
            ),
            namespace("function", vec![declaration("lookup")]),
            namespace("other", vec![declaration("lookup")]),
            json!({"type": "web_search"}),
        ],
        /*metrics*/ None,
    )
    .unwrap();
    let snapshot = original
        .render_diff(PreviousSectionState::Absent)
        .0
        .unwrap();
    let current = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![namespace("functions", vec![declaration("lookup")])],
        /*metrics*/ None,
    )
    .unwrap();
    let (_, updates) = current.render_diff(PreviousSectionState::Known(&snapshot));
    assert_eq!(
        merge_world_state_updates(updates),
        vec![ContextualUserFragment::into(RemovedTools {
            messages: Default::default(),
            namespaces: vec!["function".to_string(), "other".to_string()],
            tools: vec![
                "functions.also_removed".to_string(),
                "functions.removed".to_string(),
                "web_search".to_string(),
            ],
            ..Default::default()
        })]
    );
}

#[test]
fn namespace_replaced_by_builtin_keeps_the_replacement_available() {
    let original = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![namespace("web_search", vec![declaration("lookup")])],
        /*metrics*/ None,
    )
    .unwrap();
    let snapshot = original
        .render_diff(PreviousSectionState::Absent)
        .0
        .unwrap();
    let replacement = json!({"type": "web_search"});
    let current = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![replacement.clone()],
        /*metrics*/ None,
    )
    .unwrap();
    let (_, updates) = current.render_diff(PreviousSectionState::Known(&snapshot));
    assert_eq!(
        merge_world_state_updates(updates),
        vec![
            item(vec![replacement]),
            ContextualUserFragment::into(RemovedTools {
                messages: Default::default(),
                tools: vec!["web_search.lookup".to_string()],
                ..Default::default()
            }),
        ],
    );
}

#[test]
fn resumed_exec_refreshes_only_when_the_catalog_format_changes() {
    let build = |format| {
        let (description, definitions) =
            codex_code_mode::build_exec_tool_description_and_definitions(
                &[],
                &[],
                &BTreeMap::new(),
                codex_code_mode::DEFAULT_EXEC_YIELD_TIME_MS,
                /*code_mode_only*/ true,
                codex_code_mode::ImageDetailVisibility::Visible,
                codex_code_mode::DeferredToolDiscovery::Catalog,
                /*incremental_exec_enabled*/ true,
                format,
                codex_code_mode::SchemaComposition::Legacy,
                /*messages*/ None,
            );
        let declaration = exec_declaration(&description, "grammar");
        let state = TopLevelToolsState::new(
            /*messages*/ Default::default(),
            vec![declaration.clone()],
            /*metrics*/ None,
        )
        .unwrap()
        .with_incremental_exec_tools(Some(Arc::new(definitions)));
        (state, declaration)
    };

    let formats = [ToolCatalogFormat::Legacy, ToolCatalogFormat::Structured];
    for before in formats {
        let (original, _) = build(before);
        let snapshot = original
            .render_diff(PreviousSectionState::Absent)
            .0
            .unwrap();
        let restored: TopLevelToolsSnapshot =
            serde_json::from_value(serde_json::to_value(snapshot).unwrap()).unwrap();
        for after in formats {
            let (resumed, declaration) = build(after);
            let (next, updates) = resumed.render_diff(PreviousSectionState::Known(&restored));
            let expected = if before == after {
                Vec::new()
            } else {
                vec![
                    ContextualUserFragment::into(IncrementalToolsUpdate(
                        ResolvedIncrementalToolMessages::default()
                            .tool_update_hint
                            .as_cow(),
                    )),
                    item(vec![declaration]),
                ]
            };
            assert_eq!(
                merge_world_state_updates(updates),
                expected,
                "{before:?} -> {after:?}"
            );
            assert!(
                resumed
                    .render_diff(PreviousSectionState::Known(&next.unwrap()))
                    .1
                    .is_empty()
            );
        }
    }
}

#[test]
fn hidden_exec_is_not_reintroduced_and_returning_exec_restores_full_catalog() {
    let original = exec_declaration("Shared MCP Types:", "grammar");
    let exec_definitions = make_exec_definitions(vec![ExecDefinition {
        key: "Tool: tools.a".to_string(),
        description: "### a\ndeclare const tools: { a(): Promise<string> };".to_string(),
    }]);
    let current = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![original.clone()],
        /*metrics*/ None,
    )
    .unwrap()
    .with_incremental_exec_tools(Some(Arc::clone(&exec_definitions)));
    let (baseline, full) = current.render_diff(PreviousSectionState::Absent);
    assert_eq!(
        merge_world_state_updates(full),
        vec![ResponseItem::AdditionalTools {
            id: None,
            role: "developer".to_string(),
            tools: Arc::from(vec![original.clone()])
        },]
    );
    let hidden = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        Vec::new(),
        /*metrics*/ None,
    )
    .unwrap()
    .with_incremental_exec_tools(Some(exec_definitions));
    let (empty, updates) = hidden.render_diff(PreviousSectionState::Known(&baseline.unwrap()));
    assert_eq!(
        merge_world_state_updates(updates),
        vec![ContextualUserFragment::into(RemovedTools {
            namespaces: vec!["functions".to_string()],
            ..Default::default()
        })],
    );
    // Retain identities for removals on return, but require a fresh exec declaration.
    let restored: TopLevelToolsSnapshot =
        serde_json::from_value(serde_json::to_value(empty.unwrap()).unwrap()).unwrap();
    let hint = ContextualUserFragment::into(IncrementalToolsUpdate(
        ResolvedIncrementalToolMessages::default()
            .tool_update_hint
            .as_cow(),
    ));
    let namespace_instructions = ContextualUserFragment::into(
        DeveloperInstructions::new(
            "The functions namespace no longer has additional instructions.".to_string(),
        )
        .with_metadata(ContentItemMetadata::tool(Some(
            "functions".to_string().into(),
        ))),
    );
    assert_eq!(
        merge_world_state_updates(
            current
                .render_diff(PreviousSectionState::Known(&restored))
                .1
        ),
        vec![
            namespace_instructions,
            hint.clone(),
            ResponseItem::AdditionalTools {
                id: None,
                role: "developer".to_string(),
                tools: Arc::from(vec![original.clone()])
            }
        ],
    );

    // Restoring exec alongside wait shares one hint and still withdraws removed entries.
    let wait = declaration("wait");
    let mut wait_only = original.clone();
    wait_only["tools"] = json!([wait]);
    let mut with_wait = original.clone();
    with_wait["tools"].as_array_mut().unwrap().push(wait);
    let without_entries = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![with_wait],
        /*metrics*/ None,
    )
    .unwrap()
    .with_incremental_exec_tools(Some(make_exec_definitions(Vec::new())));
    assert_eq!(
        merge_world_state_updates(
            without_entries
                .render_diff(PreviousSectionState::Known(&restored))
                .1
        ),
        vec![
            hint,
            item(vec![wait_only]),
            item(vec![original]),
            ContextualUserFragment::into(RemovedExecDefinitions {
                header: ResolvedIncrementalToolMessages::default()
                    .exec_tools_removed_definitions_header,
                names: vec!["Tool: tools.a".to_string()],
            }),
        ],
    );
}

#[test_case::test_case(json!({}), None, None; "bundled")]
#[test_case::test_case(json!({"exec_tools_update_hint": null, "exec_tools_removed_definitions_header": null}), None, None; "null_fields")]
#[test_case::test_case(json!({"exec_tools_update_hint": "é".repeat(257), "exec_tools_removed_definitions_header": "Catalog removals:"}), None, Some("Catalog removals:".to_string()); "oversized_update_preserves_removal")]
#[test_case::test_case(json!({"exec_tools_update_hint": "Catalog update.", "exec_tools_removed_definitions_header": "é".repeat(257)}), Some("Catalog update.".to_string()), None; "oversized_removal_preserves_update")]
#[test_case::test_case(json!({"exec_tools_update_hint": "é".repeat(256), "exec_tools_removed_definitions_header": "🐈".repeat(128)}), Some("é".repeat(256)), Some("🐈".repeat(128)); "utf8_byte_limit")]
fn changed_and_added_entries_share_one_update_and_removed_entries_are_withdrawn(
    overrides: Value,
    expected_update_hint: Option<String>,
    expected_removal_header: Option<String>,
) {
    let definition = exec_declaration("Shared MCP Types:", "grammar");
    let original = TopLevelToolsState::new(
        /*messages*/ Default::default(),
        vec![definition.clone()],
        /*metrics*/ None,
    )
    .unwrap()
    .with_incremental_exec_tools(Some(make_exec_definitions(vec![
        ExecDefinition {
            key: "Tool: tools.a".to_string(),
            description: "### a\ndeclare const tools: { a(): Promise<string> };".to_string(),
        },
        ExecDefinition {
            key: "Tool: tools.b".to_string(),
            description: "### b\ndeclare const tools: { b(): Promise<string> };".to_string(),
        },
    ])));
    let baseline = original
        .render_diff(PreviousSectionState::Absent)
        .0
        .unwrap();

    let mut model = model_info_from_slug("test-model");
    model.model_messages =
        Some(serde_json::from_value(json!({"tools": {"incremental_tools": overrides}})).unwrap());
    let current = TopLevelToolsState::new(
        ResolvedModelMessages::from_model(&model).incremental_tools(),
        vec![definition],
        /*metrics*/ None,
    )
    .unwrap()
    .with_incremental_exec_tools(Some(make_exec_definitions(vec![
        ExecDefinition {
            key: "Tool: tools.a".to_string(),
            description:
                "### a\nChanged a.\ndeclare const tools: { a(value: number): Promise<number> };"
                    .to_string(),
        },
        ExecDefinition {
            key: "Tool: tools.c".to_string(),
            description: "### c\ndeclare const tools: { c(): Promise<boolean> };".to_string(),
        },
    ])));
    let (snapshot, updates) = current.render_diff(PreviousSectionState::Known(&baseline));
    let defaults = ResolvedIncrementalToolMessages::default();
    let expected_update_hint = expected_update_hint
        .as_deref()
        .unwrap_or(&defaults.exec_tools_update_hint);
    let expected_removal_header = expected_removal_header
        .map(Into::into)
        .unwrap_or(defaults.exec_tools_removed_definitions_header);
    assert_eq!(
        merge_world_state_updates(updates),
        vec![
            ContextualUserFragment::into(IncrementalToolsUpdate(Cow::Owned(format!(
                "{expected_update_hint}\n\n## Namespace: functions\n### a\nChanged a.\ndeclare const tools: {{ a(value: number): Promise<number> }};\n\n### c\ndeclare const tools: {{ c(): Promise<boolean> }};",
            )))),
            ContextualUserFragment::into(RemovedExecDefinitions {
                header: expected_removal_header,
                names: vec!["Tool: tools.b".to_string()],
            }),
        ]
    );
    assert!(
        current
            .render_diff(PreviousSectionState::Known(&snapshot.unwrap()))
            .1
            .is_empty()
    );
}
