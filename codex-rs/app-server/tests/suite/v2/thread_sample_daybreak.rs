//! Check composer prediction selections at the Responses transport boundary.

use super::*;

use crate::suite::v2::account::respond_to_refresh_request;
use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::routing::post;
use codex_app_server_protocol::CyberAccessProgram;
use codex_app_server_protocol::CyberAccessProgram::DaybreakBlue;
use codex_app_server_protocol::CyberAccessProgram::DaybreakRed;
use codex_app_server_protocol::CyberAccessProgram::Standard;
use core_test_support::skip_if_no_network;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use test_case::test_case;
use tokio::sync::Notify;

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

async fn post_count(server: &wiremock::MockServer) -> usize {
    server
        .received_requests()
        .await
        .expect("mock server records requests")
        .iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/v1/responses")
        .count()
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

async fn rejects(app: &mut TestAppServer, params: Value, message: &str) -> Result<()> {
    let request_id = app.send_request("thread/sample", Some(params)).await?;
    expect_rejection(app, request_id, message).await
}

const UNAVAILABLE: &str = "access program is unavailable";

async fn expect_rejection(app: &mut TestAppServer, request_id: i64, message: &str) -> Result<()> {
    let err = timeout(
        WAIT,
        app.read_stream_until_error_message(RequestId::Integer(request_id)),
    )
    .await??;
    assert!(err.error.message.contains(message), "{:?}", err.error);
    Ok(())
}

#[test_case(ThreadHistoryMode::Legacy)]
#[test_case(ThreadHistoryMode::Paginated)]
#[tokio::test]
async fn predictions_track_completed_selections(mode: ThreadHistoryMode) -> Result<()> {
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
        expected.extend([wire, wire]);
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

#[tokio::test]
async fn prediction_rejects_changed_source_or_target() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_sse_server().await;
    let response = responses::sse_response(responses::sse(events()));
    let requests = responses::mount_response_sequence(
        &server,
        vec![response.clone(), response, ResponseTemplate::new(/*s*/ 401)],
    )
    .await;
    let home = TempDir::new()?;
    let mut app = app(&home, &server.uri()).await?;
    let id = parent(&mut app, json!({})).await?;
    let old = source(&mut app, &id, Some(DaybreakRed)).await?;
    let params = source(&mut app, &id, Some(Standard)).await?;
    rejects(&mut app, old, "latest finished turn").await?;
    for key in ["prediction_source_turn_id", "prediction_source_thread_id"] {
        let mut mismatched = params.clone();
        mismatched["responsesapiClientMetadata"][key] = json!("another");
        rejects(&mut app, mismatched, "prediction source must match").await?;
    }
    // Switch workspaces during 401 recovery, after the program has passed fork admission.
    let request = app
        .send_request("thread/sample", Some(params.clone()))
        .await?;
    respond_to_refresh_request(
        &mut app,
        &token("other-workspace")?,
        "other-workspace",
        Some("pro"),
    )
    .await?;
    expect_rejection(&mut app, request, UNAVAILABLE).await?;
    rejects(&mut app, params, UNAVAILABLE).await?;
    assert_programs(
        &requests,
        &[Some("daybreak_red"), Some("standard"), Some("standard")],
    );
    assert_eq!(post_count(&server).await, 3);
    Ok(())
}

#[test_case(json!({"model": SAMPLE_MODEL}), DaybreakRed, "daybreak_red"; "blue cannot replace red")]
#[test_case(json!({"model": "gpt-5.4-unlisted"}), DaybreakRed, "daybreak_red"; "prefix match")]
#[test_case(
    json!({"config": {"features.api_key_model_discovery": false}}),
    DaybreakBlue, "daybreak_blue"; "isolated catalog"
)]
#[tokio::test]
async fn prediction_requires_advertised_selection(
    settings: Value,
    program: CyberAccessProgram,
    wire: &str,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_sse_server().await;
    let requests = responses::mount_sse_once(&server, responses::sse(events())).await;
    let home = TempDir::new()?;
    let mut app = app(&home, &server.uri()).await?;
    let id = parent(&mut app, settings).await?;
    let params = source(&mut app, &id, Some(program)).await?;
    rejects(&mut app, params, UNAVAILABLE).await?;
    assert_programs(&requests, &[Some(wire)]);
    assert_eq!(post_count(&server).await, 1);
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
async fn websocket_prediction_tracks_in_progress_selection(mode: ThreadHistoryMode) -> Result<()> {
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
        if wire.is_some() {
            let mut incompatible = params.clone();
            incompatible["model"] = SAMPLE_MODEL.into();
            rejects(&mut app, incompatible, UNAVAILABLE).await?;
            assert_eq!(server.connections().len(), index + 1);
        }
        sample(&mut app, &params).await?;
        let frames = server.connections()[index + 1..]
            .iter()
            .flatten()
            .map(responses::WebSocketRequest::body_json)
            .collect::<Vec<_>>();
        assert!(frames.iter().any(|r| r["generate"] != false));
        for frame in frames {
            assert_program(&frame, wire);
        }
        release.send(()).expect("source turn waiting");
        finish_source(&mut app, &params).await?;
    }
    Ok(())
}

