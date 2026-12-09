use std::collections::HashMap;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use app_test_support::ChatGptAuthFixture;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::write_chatgpt_auth;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ItemCompletedNotification;
use codex_app_server_protocol::ItemStartedNotification;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::ThreadForkParams;
use codex_app_server_protocol::ThreadForkResponse;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadSettingsUpdateParams;
use codex_app_server_protocol::ThreadSettingsUpdateResponse;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::UserInput as V2UserInput;
use codex_app_server_protocol::WebSearchAction;
use codex_app_server_protocol::WebSearchItem;
use codex_config::types::AuthCredentialsStoreMode;
use codex_features::Feature;
use codex_models_manager::model_info::model_info_from_slug;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS;
use core_test_support::responses;
use core_test_support::responses::strip_response_item_ids_from_json;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::timeout;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

#[path = "web_search_routing.rs"]
mod routing;

// macOS and Windows Bazel CI can spend tens of seconds starting app-server
// subprocesses or processing test RPCs under load.
#[cfg(any(target_os = "macos", windows))]
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(not(any(target_os = "macos", windows)))]
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn search_mcp_falls_back_to_hosted_search_for_a_custom_provider() -> Result<()> {
    let server = responses::start_mock_server().await;
    let mock = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("done")]),
    )
    .await;
    let home = TempDir::new()?;
    // A ChatGPT auth fixture would also override chatgpt_base_url and mask the provider check.
    MockResponsesConfig::new(&server.uri())
        .with_root_config(r#"web_search = "live""#)
        .disable_feature(Feature::StandaloneWebSearch)
        .write(home.path())?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let thread = app
        .start_thread(ThreadStartParams {
            use_search_mcp: Some(true),
            ..Default::default()
        })
        .await?;
    assert_web_run_denied(&mut app, &thread.thread.id, "selected native").await?;
    app.start_turn_and_wait_for_completion(TurnStartParams {
        thread_id: thread.thread.id,
        input: vec![V2UserInput::Text {
            text: "Can you search?".into(),
            text_elements: Vec::new(),
        }],
        ..Default::default()
    })
    .await?;
    assert!(has_hosted_web_search(&mock.single_request().body_json()));
    Ok(())
}

#[tokio::test]
async fn search_mcp_selection_applies_at_runtime_launch() -> Result<()> {
    let home = TempDir::new()?;
    let saved = app_test_support::create_fake_rollout(
        home.path(),
        "2025-01-05T12-00-00",
        "2025-01-05T12:00:00Z",
        "Saved user message",
        Some("openai"),
        /*git_info*/ None,
    )?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let start = app
        .start_thread(ThreadStartParams {
            use_search_mcp: Some(true),
            ..Default::default()
        })
        .await?;
    assert_web_run_denied(&mut app, &start.thread.id, "executing model step").await?;

    // Cold resume selects MCP. A subsequent warm resume cannot switch it to native.
    for use_search_mcp in [true, false] {
        let id = app
            .send_thread_resume_request(ThreadResumeParams {
                thread_id: saved.clone(),
                use_search_mcp: Some(use_search_mcp),
                ..Default::default()
            })
            .await?;
        let _: ThreadResumeResponse = app.read_response(id).await?;
        assert_web_run_denied(&mut app, &saved, "executing model step").await?;
    }

    let fork = app
        .send_thread_fork_request(ThreadForkParams {
            thread_id: saved,
            use_search_mcp: Some(true),
            config: Some(HashMap::from([(
                "tools.web_search.context_size".into(),
                json!("high"),
            )])),
            ..Default::default()
        })
        .await?;
    let fork: ThreadForkResponse = app.read_response(fork).await?;
    assert_web_run_denied(&mut app, &fork.thread.id, "selected native").await?;
    Ok(())
}

// The direct-call guard reveals the runtime choice without a model request or
// a mock endpoint, which would itself force the native path.
async fn assert_web_run_denied(
    app: &mut TestAppServer,
    thread_id: &str,
    expected: &str,
) -> Result<()> {
    let id = app
        .send_mcp_server_tool_call_request(codex_app_server_protocol::McpServerToolCallParams {
            thread_id: thread_id.into(),
            server: "codex_apps".into(),
            tool: "search_service.web_run".into(),
            environment_id: None,
            arguments: Some(json!({})),
            meta: None,
        })
        .await?;
    let error = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_error_message(codex_app_server_protocol::RequestId::Integer(id)),
    )
    .await??;
    assert!(error.error.message.contains(expected), "{error:?}");
    Ok(())
}

