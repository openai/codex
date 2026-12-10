//! Model-visible context for standalone web search.

use super::*;
use codex_api::SEARCH_MCP_CONTEXT_KEY;
use codex_protocol::config_types::WebSearchMode;
use core_test_support::apps_test_server::AppsTestServer;
use core_test_support::apps_test_server::recorded_apps_tool_calls;
use core_test_support::runtime_auth::PROBE_SERVER;
use core_test_support::runtime_auth::run_harness_through_proxy;
use pretty_assertions::assert_eq;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_partial_json;
use wiremock::matchers::method;
use wiremock::matchers::path;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn literature_search_and_open() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let search =
        json!({"literature_search_query": [{"q": "FlashAttention-2", "domains": ["arxiv.org"]}]});
    let open = json!({"open": [{"ref_id": "turn0academia0"}]});
    for (commands, output) in [
        (&search, "[turn0academia0] FlashAttention-2 by Tri Dao"),
        (
            &open,
            "FlashAttention-2 reports a 2x speedup over FlashAttention.",
        ),
    ] {
        Mock::given(method("POST"))
            .and(path("/v1/alpha/search"))
            .and(body_partial_json(json!({"commands": commands})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"output": output})))
            .expect(1)
            .mount(&server)
            .await;
    }
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_function_call_with_namespace("search-paper", "web", "run", &search.to_string()),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_function_call_with_namespace("open-paper", "web", "run", &open.to_string()),
                ev_completed("resp-2"),
            ]),
            sse(vec![
                ev_assistant_message("answer", "Tri Dao reports a 2x speedup."),
                ev_completed("resp-3"),
            ]),
        ],
    )
    .await;

    let auth = codex_core::test_support::auth_manager_from_auth(CodexAuth::from_api_key("dummy"));
    let mut extensions = ExtensionRegistryBuilder::new();
    codex_web_search_extension::install(&mut extensions, Arc::clone(&auth));
    let test = test_codex()
        .with_auth_manager(auth)
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            configure_scenario_catalog(config);
            config
                .features
                .enable(Feature::StandaloneWebSearch)
                .unwrap();
            config.web_search_mode.set(WebSearchMode::Live).unwrap();
        })
        .with_model_info_override("paper-model", |model| {
            model.tool_mode = Some(ToolMode::Direct);
            model
                .experimental_supported_tools
                .push("literature_search_query".to_string());
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_turn("Find the FlashAttention-2 paper and open it to check the reported speedup.")
        .await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 3);
    let web_run = requests[0]
        .tool_by_name("web", "run")
        .expect("advertised web.run");
    let mut parameters = web_run
        .get("parameters")
        .expect("web.run parameters")
        .clone();
    parameters.sort_all_objects();
    insta::assert_snapshot!(
        "literature_search_web_run_schema",
        serde_json::to_string_pretty(&parameters)?
    );
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "A model opted into literature search finds a paper, opens the returned reference, and reads the result before answering.",
        &requests,
        &ContextSnapshotOptions::default()
            .rewrite_known_segments()
            .include_request_settings(),
    ));
    Ok(())
}

const SEARCH_NAMESPACE: &str = "mcp__codex_apps__search";
const WEB_RUN: &str = "_service_web_run";

