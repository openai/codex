use anyhow::Context;
use anyhow::Result;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_core::config::Constrained;
use codex_features::Feature;
use codex_model_provider_info::GCP_PROVIDER_ID;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceTool;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::json;
use test_case::test_case;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

use super::client::ProviderAuthCommandFixture;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vertex_credential_file_is_retained_when_refreshing_after_401() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let auth_fixture = ProviderAuthCommandFixture::new(&["first-token", "second-token"])?;
    let auth = auth_fixture.auth();
    let credential_file = auth.cwd.join("adc.json").into_path_buf();
    let credential_log = auth.cwd.join("credential-env.txt");
    let inherited_credential_file = std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS");

    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer first-token"))
        .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
        .expect(1)
        .mount(&server)
        .await;
    let response = responses::mount_sse_once_match(
        &server,
        header("authorization", "Bearer second-token"),
        responses::sse(vec![
            responses::ev_response_created("resp-1"),
            responses::ev_completed("resp-1"),
        ]),
    )
    .await;
    let mut provider = ModelProviderInfo::create_gcp_provider();
    provider.base_url = Some(format!("{}/v1", server.uri()));
    provider.auth = Some(auth);
    provider.credential_file = Some(credential_file.clone());
    let test = test_codex()
        .with_config(move |config| {
            config.model_provider_id = GCP_PROVIDER_ID.to_string();
            config.model_provider = provider;
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("say hello").await?;

    assert_eq!(
        response.single_request().header("authorization").as_deref(),
        Some("Bearer second-token"),
    );
    let observed = std::fs::read_to_string(credential_log)?;
    let expected = credential_file.to_string_lossy();
    assert_eq!(
        observed.lines().collect::<Vec<_>>(),
        vec![expected.as_ref(); 2]
    );
    assert_eq!(
        std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS"),
        inherited_credential_file,
    );
    Ok(())
}

#[test_case("gpt-6-astra", true; "astra")]
#[test_case("gpt-6-luna", true; "luna")]
#[test_case("gpt-6.1-sol", true; "sol")]
#[test_case("gpt-6.1-terra", true; "terra")]
#[test_case("gpt-6.3-astra", true; "astra_63")]
#[test_case("gpt-6.2-astra", true; "astra_62")]
#[test_case("gpt-6.2-sol", true; "sol_62")]
#[test_case("gpt-6.1-sol", false; "sol_without_incremental_tools")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vertex_requests_use_responses_lite_and_code_mode_only(
    model: &str,
    incremental_tools: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_sequence(
        &server,
        ["resp-1", "resp-2"]
            .into_iter()
            .map(|id| {
                responses::sse(vec![
                    responses::ev_response_created(id),
                    responses::ev_completed(id),
                ])
            })
            .collect(),
    )
    .await;
    let auth_fixture = ProviderAuthCommandFixture::fixed_token("vertex-access-token")?;
    let mut provider = ModelProviderInfo::create_gcp_provider();
    provider.base_url = Some(format!(
        "{}/v1/projects/example-project/locations/global/publishers/openai/v1",
        server.uri()
    ));
    provider.auth = Some(auth_fixture.auth());

    let mut test = test_codex()
        .with_model(model)
        .with_config(move |config| {
            config.model_provider_id = GCP_PROVIDER_ID.to_string();
            config.model_provider = provider;
            config.base_instructions = Some("Vertex test instructions".to_string());
            config.allow_persistent_dynamic_tool_updates = true;
            if !incremental_tools {
                config
                    .features
                    .disable(Feature::IncrementalTools)
                    .expect("disable Responses Lite incremental tools");
            }
        })
        .build_with_auto_env(&server)
        .await?;
    let input_schema = json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false,
    });
    let mut records = DynamicToolNamespaceSpec {
        name: "records".to_string(),
        description: "Record tools.".to_string(),
        tools: vec![
            DynamicToolNamespaceTool::Function(DynamicToolFunctionSpec {
                name: "status".to_string(),
                description: "Get record service status.".to_string(),
                input_schema: input_schema.clone(),
                output_schema: None,
                defer_loading: false,
            }),
            DynamicToolNamespaceTool::Function(DynamicToolFunctionSpec {
                name: "lookup".to_string(),
                description: "Look up a record.".to_string(),
                input_schema,
                output_schema: None,
                defer_loading: true,
            }),
        ],
    };
    let thread = test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: vec![DynamicToolSpec::Namespace(records.clone())],
            ..test.start_thread_options().await
        })
        .await?;
    test.codex = thread.thread;
    test.session_configured = thread.session_configured;

    test.submit_turn("Look up a record").await?;
    let DynamicToolNamespaceTool::Function(status) = &mut records.tools[0];
    status.name = "updated_status".to_string();
    test.codex
        .replace_dynamic_tools(vec![DynamicToolSpec::Namespace(records)])
        .await?;
    test.submit_turn("Refresh the record status").await?;

    let requests = response.requests();
    let [request, updated_request] = requests.as_slice() else {
        anyhow::bail!("expected two Vertex requests, got {}", requests.len());
    };
    assert_eq!(
        request.path(),
        "/v1/projects/example-project/locations/global/publishers/openai/v1/responses"
    );
    assert_eq!(
        request.header("authorization").as_deref(),
        Some("Bearer vertex-access-token")
    );
    assert_eq!(
        request
            .header("x-openai-internal-codex-responses-lite")
            .as_deref(),
        Some("true")
    );
    let body = request.body_json();
    assert_eq!(body["model"], model);
    assert_eq!(body["reasoning"]["context"], "all_turns");
    assert_eq!(body["parallel_tool_calls"], false);
    assert_eq!(body.get("tools"), None);
    assert_eq!(request.instructions_text(), "Vertex test instructions");
    assert_eq!(
        test.codex.multi_agent_version(),
        Some(MultiAgentVersion::V2)
    );
    let initial_declarations = request.inputs_of_type("additional_tools");
    let (initial_declaration, exec) = initial_declarations
        .iter()
        .find_map(|declaration| {
            responses::namespace_child_tool(declaration, "functions", "exec")
                .map(|exec| (declaration, exec))
        })
        .context("Vertex request should advertise functions.exec")?;
    let description = exec["description"].as_str().context("exec description")?;
    assert_eq!(exec["type"], "custom");
    assert!(description.contains("exec_command("));
    assert!(description.contains("records__status("));
    assert!(!description.contains("records__lookup("));
    assert!(initial_declarations.iter().any(|declaration| {
        declaration["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "collaboration"))
    }));
    assert!(initial_declarations.iter().all(|declaration| {
        responses::namespace_child_tool(declaration, "functions", "exec_command").is_none()
            && responses::namespace_child_tool(declaration, "records", "status").is_none()
    }));

    let updated_declarations = updated_request.inputs_of_type("additional_tools");
    if incremental_tools {
        assert_eq!(updated_declarations, initial_declarations);
        let updates = updated_request.message_input_texts("developer").join("\n");
        assert!(updates.contains("records__updated_status("));
        assert!(
            updates
                .lines()
                .any(|line| line == "- Tool: tools.records__status")
        );
        return Ok(());
    }
    assert!(!updated_declarations.contains(initial_declaration));
    let updated_exec = updated_declarations
        .iter()
        .rev()
        .find_map(|declaration| responses::namespace_child_tool(declaration, "functions", "exec"))
        .context("Vertex request should advertise the replacement functions.exec")?;
    let updated_description = updated_exec["description"]
        .as_str()
        .context("updated exec description")?;
    assert!(updated_description.contains("records__updated_status("));
    assert!(!updated_description.contains("records__status("));

    Ok(())
}

