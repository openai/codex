//! Check composer prediction selections at the Responses transport boundary.

use super::*;

use codex_app_server_protocol::CyberAccessProgram;
use codex_app_server_protocol::CyberAccessProgram::DaybreakBlue;
use codex_app_server_protocol::CyberAccessProgram::DaybreakRed;
use codex_app_server_protocol::CyberAccessProgram::Standard;
use codex_app_server_protocol::ExperimentalFeatureEnablementSetParams;
use codex_app_server_protocol::ExperimentalFeatureEnablementSetResponse;
use core_test_support::skip_if_no_network;
use pretty_assertions::assert_eq;
use test_case::test_case;

const SELECTIONS: [(Option<CyberAccessProgram>, Option<&str>); 4] = [
    (Some(DaybreakRed), Some("daybreak_red")),
    (Some(DaybreakBlue), Some("daybreak_blue")),
    (None, None),
    (Some(Standard), Some("standard")),
];

fn model(slug: &str, programs: &[&str]) -> Value {
    let mut model = json!(codex_models_manager::model_info::model_info_from_slug(slug));
    model["available_access_programs"] = json!({"cyber":programs});
    model
}

async fn app(home: &TempDir, uri: &str) -> Result<TestAppServer> {
    let catalog = home.path().join("models.json");
    let models = json!({"models":[
        model("gpt-5.4", &["standard","daybreak_blue","daybreak_red"]),
        model(SAMPLE_MODEL, &["standard","daybreak_blue"]),
    ]});
    std::fs::write(&catalog, models.to_string())?;
    let catalog = format!("model_catalog_json = {}", serde_json::to_string(&catalog)?);
    configured_app(home, uri, &catalog).await
}

async fn configured_app(home: &TempDir, uri: &str, catalog: &str) -> Result<TestAppServer> {
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"model = "gpt-5.4"
{catalog}
openai_base_url = "{uri}/v1"
cli_auth_credentials_store = "file"
[features]
daybreak_program_propagation = true
step_model_switching = true
default_mode_request_user_input = true
"#
        ),
    )?;
    let mut app = TestAppServer::builder()
        .with_mock_chatgpt_backend()
        .with_codex_home(home.path())
        .without_managed_config()
        .build_initialized_with_timeout(WAIT)
        .await?;
    let login = app
        .send_chatgpt_auth_tokens_login_request(
            token("workspace")?,
            "workspace".to_owned(),
            Some("pro".to_owned()),
        )
        .await?;
    let _: Value = app.read_response(login).await?;
    Ok(app)
}

fn token(workspace: &str) -> Result<String> {
    app_test_support::encode_id_token(
        &app_test_support::ChatGptIdTokenClaims::new()
            .chatgpt_user_id("user")
            .chatgpt_account_id(workspace),
    )
}

async fn parent(app: &mut TestAppServer, params: Value) -> Result<String> {
    let params: ThreadStartParams = serde_json::from_value(params)?;
    let enrolled = params.daybreak_program_propagation_enrolled.unwrap_or(true);
    let thread = app.start_thread(params).await?.thread;
    assert_eq!(thread.daybreak_program_propagation_enrolled, Some(enrolled));
    Ok(thread.id)
}

// Exercise the desktop JSON-RPC shape directly so marker variations stay visible.
async fn begin_source(
    app: &mut TestAppServer,
    id: &str,
    program: Option<CyberAccessProgram>,
) -> Result<Value> {
    let start = app
        .send_turn_start_request(TurnStartParams {
            thread_id: id.to_owned(),
            input: input("Source"),
            cyber_access_program: program,
            ..Default::default()
        })
        .await?;
    let started: TurnStartResponse = app.read_response(start).await?;
    let turn = started.turn.id;
    Ok(json!({
        "threadId": id,
        "expectedTurnId": turn,
        "prompt":"Predict",
        "turnTrigger":"composer_predictions",
        "threadSource":"composer_predictions",
        "responsesapiClientMetadata":{
            "prediction_source_thread_id":id,
            "prediction_source_turn_id":turn
        }
    }))
}

async fn finish_source(app: &mut TestAppServer, params: &Value) -> Result<()> {
    let completed: TurnCompletedNotification =
        timeout(WAIT, app.read_notification("turn/completed")).await??;
    assert_eq!(completed.thread_id, params["threadId"]);
    assert_eq!(completed.turn.id, params["expectedTurnId"]);
    assert_eq!(completed.turn.status, TurnStatus::Completed);
    Ok(())
}

async fn source(
    app: &mut TestAppServer,
    id: &str,
    program: Option<CyberAccessProgram>,
) -> Result<Value> {
    let params = begin_source(app, id, program).await?;
    finish_source(app, &params).await?;
    Ok(params)
}

fn events() -> Vec<Value> {
    vec![responses::ev_completed("response")]
}

fn assert_program(body: &Value, expected: Option<&str>) {
    let expected = expected.map(|name| json!({"cyber": name}));
    assert_eq!(body.get("access_programs"), expected.as_ref());
}

fn assert_programs(mock: &responses::ResponseMock, expected: &[Option<&str>]) {
    let requests = mock.requests();
    assert_eq!(requests.len(), expected.len());
    for (request, name) in requests.iter().zip(expected) {
        assert_program(&request.body_json(), *name);
    }
}