fn search_mcp_builder() -> core_test_support::test_codex::TestCodexBuilder {
    let auth = codex_core::test_support::auth_manager_from_auth(
        CodexAuth::create_dummy_chatgpt_auth_for_testing(),
    );
    let mut extensions = ExtensionRegistryBuilder::new();
    codex_web_search_extension::install(&mut extensions, Arc::clone(&auth));
    core_test_support::apps_test_server::search_capable_apps_builder(
        codex_model_provider::DEFAULT_CHATGPT_BASE_URL,
    )
    .with_auth_manager(auth)
    .with_extensions(Arc::new(extensions.build()))
    .with_config(|config| {
        config.model_provider.base_url =
            Some(codex_model_provider_info::CHATGPT_CODEX_BASE_URL.to_owned());
        config.use_search_mcp = Some(true);
        config
            .web_search_mode
            .set(WebSearchMode::Cached)
            .expect("fixture allows Cached search");
        config.web_search_mode_was_explicit = true;
        config.web_search_config = Some(
            serde_json::from_value(json!({"filters":{"allowed_domains":["example.org"]}}))
                .expect("fixture Search filters"),
        );
        config
            .features
            .disable(Feature::StandaloneWebSearch)
            .expect("fixture can disable standalone Search");
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_mcp_model_calls_use_issuing_step_policy() -> Result<()> {
    use codex_protocol::models::PermissionProfile;
    use codex_protocol::protocol::SessionSource;
    use codex_protocol::protocol::SubAgentSource;

    skip_if_no_network!(Ok(()));
    if std::env::var_os(PROBE_SERVER).is_some() {
        let fixture = start_mock_server().await;
        let test = search_mcp_builder().build_with_auto_env(&fixture).await?;
        core_test_support::wait_for_mcp_server(&test.codex, "codex_apps").await?;
        let incoming = json!({
            "mode": "live",
            "is_web_access_restricted": false,
            "allowed_domains": ["docs.example.org"],
            "blocked_domains": ["private.example.org"],
            "session_persistent": false,
            "session_ttl_seconds": 432000,
            "session_expires_at": "2027-01-01T00:00:00Z",
            "thread_id": "forged",
        });
        submit_search_turn(&test.codex, incoming).await?;
        let parent = test.session_configured.thread_id;
        let mut options = test.start_thread_options().await;
        options
            .config
            .permissions
            .set_permission_profile(PermissionProfile::Disabled)?;
        options.config.web_search_config = Some(serde_json::from_value(
            json!({"filters":{"allowed_domains":["child.example.org"]}}),
        )?);
        options.config.ephemeral = true;
        options.session_source = Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: parent,
            depth: 1,
            agent_path: None,
            agent_nickname: None,
            agent_role: None,
        }));
        let child = test
            .thread_manager
            .spawn_legacy_subagent(parent, options)
            .await?;
        assert_ne!(child.thread_id, parent);
        core_test_support::wait_for_mcp_server(&child.thread, "codex_apps").await?;
        submit_search_turn(
            &child.thread,
            json!({"mode": "cached", "is_web_access_restricted": true}),
        )
        .await?;
        child.thread.shutdown_and_wait().await?;
        test.codex.shutdown_and_wait().await?;
        return Ok(());
    }

    let server = start_mock_server().await;
    AppsTestServer::mount_search_mcp(&server, "web_run").await?;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_function_call_with_namespace("parent-search", SEARCH_NAMESPACE, WEB_RUN, "{}"),
                ev_completed("parent-start"),
            ]),
            sse(vec![
                ev_assistant_message("parent", "Ready."),
                ev_completed("parent-done"),
            ]),
            sse(vec![
                ev_function_call_with_namespace("child-search", SEARCH_NAMESPACE, WEB_RUN, "{}"),
                ev_completed("child-start"),
            ]),
            sse(vec![ev_completed("child-done")]),
        ],
    )
    .await;
    run_harness_through_proxy(
        &server,
        "suite::scenarios::web_search::search_mcp_model_calls_use_issuing_step_policy",
        /*realtime_target*/ None,
    )
    .await?;
    let calls = recorded_apps_tool_calls(&server).await;
    assert_eq!(calls.len(), 2, "{:?}", responses.requests());
    assert_eq!(calls[0]["params"]["_meta"]["callId"], "parent-search");
    let (request, policy) = search_mcp_wire_policy(&calls[0]["params"]["_meta"])?;
    assert_eq!(request["unrelated"], "preserved");
    assert_eq!(
        policy,
        json!({
            "mode": "cached",
            "is_web_access_restricted": true,
            "allowed_domains": ["example.org"],
            "blocked_domains": ["private.example.org"],
            "session_persistent": false,
            "session_ttl_seconds": 432000,
            "session_expires_at": "2027-01-01T00:00:00Z",
        })
    );
    let meta = &calls[1]["params"]["_meta"];
    assert_eq!(meta["callId"], "child-search");
    let (_, policy) = search_mcp_wire_policy(meta)?;
    assert_eq!(
        policy,
        json!({
            "mode": "live",
            "is_web_access_restricted": false,
            "allowed_domains": ["child.example.org"],
            "session_persistent": false,
        })
    );
    Ok(())
}