#[test_case("gpt-6.1-sol"; "catalog model")]
#[test_case("vertex-test-model"; "fallback model")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vertex_requests_omit_reasoning_summaries(model: &str) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("resp-1"),
            responses::ev_completed("resp-1"),
        ]),
    )
    .await;
    let auth_fixture = ProviderAuthCommandFixture::new(&["vertex-access-token"])?;
    let mut provider = ModelProviderInfo::create_gcp_provider();
    provider.base_url = Some(format!("{}/v1", server.uri()));
    provider.auth = Some(auth_fixture.auth());
    let test = test_codex()
        .with_model_info_override("gpt-6.1-sol", |model_info| {
            model_info.supports_reasoning_summary_parameter = true;
            model_info.default_reasoning_summary = ReasoningSummary::Detailed;
        })
        .with_model(model)
        .with_config(move |config| {
            config.model_provider_id = GCP_PROVIDER_ID.to_string();
            config.model_provider = provider;
            config.model_reasoning_effort = Some(ReasoningEffort::High);
            config.model_reasoning_summary = Some(ReasoningSummary::None);
            config
                .features
                .enable(Feature::ConcurrentReasoningSummaries)
                .expect("test config should allow feature update");
        })
        .build_with_auto_env(&server)
        .await?;

    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "say hello".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                summary: Some(ReasoningSummary::Concise),
                ..Default::default()
            }),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let body = response.single_request().body_json();
    assert_eq!(body["model"], model);
    let expected_reasoning = if model == "gpt-6.1-sol" {
        json!({"effort": "high", "context": "all_turns"})
    } else {
        json!({"effort": "high"})
    };
    assert_eq!(body["reasoning"], expected_reasoning);
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body.get("stream_options"), None);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_vertex_credentials_explain_how_to_reauthenticate() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("unused-response"),
            responses::ev_completed("unused-response"),
        ]),
    )
    .await;
    let auth_fixture = ProviderAuthCommandFixture::new(&[])?;
    let mut provider = ModelProviderInfo::create_gcp_provider();
    provider.base_url = Some(format!(
        "{}/v1/projects/example-project/locations/global/publishers/openai/v1",
        server.uri()
    ));
    provider.auth = Some(auth_fixture.auth());

    let test = test_codex()
        .with_model("vertex-test-model")
        .with_config(move |config| {
            config.model_provider_id = GCP_PROVIDER_ID.to_string();
            config.model_provider = provider;
        })
        .build_with_auto_env(&server)
        .await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "say hello".into(),
            text_elements: Vec::new(),
        }]))
        .await?;

    let EventMsg::Error(error) =
        wait_for_event(&test.codex, |event| matches!(event, EventMsg::Error(_))).await
    else {
        unreachable!();
    };
    assert_eq!(
        error.message,
        "Google Cloud credentials are unavailable or expired. Run \
`gcloud auth application-default login` to reauthenticate."
    );
    assert!(response.requests().is_empty());

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vertex_guardian_requests_use_luna() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("parent-tool"),
                responses::ev_custom_tool_call_with_namespace(
                    "reviewed-tool",
                    "functions",
                    "exec",
                    r#"text(await tools.exec_command({cmd: "true", sandbox_permissions: "require_escalated", justification: "test"}));"#,
                ),
                responses::ev_completed("parent-tool"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("guardian-review"),
                responses::ev_assistant_message("guardian", r#"{"outcome":"deny"}"#),
                responses::ev_completed("guardian-review"),
            ]),
            responses::sse(vec![responses::ev_completed("parent-complete")]),
        ],
    )
    .await;
    let auth_fixture = ProviderAuthCommandFixture::fixed_token("vertex-access-token")?;
    let mut provider = ModelProviderInfo::create_gcp_provider();
    provider.base_url = Some(format!("{}/v1", server.uri()));
    provider.auth = Some(auth_fixture.auth());
    let test = test_codex()
        .with_model("gpt-6.1-sol")
        .with_config(move |config| {
            config.model_provider_id = GCP_PROVIDER_ID.to_string();
            config.model_provider = provider;
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
        })
        .build_with_auto_env(&server)
        .await?;

    let models = test.thread_manager.get_models_manager().try_list_models()?;
    insta::assert_debug_snapshot!(
        "gcp_model_picker",
        models
            .iter()
            .map(|model| (&model.model, model.show_in_picker, model.is_default))
            .collect::<Vec<_>>()
    );

    test.submit_text_turn("run a command").await?;

    let requests = response.requests();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.body_json()["model"].clone())
            .collect::<Vec<_>>(),
        vec![
            json!("gpt-6.1-sol"),
            json!("gpt-6-luna"),
            json!("gpt-6.1-sol")
        ]
    );
    let guardian_request = &requests[1];
    assert_eq!(guardian_request.path(), "/v1/responses");
    assert_eq!(
        guardian_request.header("authorization").as_deref(),
        Some("Bearer vertex-access-token")
    );

    Ok(())
}
