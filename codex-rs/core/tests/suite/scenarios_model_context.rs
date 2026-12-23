//! Only eligible WorldState sections and deferred inputs are available to the turn-scoped getter.

use super::super::code_mode::custom_tool_output_last_non_empty_text;
use super::*;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;

fn model_context(keys: Option<Vec<String>>, mode: ToolMode) -> TestCodexBuilder {
    test_codex()
        .with_config(|config| {
            configure_scenario_catalog(config);
            config
                .features
                .enable(Feature::AdditionalContextGetter)
                .expect("enable context getter");
            config.include_environment_context = false;
        })
        .with_model_info_override("gpt-6-astra", move |model| {
            model.injected_additional_context_keys = keys;
            model.supports_search_tool = true;
            model.tool_mode = Some(mode);
        })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn additional_context_keeps_extension_sections_eager_without_client_input() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_once(&server, sse(vec![ev_completed("done")])).await;
    let home = Arc::new(TempDir::new()?);
    write_skill(
        &home.path().join("skills/outline"),
        "outline",
        "Draft a project outline",
        "List the goals and owners.",
    )?;
    let test = model_context(/*keys*/ None, ToolMode::Direct)
        .with_home(home)
        .with_extensions(skills_extensions())
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("Check the current workspace.")
        .await?;
    let request = mock.single_request();
    assert!(
        request
            .message_input_texts("developer")
            .iter()
            .any(|text| text.contains("- outline:"))
    );
    assert!(
        request
            .inputs_of_type("function_call_output")
            .iter()
            .all(|item| item["name"] != "deferred_world_state_keys")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn additional_context_keeps_core_sections_eager_without_client_input() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let lookup = |id: &str, key: &str| {
        sse(vec![
            ev_function_call_with_namespace(
                id,
                "additional_context",
                "get_additional_context",
                &json!({ "key": key }).to_string(),
            ),
            ev_completed(id),
        ])
    };
    let mock = mount_sse_sequence(
        &server,
        vec![
            lookup("read_tools", "top_level_tools"),
            lookup("read_permissions", "permissions"),
            sse(vec![ev_completed("done")]),
        ],
    )
    .await;
    let test = model_context(/*keys*/ None, ToolMode::Direct)
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("Check the current workspace.")
        .await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    let first = &requests[0];
    assert!(!first.inputs_of_type("additional_tools").is_empty());
    assert!(first.body_contains_text("<permissions instructions>"));
    assert!(
        first
            .inputs_of_type("function_call_output")
            .iter()
            .all(|item| item["name"] != "deferred_world_state_keys")
    );
    for id in ["read_tools", "read_permissions"] {
        assert_eq!(
            requests[2].function_call_output_text(id).as_deref(),
            Some("")
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn additional_context_follows_the_current_model_and_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_function_call_with_namespace(
                    "read",
                    "additional_context",
                    "get_additional_context",
                    r#"{"key":"policy"}"#,
                ),
                ev_function_call_with_namespace(
                    "listed",
                    "additional_context",
                    "get_additional_context",
                    r#"{"key":"location"}"#,
                ),
                ev_completed("lookups"),
            ]),
            sse(vec![ev_completed("first")]),
            sse(vec![ev_completed("next")]),
        ],
    )
    .await;
    let test = model_context(Some(vec!["location".into()]), ToolMode::Direct)
        .build_with_auto_env(&server)
        .await?;
    let context = BTreeMap::from([
        (
            "location".into(),
            AdditionalContextEntry::new("San Francisco".into(), AdditionalContextKind::Application),
        ),
        (
            "policy".into(),
            AdditionalContextEntry::new(
                "Hotels under $300".into(),
                AdditionalContextKind::Untrusted,
            ),
        ),
    ]);
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![text(
                "Find nearby hotels that fit my travel policy.",
            )])
            .with_additional_context(context),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.submit_text_turn("Any more options?").await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].body_contains_text("<location>San Francisco</location>"));
    assert!(requests[0].body_contains_text("<permissions instructions>"));
    assert!(!requests[0].inputs_of_type("additional_tools").is_empty());
    assert!(!requests[0].body_contains_text("Hotels under $300"));
    assert_eq!(
        requests[1].function_call_output_text("read").as_deref(),
        Some("value\nHotels under $300")
    );
    assert_eq!(
        requests[1].function_call_output_text("listed").as_deref(),
        Some("Additional context key is unavailable.")
    );
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "Location, permissions and tool declarations are eager. The policy expires at the end of the turn.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn additional_context_accepts_opaque_keys_and_duplicate_selections() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_once(&server, sse(vec![ev_completed("done")])).await;
    let test = model_context(
        Some(vec![
            "additional_context_keys".into(),
            "additional_context_keys".into(),
            "deferred_world_state_keys".into(),
        ]),
        ToolMode::Direct,
    )
    .build_with_auto_env(&server)
    .await?;
    let mut context = BTreeMap::new();
    for key in (0..40)
        .map(|i| format!("source {i}/{}", "λ".repeat(80)))
        .chain([String::new(), "automation_run".into()])
    {
        context.insert(
            key,
            AdditionalContextEntry::new("private value".into(), AdditionalContextKind::Application),
        );
    }
    let expected = context.keys().cloned().collect::<Vec<_>>();
    context.insert(
        "additional_context_keys".into(),
        AdditionalContextEntry::new("app".into(), AdditionalContextKind::Application),
    );
    // The generated list replaces an eager entry with the same key.
    context.insert(
        "deferred_world_state_keys".into(),
        AdditionalContextEntry::new("private value".into(), AdditionalContextKind::Application),
    );
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![text("Review the sources.")])
                .with_additional_context(context),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let request = mock.single_request();
    let items = request.inputs_of_type("function_call_output");
    let keys = items
        .iter()
        .find(|item| item["name"] == "deferred_world_state_keys")
        .expect("readable names");
    let index: serde_json::Value =
        serde_json::from_str(keys["output"].as_str().expect("key list"))?;
    assert_eq!(index, json!({"keys": expected}));
    assert!(request.body_contains_text("<additional_context_keys>app</additional_context_keys>"));
    assert!(!request.body_contains_text("private value"));
    Ok(())
}