async fn submit_search_turn(
    thread: &codex_core::CodexThread,
    incoming: serde_json::Value,
) -> Result<()> {
    let request_meta = json!({
        (SEARCH_MCP_CONTEXT_KEY): incoming.to_string(),
        "unrelated": "preserved",
    });
    let request = codex_core::TurnInputRequest::user_input(vec![
        codex_protocol::user_input::UserInput::Text {
            text: "Find the source.".into(),
            text_elements: Vec::new(),
        },
    ])
    .with_responses_metadata(Some(
        [("mcp_request_meta".into(), request_meta.to_string())].into(),
    ));
    thread.start_or_steer_turn(request).await?;
    core_test_support::wait_for_event(thread, |event| {
        matches!(event, codex_protocol::protocol::EventMsg::TurnComplete(_))
    })
    .await;
    Ok(())
}

fn search_mcp_wire_policy(
    meta: &serde_json::Value,
) -> Result<(serde_json::Value, serde_json::Value)> {
    let turn = &meta["x-codex-turn-metadata"];
    let request: serde_json::Value = serde_json::from_str(
        turn["mcp_request_meta"]
            .as_str()
            .expect("encoded MCP request metadata"),
    )?;
    let policy = serde_json::from_str(
        request[SEARCH_MCP_CONTEXT_KEY]
            .as_str()
            .expect("encoded Search context"),
    )?;
    Ok((request, policy))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_mcp_model_rejects_a_mismatched_route_before_sending() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    if std::env::var_os(PROBE_SERVER).is_some() {
        let metrics = codex_otel::MetricsClient::new(
            codex_otel::MetricsConfig::in_memory(
                "test",
                "codex-core",
                "test",
                opentelemetry_sdk::metrics::InMemoryMetricExporter::default(),
            )
            .with_runtime_reader(),
        )?;
        let test = search_mcp_builder()
            .with_thread_extension(metrics)
            .build_with_auto_env(&server)
            .await?;
        core_test_support::wait_for_mcp_server(&test.codex, "codex_apps").await?;
        test.submit_turn("Find the source.").await?;
        super::super::client_websockets::assert_counter(
            &test.codex.session_telemetry().snapshot_metrics()?,
            "codex.search_mcp.execution_denied",
            [],
            &[([], 1)],
        );
        test.codex.shutdown_and_wait().await?;
        return Ok(());
    }
    AppsTestServer::mount_search_mcp(&server, "legal_search").await?;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_function_call_with_namespace(
                    "mismatched-search",
                    SEARCH_NAMESPACE,
                    WEB_RUN,
                    "{}",
                ),
                ev_completed("start"),
            ]),
            sse(vec![ev_completed("done")]),
        ],
    )
    .await;
    run_harness_through_proxy(
        &server,
        "suite::scenarios::web_search::search_mcp_model_rejects_a_mismatched_route_before_sending",
        /*realtime_target*/ None,
    )
    .await?;
    assert!(recorded_apps_tool_calls(&server).await.is_empty());
    let requests = responses.requests();
    assert!(
        requests[1]
            .function_call_output("mismatched-search")
            .to_string()
            .contains("Search resource URI does not match registered action")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_model_switch() -> Result<()> {
    use core_test_support::apps_test_server::recorded_apps_tool_call_by_name;
    use core_test_support::responses::sse_completed;

    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    if std::env::var_os(PROBE_SERVER).is_some() {
        let test = search_mcp_builder()
            .with_model_info_override("alternate", |model| model.supports_search_tool = true)
            .with_model("gpt-5.5")
            .build_with_auto_env(&server)
            .await?;
        wait_for_mcp_server(&test.codex, "codex_apps").await?;
        for (model, prompt) in [
            ("alternate", "Use the fallback."),
            ("alternate", "Retry and search."),
            ("gpt-5.5", "Switch back."),
        ] {
            let mut input = TurnInputRequest::user_input(vec![text(prompt)]);
            input.thread_settings.model = Some(model.into());
            test.codex.start_or_steer_turn(input).await?;
            core_test_support::wait_for_successful_turn(&test.codex).await;
        }
        test.codex.shutdown_and_wait().await?;
        return Ok(());
    }

    AppsTestServer::mount_without_tools(&server).await?;
    let original = AppsTestServer::search_mcp_tool("web_run");
    let mut alternate = original.clone();
    alternate["inputSchema"]["properties"] = json!({"n_results":{"type":"integer"}});
    let context = json!({"version":1,"config":{"tool_type":"alternate"}});
    alternate["_meta"]["_codex_apps"]["invocation_context"] = context.clone();

    // Startup, a failed switch, then a two-page retry. Cache hits must not relist.
    let listing = |tool| json!({"result": {"tools": [tool]}});
    let error = json!({"error": {"code": -32603, "message": "retry"}});
    let next = json!({"result": {"tools": [], "nextCursor": "second"}});
    let pages = [
        ("gpt-5.5", None, listing(original)),
        ("alternate", None, error),
        ("alternate", None, next),
        ("alternate", Some("second"), listing(alternate)),
    ];
    let pages = std::sync::Mutex::new(pages.into_iter());
    Mock::given(body_partial_json(json!({"method":"tools/list"})))
        .respond_with(move |req: &wiremock::Request| {
            let body = req.body_json::<serde_json::Value>().unwrap();
            let params = &body["params"];
            let (model, cursor, mut reply) =
                pages.lock().unwrap().next().expect("unexpected tools/list");
            assert_eq!(params["_meta"]["x-codex-turn-metadata"]["model"], model);
            assert_eq!(params["cursor"].as_str(), cursor);
            reply["jsonrpc"] = json!("2.0");
            reply["id"] = body["id"].clone();
            ResponseTemplate::new(200).set_body_json(reply)
        })
        .with_priority(1)
        .expect(4)
        .mount(&server)
        .await;

    // Keep the snapshot independent of JSON key order in the Apps fixture's echoed metadata.
    Mock::given(body_partial_json(json!({"method":"tools/call"})))
        .respond_with(|req: &wiremock::Request| {
            let body = req.body_json::<serde_json::Value>().unwrap();
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": body["id"],
                "result": {"content": [{"type": "text", "text": "Found."}]}
            }))
        })
        .with_priority(1)
        .mount(&server)
        .await;

    let query =
        ev_function_call_with_namespace("query", SEARCH_NAMESPACE, WEB_RUN, r#"{"n_results":2}"#);
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse_completed("fallback"),
            sse(vec![query, ev_completed("retry")]),
            sse_completed("cached"),
            sse_completed("original"),
        ],
    )
    .await;
    run_harness_through_proxy(
        &server,
        "suite::scenarios::web_search::search_model_switch",
        /*realtime_target*/ None,
    )
    .await?;
    let call = recorded_apps_tool_call_by_name(&server, "search_service.web_run").await;
    let meta = &call["params"]["_meta"]["_codex_apps"];
    assert_eq!(meta["invocation_context"], context);
    let requests = responses.requests();
    for (request, switched) in requests.iter().zip([false, true, true, false]) {
        let tool = request.tool_by_name(SEARCH_NAMESPACE, WEB_RUN).unwrap();
        let properties = &tool["parameters"]["properties"];
        assert_eq!(properties["n_results"].is_object(), switched);
    }
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "Search falls back on a failed model switch, retries on the next send, then reuses the original tools on return.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    Ok(())
}