#[test_case(true, None; "model discovery changed after startup")]
#[test_case(false, Some(SAMPLE_MODEL); "prediction uses a different model")]
#[tokio::test]
async fn composer_prediction_succeeds_after_completed_standard_turn(
    change_discovery: bool,
    prediction_model: Option<&str>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_sse_server().await;
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(events()),
            responses::sse(vec![
                responses::ev_assistant_message("msg", "Tell me more"),
                responses::ev_completed("prediction"),
            ]),
        ],
    )
    .await;
    let home = TempDir::new()?;
    let mut app = app(&home, &server.uri()).await?;

    // Desktop can change discovery after the server creates its startup model catalog.
    if change_discovery {
        let feature = Feature::ApiKeyModelDiscovery;
        let enabled = !feature.default_enabled();
        let id = app
            .send_experimental_feature_enablement_set_request(
                ExperimentalFeatureEnablementSetParams {
                    enablement: [(feature.key().to_owned(), enabled)].into(),
                },
            )
            .await?;
        let applied: ExperimentalFeatureEnablementSetResponse =
            timeout(WAIT, app.read_response(id)).await??;
        assert_eq!(applied.enablement[feature.key()], enabled);
    }

    let thread = parent(
        &mut app,
        json!({"historyMode": ThreadHistoryMode::Paginated}),
    )
    .await?;
    let mut params = source(&mut app, &thread, Some(Standard)).await?;
    if let Some(model) = prediction_model {
        params["model"] = json!(model);
    }
    let result = sample(&mut app, params).await?;
    assert_eq!(result.text.as_deref(), Some("Tell me more"));

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let source_body = requests[0].body_json();
    assert_program(&source_body, Some("standard"));
    assert_eq!(source_body["model"], json!("gpt-5.4"));
    assert_eq!(
        requests[1].body_json()["model"],
        json!(prediction_model.unwrap_or("gpt-5.4"))
    );
    Ok(())
}

#[test_case(ThreadHistoryMode::Legacy)]
#[test_case(ThreadHistoryMode::Paginated)]
#[tokio::test]
async fn completed_source_and_prediction_selections(mode: ThreadHistoryMode) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_sse_server().await;
    let requests = responses::mount_sse_sequence(&server, vec![responses::sse(events()); 12]).await;
    let home = TempDir::new()?;
    let mut app = app(&home, &server.uri()).await?;
    let id = parent(&mut app, json!({"daybreakEnabled":true,"historyMode":mode})).await?;
    let mut expected = Vec::new();
    for (program, wire) in SELECTIONS {
        let params = source(&mut app, &id, program).await?;
        sample(&mut app, params.clone()).await?;
        expected.extend([wire, None]);
        if wire == Some("standard") {
            for (key, value) in [
                ("turnTrigger", Value::Null),
                ("threadSource", Value::Null),
                ("threadSource", json!("unrelated")),
                ("responsesapiClientMetadata", Value::Null),
            ] {
                let mut unmarked = params.clone();
                unmarked[key] = value;
                sample(&mut app, unmarked).await?;
                expected.push(None);
            }
        }
    }
    assert_programs(&requests, &expected);
    Ok(())
}

#[test_case(false; "opt out")]
#[test_case(true; "cold resume")]
#[tokio::test]
async fn prediction_requires_live_enrollment(resume: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_sse_server().await;
    let requests = responses::mount_sse_sequence(&server, vec![responses::sse(events()); 2]).await;
    let home = TempDir::new()?;
    let mut client = app(&home, &server.uri()).await?;
    let id = parent(
        &mut client,
        json!({"daybreakProgramPropagationEnrolled":resume}),
    )
    .await?;
    let params = source(&mut client, &id, Some(DaybreakBlue)).await?;
    if resume {
        client.shutdown_gracefully().await?;
        client = app(&home, &server.uri()).await?;
        let resume = client
            .send_request("thread/resume", Some(json!({"threadId":id})))
            .await?;
        let resumed: Value = client.read_response(resume).await?;
        assert_eq!(
            resumed["thread"]["daybreakProgramPropagationEnrolled"],
            false
        );
    }
    sample(&mut client, params).await?;
    assert_programs(&requests, &[Some("daybreak_blue"), None]);
    Ok(())
}

#[test_case(ThreadHistoryMode::Legacy)]
#[test_case(ThreadHistoryMode::Paginated)]
#[tokio::test]
async fn websocket_in_progress_source_and_prediction_selections(
    mode: ThreadHistoryMode,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let parent_done = responses::ev_completed("parent");
    let connections = SELECTIONS
        .iter()
        .flat_map(|_| [vec![events(), vec![parent_done.clone()]], vec![events(); 2]])
        .collect();
    let server = responses::start_websocket_server(connections).await;
    let home = TempDir::new()?;
    let mut app = app(&home, &server.uri().replacen("ws://", "http://", 1)).await?;
    for (program, wire) in SELECTIONS {
        let index = server.connections().len();
        let release = server.gate_response_event(&parent_done);
        let id = parent(&mut app, json!({"historyMode":mode})).await?;
        // Request 0 prewarms the parent. Hold request 1 until the prediction completes.
        timeout(WAIT, server.wait_for_request(index, /*request_index*/ 0)).await?;
        let mut params = begin_source(&mut app, &id, program).await?;
        let parent = timeout(WAIT, server.wait_for_request(index, /*request_index*/ 1))
            .await?
            .body_json();
        assert_program(&parent, wire);
        params["allowInProgressTurn"] = true.into();
        sample(&mut app, &params).await?;
        let frames = server.connections()[index + 1..]
            .iter()
            .flatten()
            .map(responses::WebSocketRequest::body_json)
            .collect::<Vec<_>>();
        assert!(frames.iter().any(|r| r["generate"] != false));
        for frame in frames {
            assert_program(&frame, /*expected*/ None);
        }
        release.send(()).expect("source turn waiting");
        finish_source(&mut app, &params).await?;
    }
    Ok(())
}