#[tokio::test]
async fn standalone_web_search_round_trips_output() -> Result<()> {
    assert_standalone_web_search_round_trips_output(
        WebSearchProvider::ChatGpt,
        /*literature_search*/ false,
    )
    .await
}

#[tokio::test]
async fn standalone_web_search_round_trips_output_for_custom_provider() -> Result<()> {
    assert_standalone_web_search_round_trips_output(
        WebSearchProvider::CustomResponses,
        /*literature_search*/ false,
    )
    .await
}

#[tokio::test]
async fn standalone_literature_search_round_trips_for_an_opted_in_turn_model() -> Result<()> {
    assert_standalone_web_search_round_trips_output(
        WebSearchProvider::ChatGpt,
        /*literature_search*/ true,
    )
    .await
}

#[derive(Clone, Copy)]
enum WebSearchProvider {
    ChatGpt,
    CustomResponses,
}

#[test_case(
    r#"web_search = "cached""#, /*indexed_default*/ false, "",
    [json!(false), json!(false), json!(true)]; "explicit_cached"
)]
#[test_case(
    "", /*indexed_default*/ true, "",
    [json!("indexed"), json!("indexed"), json!(true)]; "implicit_indexed"
)]
#[test_case(
    r#"web_search = "indexed""#, /*indexed_default*/ true, "",
    [json!("indexed"), json!("indexed"), json!("indexed")]; "explicit_indexed"
)]
#[test_case(
    "", /*indexed_default*/ true, r#"allowed_web_search_modes = ["cached", "indexed"]"#,
    [json!("indexed"), json!("indexed"), json!("indexed")]; "implicit_indexed_without_live"
)]
#[tokio::test]
async fn standalone_web_search_uses_new_permissions_only_on_the_next_turn(
    root_config: &str,
    indexed_default: bool,
    requirements: &str,
    expected: [Value; 3],
) -> Result<()> {
    let server = responses::start_mock_server().await;
    let search_path = "/v1/alpha/search";
    mount_search_response(&server, search_path, /*expected_calls*/ 3).await;
    let search = |id| {
        responses::sse(vec![
            responses::ev_function_call_with_namespace(
                id,
                "web",
                "run",
                r#"{"search_query":[{"q":"weather"}]}"#,
            ),
            responses::ev_completed(id),
        ])
    };
    responses::mount_sse_sequence(
        &server,
        vec![
            search("before-update"),
            responses::sse(vec![
                responses::ev_function_call(
                    "pause",
                    "request_user_input",
                    &json!({
                        "questions": [{
                            "id": "continue", "header": "Continue", "question": "Search again?",
                            "options": [
                                {"label": "Yes", "description": "Search again"},
                                {"label": "No", "description": "Finish"}
                            ]
                        }]
                    })
                    .to_string(),
                ),
                responses::ev_completed("paused"),
            ]),
            search("after-update"),
            responses::sse_completed("first-turn-done"),
            search("next-turn"),
            responses::sse_completed("second-turn-done"),
        ],
    )
    .await;

    let codex_home = TempDir::new()?;
    let mut config = MockResponsesConfig::new(&server.uri())
        .with_root_config(root_config)
        .enable_feature(Feature::StandaloneWebSearch)
        .enable_feature(Feature::DefaultModeRequestUserInput)
        .with_provider_config("supports_websockets = false")
        .with_provider_config("supports_standalone_web_search = true");
    if indexed_default {
        config = config.enable_feature(Feature::WebSearchIndexedDefault);
    }
    config.write(codex_home.path())?;
    if !requirements.is_empty() {
        std::fs::write(codex_home.path().join("requirements.toml"), requirements)?;
    }
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let thread_id = app
        .start_thread(ThreadStartParams::default())
        .await?
        .thread
        .id;
    let turn = TurnStartParams {
        thread_id: thread_id.clone(),
        input: vec![V2UserInput::Text {
            text: "Search the web".to_string(),
            text_elements: Vec::new(),
        }],
        ..Default::default()
    };
    let start = app.send_turn_start_request(turn.clone()).await?;
    let _: TurnStartResponse = app.read_response(start).await?;
    let ServerRequest::ToolRequestUserInput { request_id, .. } = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_request_message(),
    )
    .await??
    else {
        anyhow::bail!("expected the first turn to pause for input");
    };
    let _: ThreadSettingsUpdateResponse = app
        .request(|request_id| ClientRequest::ThreadSettingsUpdate {
            request_id,
            params: ThreadSettingsUpdateParams {
                thread_id,
                permissions: Some(BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS.to_string()),
                ..Default::default()
            },
        })
        .await?;
    timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_matching_notification(
            "thread settings updated to Full Access",
            |notification| {
                notification.method == "thread/settings/updated"
                    && notification
                        .params
                        .as_ref()
                        .and_then(|params| params.pointer("/threadSettings/sandboxPolicy/type"))
                        .and_then(Value::as_str)
                        == Some("dangerFullAccess")
            },
        ),
    )
    .await??;
    app.send_response(
        request_id,
        json!({"answers":{"continue":{"answers":["Yes"]}}}),
    )
    .await?;
    timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_notification_message("turn/completed"),
    )
    .await??;
    timeout(
        DEFAULT_READ_TIMEOUT,
        app.start_turn_and_wait_for_completion(turn),
    )
    .await??;

    let mut observed = Vec::new();
    for request in server
        .received_requests()
        .await
        .context("expected HTTP requests")?
    {
        if request.url.path() == search_path {
            let body = request.body_json::<Value>()?;
            observed.push(body["settings"]["external_web_access"].clone());
        }
    }
    assert_eq!(observed, expected);
    Ok(())
}