#[test_case::test_case(None; "absent list")]
#[test_case::test_case(Some(Vec::new()); "empty list")]
#[tokio::test]
async fn additional_context_defers_all_keys_without_a_selection(
    keys: Option<Vec<String>>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_function_call_with_namespace(
                    "read",
                    "additional_context",
                    "get_additional_context",
                    r#"{"key":"page"}"#,
                ),
                ev_completed("lookup"),
            ]),
            sse(vec![ev_completed("done")]),
        ],
    )
    .await;
    let test = model_context(keys, ToolMode::Direct)
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![text("Read the page.")]).with_additional_context(
                BTreeMap::from([(
                    "page".into(),
                    AdditionalContextEntry::new(
                        "private value".into(),
                        AdditionalContextKind::Untrusted,
                    ),
                )]),
            ),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(!requests[0].body_contains_text("private value"));
    assert_eq!(
        requests[1].function_call_output_text("read").as_deref(),
        Some("value\nprivate value")
    );
    Ok(())
}

#[test_case::test_case(false; "page deferred")]
#[test_case::test_case(true; "all listed")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn additional_context_is_discoverable_in_code_mode(all_listed: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let script = r#"
        const getter = ALL_TOOLS.find(({name}) => name === "get_additional_context");
        text(JSON.stringify({value: await tools[getter.name]({key: "page"})}));
    "#;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_custom_tool_call("read", "exec", script),
                ev_completed("lookup"),
            ]),
            sse(vec![ev_completed("done")]),
        ],
    )
    .await;
    let keys = if all_listed {
        vec!["page".into()]
    } else {
        Vec::new()
    };
    let test = model_context(Some(keys), ToolMode::CodeModeOnly)
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![text("Read the page.")]).with_additional_context(
                BTreeMap::from([(
                    "page".into(),
                    AdditionalContextEntry::new(
                        "private_page_marker".into(),
                        AdditionalContextKind::Untrusted,
                    ),
                )]),
            ),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(!requests[0].body_contains_text("get_additional_context"));
    assert_eq!(
        requests[0].body_contains_text("private_page_marker"),
        all_listed
    );
    let indexes = requests[0]
        .inputs_of_type("function_call_output")
        .into_iter()
        .filter(|item| item["name"] == "deferred_world_state_keys")
        .collect::<Vec<_>>();
    assert_eq!(indexes.is_empty(), all_listed, "{indexes:?}");
    let result =
        custom_tool_output_last_non_empty_text(&requests[1], "read").expect("getter output");
    let expected = if all_listed {
        ""
    } else {
        "value\nprivate_page_marker"
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&result)?,
        json!({ "value": expected })
    );
    Ok(())
}