#[test_case(ResponseTemplate::new(/*s*/ 503), "/v1/responses"; "service unavailable")]
#[test_case(
    ResponseTemplate::new(/*s*/ 307).insert_header("location", "/redirected/responses"),
    "/redirected/responses"; "same origin redirect"
)]
#[tokio::test]
async fn prediction_preserves_selection_on_http_replay(
    first_attempt: ResponseTemplate,
    expected_path: &str,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_sse_server().await;
    let response = responses::sse_response(responses::sse(events()));
    let requests = responses::mount_response_sequence(
        &server,
        vec![response.clone(), first_attempt, response],
    )
    .await;
    let home = TempDir::new()?;
    let mut app = app(&home, &server.uri()).await?;
    let id = parent(&mut app, json!({})).await?;
    let params = source(&mut app, &id, Some(Standard)).await?;
    sample(&mut app, params).await?;
    assert_programs(&requests, &[Some("standard"); 3]);
    assert_eq!(requests.requests()[2].path(), expected_path);
    Ok(())
}

#[tokio::test]
async fn prediction_rechecks_shared_catalog_after_auth_refresh() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let home = TempDir::new()?;
    let held = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let posts = Arc::new(AtomicUsize::new(0));
    // The third POST is an independent turn that publishes the new models ETag.
    let catalog_posts = Arc::clone(&posts);
    let catalog = get(move || async move {
        let refreshed = catalog_posts.load(Ordering::SeqCst) >= 3;
        let programs = if refreshed {
            &["standard"][..]
        } else {
            &["standard", "daybreak_blue"][..]
        };
        let model = model("gpt-5.4", programs);
        (
            [("etag", if refreshed { "v2" } else { "v1" })],
            axum::Json(json!({"models":[model]})),
        )
    });
    let handler = {
        let posts = Arc::clone(&posts);
        let held = Arc::clone(&held);
        let release = Arc::clone(&release);
        post(move || async move {
            let n = posts.fetch_add(1, Ordering::SeqCst);
            if n == 1 {
                held.notify_one();
                release.notified().await;
                return StatusCode::UNAUTHORIZED.into_response();
            }
            (
                [
                    ("content-type", "text/event-stream"),
                    ("x-models-etag", if n == 0 { "v1" } else { "v2" }),
                ],
                responses::sse_completed("done"),
            )
                .into_response()
        })
        .get(|| async { StatusCode::UPGRADE_REQUIRED })
    };
    let router = Router::new()
        .route("/v1/models", catalog)
        .route("/v1/responses", handler);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let uri = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, router).await });
    let mut app = configured_app(&home, &uri, "").await?;
    let id = parent(&mut app, json!({})).await?;
    let other = parent(&mut app, json!({})).await?;
    let params = source(&mut app, &id, Some(DaybreakBlue)).await?;
    let request = app
        .send_request("thread/sample", Some(params.clone()))
        .await?;
    timeout(WAIT, held.notified()).await?;
    source(&mut app, &other, /*program*/ None).await?;
    // Verify the withdrawal reached a fresh prediction before forcing a new Core dispatch.
    rejects(&mut app, params, UNAVAILABLE).await?;
    release.notify_one();
    respond_to_refresh_request(&mut app, &token("workspace")?, "workspace", Some("pro")).await?;
    expect_rejection(&mut app, request, UNAVAILABLE).await?;
    assert_eq!(posts.load(Ordering::SeqCst), 3);
    Ok(())
}

#[tokio::test]
async fn model_switch_invalidates_prediction_for_the_completed_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_sse_server().await;
    let requests = responses::mount_sse_sequence(
        &server,
        vec![
            app_test_support::create_request_user_input_sse_response("pause")?,
            responses::sse_completed("source-model-b"),
        ],
    )
    .await;
    let home = TempDir::new()?;
    let mut app = app(&home, &server.uri()).await?;
    let id = parent(&mut app, json!({})).await?;
    let params = begin_source(&mut app, &id, Some(DaybreakBlue)).await?;
    let request = timeout(WAIT, app.read_stream_until_request_message()).await??;
    let ServerRequest::ToolRequestUserInput { request_id, .. } = request else {
        anyhow::bail!("expected paused turn, received {request:?}");
    };
    let update = app
        .send_raw_request(
            "turn/settings/update",
            Some(json!({
                "threadId": id, "turnId":params["expectedTurnId"], "model": SAMPLE_MODEL
            })),
        )
        .await?;
    let result: Value = app.read_response(update).await?;
    assert_eq!(result, json!({"status": "applied"}));
    app.send_response(
        request_id,
        json!({"answers": {"confirm_path": {"answers": ["Yes (Recommended)"]}}}),
    )
    .await?;
    finish_source(&mut app, &params).await?;
    rejects(&mut app, params, UNAVAILABLE).await?;
    let models = requests
        .requests()
        .iter()
        .map(|request| request.body_json()["model"].clone())
        .collect::<Vec<_>>();
    assert_eq!(models, [json!("gpt-5.4"), json!(SAMPLE_MODEL)]);
    Ok(())
}