async fn assert_standalone_web_search_round_trips_output(
    provider: WebSearchProvider,
    literature_search: bool,
) -> Result<()> {
    let indexed_by_default = matches!(provider, WebSearchProvider::ChatGpt);
    let call_id = "web-run-1";
    let (model, query, commands) = if literature_search {
        (
            "paper-model",
            "plasma biomarkers",
            json!({"literature_search_query": [{"q": "plasma biomarkers", "recency": 30, "domains": ["pubmed.ncbi.nlm.nih.gov"]}]}),
        )
    } else {
        (
            "mock-model",
            "standalone web search",
            json!({"search_query": [{"q": "standalone web search"}]}),
        )
    };
    let expected_model_id = "model-id-from-search-context";
    let search_context = json!({
        "telemetry_attributes": {
            "model_id": expected_model_id,
            "model_slug": model,
        }
    })
    .to_string();
    let client_metadata = HashMap::from([(
        "mcp_request_meta".to_string(),
        json!({ "openai/search_context": search_context }).to_string(),
    )]);
    let server = responses::start_mock_server().await;
    let search_path = match provider {
        WebSearchProvider::ChatGpt => "/api/codex/alpha/search",
        WebSearchProvider::CustomResponses => "/v1/alpha/search",
    };
    mount_search_response(&server, search_path, /*expected_calls*/ 1).await;

    let response_mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call_with_namespace(
                    call_id,
                    "web",
                    "run",
                    &commands.to_string(),
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("msg-1", "Done"),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    let codex_home = TempDir::new()?;
    let config = MockResponsesConfig::new(&server.uri())
        .with_root_config(&format!("chatgpt_base_url = \"{}\"", server.uri()))
        .enable_feature(Feature::StandaloneWebSearch)
        .with_provider_config("supports_websockets = false");
    let config = if literature_search {
        let mut paper_model = model_info_from_slug(model);
        paper_model.experimental_supported_tools = vec!["literature_search_query".to_string()];
        let catalog_path = codex_home.path().join("models.json");
        std::fs::write(
            &catalog_path,
            serde_json::to_vec(
                &json!({"models": [model_info_from_slug("mock-model"), paper_model]}),
            )?,
        )?;
        config.with_root_config(&format!(
            "model_catalog_json = {}",
            serde_json::to_string(&catalog_path)?
        ))
    } else {
        config
    };
    let config = match provider {
        WebSearchProvider::ChatGpt => config
            .with_model_provider("openai-custom")
            .with_provider_name("OpenAI")
            .with_provider_base_url(&format!("{}/api/codex", server.uri()))
            .with_provider_config("requires_openai_auth = true"),
        WebSearchProvider::CustomResponses => config
            .with_model_provider("custom-responses")
            .with_provider_name("Custom Responses")
            .with_provider_base_url(&format!("{}/v1", server.uri()))
            .with_provider_config("env_key = \"CUSTOM_RESPONSES_API_KEY\"")
            .with_provider_config("supports_standalone_web_search = true")
            .with_provider_config("requires_openai_auth = false"),
    };
    config.write(codex_home.path())?;

    if matches!(provider, WebSearchProvider::ChatGpt) {
        write_chatgpt_auth(
            codex_home.path(),
            ChatGptAuthFixture::new("access-chatgpt"),
            AuthCredentialsStoreMode::File,
        )?;
    }

    let env_overrides = match provider {
        WebSearchProvider::ChatGpt => {
            vec![("OPENAI_API_KEY", None), ("CUSTOM_RESPONSES_API_KEY", None)]
        }
        WebSearchProvider::CustomResponses => vec![
            ("OPENAI_API_KEY", None),
            ("CUSTOM_RESPONSES_API_KEY", Some("test-api-key")),
        ],
    };

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&env_overrides)
        .without_managed_config()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let thread_req = mcp
        .send_thread_start_request_with_auto_env(ThreadStartParams {
            service_name: Some("chatgpt_cca".to_string()),
            config: Some(HashMap::from([(
                "features.web_search_indexed_default".to_string(),
                json!(indexed_by_default),
            )])),
            ..Default::default()
        })
        .await?;
    let ThreadStartResponse { thread, .. } =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(thread_req)).await??;
    let thread_id = thread.id.clone();

    let turn_req = mcp
        .send_turn_start_request(TurnStartParams {
            thread_id: thread_id.clone(),
            client_user_message_id: None,
            model: literature_search.then(|| model.to_string()),
            input: vec![V2UserInput::Text {
                text: "Search the web".to_string(),
                text_elements: Vec::new(),
            }],
            responsesapi_client_metadata: Some(client_metadata.clone()),
            ..Default::default()
        })
        .await?;
    let _turn: TurnStartResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(turn_req)).await??;

    let started = timeout(DEFAULT_READ_TIMEOUT, wait_for_web_search_started(&mut mcp)).await??;
    let completed = timeout(
        DEFAULT_READ_TIMEOUT,
        wait_for_web_search_completed(&mut mcp),
    )
    .await??;

    timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_notification_message("turn/completed"),
    )
    .await??;

    let requests = response_mock.requests();
    assert_eq!(requests.len(), 2);

    let first_response = requests[0].body_json();
    let web_run = requests[0]
        .tool_by_name("web", "run")
        .context("web.run should be sent to the model")?;
    assert_eq!(
        web_run.pointer("/parameters/properties/click/description"),
        Some(&json!("Open links from previously opened pages."))
    );
    assert_eq!(
        web_run
            .pointer("/parameters/properties/literature_search_query")
            .is_some(),
        literature_search
    );
    assert!(
        !has_hosted_web_search(&first_response),
        "standalone web search should replace hosted web search"
    );

    let search_request = search_request(&server, search_path).await?;
    let expected_authorization = match provider {
        WebSearchProvider::ChatGpt => "Bearer access-chatgpt",
        WebSearchProvider::CustomResponses => "Bearer test-api-key",
    };
    assert_eq!(
        search_request
            .headers
            .get("authorization")
            .context("standalone search should include provider authorization")?
            .to_str()
            .context("standalone search authorization should be valid ASCII")?,
        expected_authorization
    );
    if matches!(provider, WebSearchProvider::CustomResponses) {
        assert!(
            search_request
                .headers
                .get("x-openai-actor-authorization")
                .is_none()
        );
    }
    assert_eq!(
        search_request
            .headers
            .get("originator")
            .context("standalone search should include the thread originator")?
            .to_str()
            .context("standalone search originator should be valid ASCII")?,
        "chatgpt_cca"
    );
    let search_body = search_request
        .body_json::<Value>()
        .context("search request body should be JSON")?;
    assert!(
        search_body.get("result_fields").is_none(),
        "standalone search should use the endpoint's default result projection"
    );
    assert_eq!(search_body["model"], json!(model));
    assert_eq!(search_body["commands"], commands);
    assert_eq!(
        search_body["settings"]["allowed_callers"],
        json!(["direct"])
    );
    assert_eq!(
        search_body["settings"]["external_web_access"],
        if indexed_by_default {
            json!("indexed")
        } else {
            json!(false)
        }
    );
    assert_eq!(
        search_body["input"]
            .as_array()
            .context("search input should be an array")?
            .last()
            .cloned()
            .map(responses::strip_metadata_from_json),
        Some(json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "Search the web"}],
        }))
    );
    let turn_metadata_header = search_request
        .headers
        .get("x-codex-turn-metadata")
        .context("standalone search should include x-codex-turn-metadata")?
        .to_str()
        .context("x-codex-turn-metadata should be valid ASCII")?;
    let turn_metadata: Value = serde_json::from_str(turn_metadata_header)
        .context("x-codex-turn-metadata should be valid JSON")?;
    let mcp_request_meta = turn_metadata["mcp_request_meta"]
        .as_str()
        .context("mcp_request_meta should be a JSON string")?;
    let mcp_request_meta: Value = serde_json::from_str(mcp_request_meta)
        .context("mcp_request_meta should contain valid JSON")?;
    let search_context = mcp_request_meta["openai/search_context"]
        .as_str()
        .context("openai/search_context should be a JSON string")?;
    let search_context: Value = serde_json::from_str(search_context)
        .context("openai/search_context should contain valid JSON")?;
    assert_eq!(
        search_context
            .pointer("/telemetry_attributes/model_id")
            .and_then(Value::as_str),
        Some(expected_model_id)
    );

    assert_eq!(
        strip_response_item_ids_from_json(responses::strip_metadata_from_json(
            requests[1].function_call_output(call_id),
        )),
        json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": [{
                "type": "input_text",
                "text": "Search result",
            }],
        })
    );
    assert_eq!(
        started.item.payload,
        ThreadItemPayload::WebSearch(WebSearchItem {
            id: call_id.to_string(),
            query: String::new(),
            action: None,
            results: None,
        })
    );
    let expected_completed_item = ThreadItemPayload::WebSearch(WebSearchItem {
        id: call_id.to_string(),
        query: query.to_string(),
        action: Some(WebSearchAction::Search {
            query: Some(query.to_string()),
            queries: None,
        }),
        results: Some(vec![json!({
            "type": "text_result",
            "ref_id": "turn0search0",
            "url": "https://example.com/search-result",
            "title": "Search Result",
            "snippet": "A result snippet",
            "future_field": {"preserved": true},
        })]),
    });
    assert_eq!(completed.item.payload, expected_completed_item);

    drop(mcp);
    let mut reloaded_mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&env_overrides)
        .without_managed_config()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let read_req = reloaded_mcp
        .send_thread_read_request(ThreadReadParams {
            thread_id,
            include_turns: true,
        })
        .await?;
    let ThreadReadResponse { thread, .. } =
        timeout(DEFAULT_READ_TIMEOUT, reloaded_mcp.read_response(read_req)).await??;
    let persisted_web_searches: Vec<&ThreadItemPayload> = thread
        .turns
        .iter()
        .flat_map(Turn::item_payloads)
        .filter(|item| matches!(item, ThreadItemPayload::WebSearch(_)))
        .collect();
    assert_eq!(persisted_web_searches, vec![&expected_completed_item]);

    Ok(())
}