#[tracing_test::traced_test]
#[test_case::test_case(false, None, "missing_list"; "no selection while disabled")]
#[test_case::test_case(true, None, "missing_list"; "no selection while enabled")]
#[test_case::test_case(false, Some(vec![]), "unlisted"; "empty selection while disabled")]
#[test_case::test_case(false, Some(vec!["permissions".into()]), "listed"; "eager while disabled")]
#[test_case::test_case(true, Some(vec!["permissions".into()]), "listed"; "client key listed")]
#[test_case::test_case(true, Some(vec!["location".into()]), "unlisted"; "read on demand")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn additional_context_logs_catalog_coverage_without_values(
    enabled: bool,
    keys: Option<Vec<String>>,
    selection: &str,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_once(&server, sse(vec![ev_completed("done")])).await;
    let test = model_context(keys, ToolMode::Direct)
        .with_config(move |config| {
            config.apps_mcp_product_sku = Some("codex".into());
            config
                .features
                .set_enabled(Feature::AdditionalContextGetter, enabled)
                .expect("configure context getter");
        })
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .set_app_server_client_info(Some("test-client".into()), Some("1.2.3".into()))
        .await?;
    let entry = AdditionalContextEntry {
        name: Some("private_name".into()),
        kind: AdditionalContextKind::Untrusted,
        value: "é".repeat(20_001),
    };
    // A submitted key can have the same name as a protected section.
    let input = TurnInputRequest::user_input(vec![text("Check the submitted permissions.")])
        .with_additional_context(BTreeMap::from([("permissions".into(), entry)]));
    let codex_core::TurnInputSubmission::Started { turn_id, .. } =
        test.codex.start_or_steer_turn(input).await?
    else {
        panic!("expected a new turn");
    };
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let request = mock.single_request();
    let eager = !enabled || selection == "listed";
    assert!(request.body_contains_text("<permissions instructions>"));
    assert_eq!(request.body_contains_text("éééé"), eager);
    let index = request
        .inputs_of_type("function_call_output")
        .into_iter()
        .find(|item| item["name"] == "deferred_world_state_keys");
    assert_eq!(index.is_some(), !eager);
    if let Some(index) = index {
        let output = index["output"].as_str().expect("key index text");
        let index: serde_json::Value = serde_json::from_str(output)?;
        assert_eq!(index, json!({"keys": ["permissions"]}));
    }

    let logs = String::from_utf8(
        tracing_test::internal::global_buf()
            .lock()
            .expect("test log buffer is not poisoned")
            .clone(),
    )?;
    let thread = test.session_configured.thread_id.to_string();
    let (safe, events): (Vec<_>, Vec<_>) = logs
        .lines()
        .filter(|line| line.contains("codex.additional_context_key") && line.contains(&thread))
        .partition(|line| line.contains("codex_otel.trace_safe:"));
    // The submitted "permissions" key collides with a protected section. Only the section
    // may cross the operational boundary, with its own rendered size.
    assert!(safe.iter().any(|line| {
        line.contains(&format!(r#"turn_id="{turn_id}""#))
            && line.contains(r#"key="permissions""#)
            && line.contains("can_defer=false")
            && line.contains(&format!(r#"catalog_membership="{selection}""#))
            && line.contains(r#"delivery="eager""#)
    }));
    for line in safe {
        let (_, fields) = line
            .split_once("codex_otel.trace_safe:")
            .expect("trace-safe event");
        assert!(fields.contains(r#"key_source="world_state""#));
        assert!(fields.contains(&format!("getter_enabled={enabled}")));
        assert!(fields.contains("byte_count="));
        assert!(!fields.contains("byte_count=40002"));
        assert!(fields.contains(&format!("thread_id={thread}")));
        assert!(fields.contains(r#"product_sku="codex""#));
        assert!(!fields.contains("user_id="));
        assert!(!fields.contains("request_id="));
        assert!(!fields.contains("private_name"));
        assert!(!fields.contains('é'));
        assert!(!fields.contains("conversation.id"));
        assert!(!fields.contains("turn.id"));
        assert!(!fields.contains("user."));
    }
    assert!(
        events
            .iter()
            .all(|line| line.contains("codex_otel.log_only:"))
    );
    let submitted = events
        .iter()
        .filter(|line| line.contains(r#"key_source="additional_context""#))
        .collect::<Vec<_>>();
    assert_eq!(submitted.len(), 1);
    assert!(submitted[0].contains(r#"key="permissions""#));
    assert!(submitted[0].contains("can_defer=true"));
    assert!(submitted[0].contains("value_bytes=40002"));

    let sections = events
        .iter()
        .filter(|line| line.contains(r#"key_source="world_state""#))
        .collect::<Vec<_>>();
    for key in [
        "top_level_tools",
        "permissions",
        "deferred_world_state_keys",
    ] {
        assert!(sections.iter().any(|line| {
            line.contains(&format!(r#"key="{key}""#)) && line.contains("can_defer=false")
        }));
    }
    assert!(sections.iter().all(|line| !line.contains("value_bytes=")));
    for event in events {
        if event.contains(r#"key="permissions""#) {
            assert!(event.contains(&format!(r#"selection="{selection}""#)));
        }
        assert!(event.contains("slug=gpt-6-astra"));
        assert!(event.contains(r#"client_name="test-client""#));
        assert!(event.contains(r#"client_version="1.2.3""#));
        assert!(event.contains(&format!("getter_enabled={enabled}")));
        assert!(!event.contains("private_name"));
        assert!(!event.contains('é'));
        assert!(!event.contains("user.email"));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn additional_context_recovers_read_and_unread_values() -> Result<()> {
    use core_test_support::responses::mount_response_sequence;
    use core_test_support::responses::sse_response;

    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let read = |id: &str, key: &str| {
        ev_function_call_with_namespace(
            id,
            "additional_context",
            "get_additional_context",
            &json!({"key": key}).to_string(),
        )
    };
    let mock = mount_response_sequence(
        &server,
        vec![
            sse_response(sse(vec![read("first", "one"), ev_completed("lookup")])),
            sse_response(sse(vec![ev_completed("pending")]))
                .set_delay(Duration::from_secs(/*secs*/ 60)),
            sse_response(sse(vec![
                read("again", "one"),
                read("new", "two"),
                ev_completed("recovered"),
            ])),
            sse_response(sse(vec![ev_completed("done")])),
        ],
    )
    .await;
    let builder = || model_context(/*keys*/ None, ToolMode::Direct);
    let test = builder().build_with_auto_env(&server).await?;
    let entry =
        |value: &str| AdditionalContextEntry::new(value.into(), AdditionalContextKind::Untrusted);
    let input = TurnInputRequest::user_input(vec![text("Read both keys.")])
        .with_additional_context(BTreeMap::from([
            ("one".into(), entry("already read")),
            ("two".into(), entry("unread value")),
        ]));
    test.codex.start_or_steer_turn(input).await?;
    let pending = tokio::time::timeout(
        Duration::from_secs(/*secs*/ 10),
        mock.wait_for_request(/*index*/ 1),
    )
    .await?;
    assert_eq!(
        pending.function_call_output_text("first").as_deref(),
        Some("value\nalready read")
    );
    let codex_core::SuspendTurnOutcome::Suspended { turn_id } =
        test.codex.suspend_turn_and_shutdown().await?
    else {
        anyhow::bail!("expected a suspended turn");
    };

    let mut replacement = builder();
    if let Some(url) = test.executor_environment().exec_server_url() {
        replacement = replacement.with_exec_server_url(url);
    }
    let resumed = replacement
        .resume(
            &server,
            Arc::clone(&test.home),
            test.codex.rollout_path().expect("rollout"),
        )
        .await?;
    resumed
        .codex
        .recover_turn_if_idle(codex_core::RecoverTurnRequest {
            turn_id,
            thread_settings: Default::default(),
            trace: None,
            prompt_cache_ttl: None,
            cyber_access_program: None,
        })
        .await?;
    core_test_support::wait_for_successful_turn(&resumed.codex).await;
    let requests = mock.requests();
    assert!(!requests[2].body_contains_text("unread value"));
    assert_eq!(
        requests[3].function_call_output_text("new").as_deref(),
        Some("value\nunread value")
    );
    assert_eq!(
        requests[3].function_call_output_text("again").as_deref(),
        Some("value\nalready read")
    );
    Ok(())
}
