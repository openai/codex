//! Only eligible WorldState sections and deferred inputs are available to the turn-scoped getter.

use super::super::code_mode::custom_tool_output_last_non_empty_text;
use super::*;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;

fn model_context(mode: ToolMode) -> TestCodexBuilder {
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
    let test = model_context(ToolMode::Direct)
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
    let test = model_context(ToolMode::Direct)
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
                    "read_location",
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
    let test = model_context(ToolMode::Direct)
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
    assert!(!requests[0].body_contains_text("San Francisco"));
    assert!(!requests[0].body_contains_text("Hotels under $300"));
    assert_eq!(
        requests[1].function_call_output_text("read").as_deref(),
        Some("value\nHotels under $300")
    );
    assert_eq!(
        requests[1]
            .function_call_output_text("read_location")
            .as_deref(),
        Some("value\nSan Francisco")
    );
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "Location and policy are read on demand and expire at the end of the turn.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn additional_context_is_discoverable_in_code_mode() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let script = r#"
        const getter = ALL_TOOLS.find(({name}) => name === "get_additional_context");
        text(await tools[getter.name]({key: "page"}));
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
    let test = model_context(ToolMode::CodeModeOnly)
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
    assert!(!requests[0].body_contains_text("private_page_marker"));
    assert_eq!(
        custom_tool_output_last_non_empty_text(&requests[1], "read").as_deref(),
        Some("value\nprivate_page_marker")
    );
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
    let builder = || model_context(ToolMode::Direct);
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