async fn wait_for_web_search_started(mcp: &mut TestAppServer) -> Result<ItemStartedNotification> {
    loop {
        let started: ItemStartedNotification = mcp.read_notification("item/started").await?;
        if matches!(&started.item.payload, ThreadItemPayload::WebSearch(_)) {
            return Ok(started);
        }
    }
}

async fn wait_for_web_search_completed(
    mcp: &mut TestAppServer,
) -> Result<ItemCompletedNotification> {
    loop {
        let completed: ItemCompletedNotification = mcp.read_notification("item/completed").await?;
        if matches!(&completed.item.payload, ThreadItemPayload::WebSearch(_)) {
            return Ok(completed);
        }
    }
}

async fn mount_search_response(server: &MockServer, search_path: &str, expected_calls: u64) {
    Mock::given(method("POST"))
        .and(path(search_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "encrypted_output": "ciphertext",
            "output": "Search result",
            "results": [{
                "type": "text_result",
                "ref_id": "turn0search0",
                "url": "https://example.com/search-result",
                "title": "Search Result",
                "snippet": "A result snippet",
                "future_field": {"preserved": true},
            }],
        })))
        .expect(expected_calls)
        .mount(server)
        .await;
}

fn has_hosted_web_search(body: &Value) -> bool {
    body.get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            tools
                .iter()
                .any(|tool| tool.get("type").and_then(Value::as_str) == Some("web_search"))
        })
}

async fn search_request(server: &MockServer, search_path: &str) -> Result<wiremock::Request> {
    let requests = server
        .received_requests()
        .await
        .context("failed to fetch received requests")?;
    requests
        .into_iter()
        .find(|request| request.url.path() == search_path)
        .context("expected standalone search request")
}

#[test_case(Some(false), "", "selected native"; "native")]
#[test_case(None, r#"allowed_web_search_modes = ["disabled"]"#, "disabled by admin"; "omitted_managed_off")]
#[tokio::test]
async fn search_mcp_direct_calls_obey_ordinary_search_policy(
    choice: Option<bool>,
    requirements: &str,
    expected_error: &str,
) -> Result<()> {
    use codex_app_server_protocol::McpServerToolCallParams;
    use codex_app_server_protocol::McpServerToolCallResponse;
    use codex_app_server_protocol::RequestId;
    use core_test_support::apps_test_server::AppsTestServer;
    use core_test_support::apps_test_server::recorded_apps_tool_calls;

    let server = responses::start_mock_server().await;
    AppsTestServer::mount(&server).await?;
    let home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .with_root_config(&format!(
            "chatgpt_base_url = \"{}\"\nweb_search = \"cached\"",
            server.uri()
        ))
        .enable_feature(Feature::Apps)
        .write(home.path())?;
    if !requirements.is_empty() {
        std::fs::write(home.path().join("requirements.toml"), requirements)?;
    }
    write_chatgpt_auth(
        home.path(),
        ChatGptAuthFixture::new("access-chatgpt"),
        AuthCredentialsStoreMode::File,
    )?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let thread = app
        .start_thread(ThreadStartParams {
            use_search_mcp: choice,
            ..Default::default()
        })
        .await?
        .thread;
    let connector = "connector_openai_search_service";
    // Request metadata can route to an action even when the supplied tool name differs.
    for (name, meta) in [
        ("search_service__service2.web_run", None),
        (
            "search_service.legal_search",
            Some(json!({
                "_codex_apps": {"resource_uri": format!("/{connector}/link_search/web_run")},
            })),
        ),
    ] {
        let id = app
            .send_mcp_server_tool_call_request(McpServerToolCallParams {
                thread_id: thread.id.clone(),
                server: "codex_apps".into(),
                tool: name.into(),
                meta,
                environment_id: None,
                arguments: Some(json!({})),
            })
            .await?;
        let error = timeout(
            DEFAULT_READ_TIMEOUT,
            app.read_stream_until_error_message(RequestId::Integer(id)),
        )
        .await??;
        assert!(error.error.message.contains(expected_error), "{error:?}");
    }
    assert!(recorded_apps_tool_calls(&server).await.is_empty());

    let legal = app
        .send_mcp_server_tool_call_request(McpServerToolCallParams {
            thread_id: thread.id,
            server: "codex_apps".into(),
            tool: "search_service.legal_search".into(),
            meta: Some(json!({
                "_codex_apps": {"resource_uri": format!("/{connector}/link_search/legal_search")},
                "legal_request_marker": "preserved",
            })),
            environment_id: None,
            arguments: Some(json!({})),
        })
        .await?;
    let _: McpServerToolCallResponse =
        timeout(DEFAULT_READ_TIMEOUT, app.read_response(legal)).await??;
    let calls = recorded_apps_tool_calls(&server).await;
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0]["params"]["_meta"]["legal_request_marker"],
        "preserved"
    );
    Ok(())
}
