//! Exercises metadata pagination through persisted thread history.

use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::create_mock_responses_server_sequence_unchecked;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::UserInput;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;

const LIST: &str = "thread/turns/list";
const METADATA_LIST: &str = "thread/metadata/list";
const TIMEOUT: Duration = Duration::from_secs(30);

#[tokio::test]
async fn resumed_summary_continues_into_metadata_list() -> Result<()> {
    let queries: Vec<_> = (0..17).map(|i| format!("query {}", i % 16)).collect();
    let mut call = responses::ev_web_search_call_done("search-0", "completed", "source");
    call["item"]["action"]["queries"] = json!(queries);
    let model = create_mock_responses_server_sequence_unchecked(vec![responses::sse(vec![
        responses::ev_response_created("search"),
        call,
        responses::ev_assistant_message("answer", "Found it."),
        responses::ev_completed("search"),
    ])])
    .await;
    let home = TempDir::new()?;
    MockResponsesConfig::new(&model.uri()).write(home.path())?;
    let mut writer = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_args(&["-c", "web_search=\"live\""])
        .build_initialized()
        .await?;
    let thread = writer
        .start_thread(ThreadStartParams {
            history_mode: Some(ThreadHistoryMode::Paginated),
            ..Default::default()
        })
        .await?
        .thread;
    let (turn, saved) = complete_with_metadata(&mut writer, &thread.id).await?;
    let records = saved["data"].as_array().unwrap();
    assert_eq!(records[0]["record"]["query"], "source");
    assert!(records[1..].iter().all(|r| r["record"]["query"].is_null()));
    assert_eq!(
        records
            .iter()
            .map(|r| r["record"]["queries"][0].as_str().unwrap())
            .collect::<Vec<_>>(),
        queries
    );
    drop(writer);

    let mut reader = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    let resume = json!({"threadId": thread.id, "excludeTurns": true});
    rpc(&mut reader, "thread/resume", &resume).await?;
    let summary = json!({"threadId": thread.id, "itemsView": "summary"});
    let page = rpc(&mut reader, LIST, &summary).await?;
    let embedded = &page["data"][0]["metadata"];
    assert_eq!(embedded["data"], json!(records[..16]));
    let cursor = &embedded["nextCursor"];
    let scope = json!({"threadId": thread.id, "turnId": turn, "cursor": cursor});
    let rest = rpc(&mut reader, METADATA_LIST, &scope).await?;
    assert_eq!(
        rest,
        json!({"data": records[16..], "nextCursor": null, "unavailableTurnIds": []})
    );
    Ok(())
}

async fn complete_with_metadata(
    server: &mut TestAppServer,
    thread: &str,
) -> Result<(String, Value)> {
    let params = TurnStartParams {
        thread_id: thread.to_string(),
        input: vec![UserInput::Text {
            text: "Find the source.".into(),
            text_elements: Vec::new(),
        }],
        ..Default::default()
    };
    let completed = server.start_turn_and_wait_for_completion(params).await?;
    let turn = completed.turn.id;
    let params = json!({"threadId": thread, "turnId": turn});
    timeout(TIMEOUT, async {
        loop {
            let page = rpc(server, METADATA_LIST, &params).await?;
            if page["unavailableTurnIds"] == json!([]) {
                return Ok((turn, page));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

async fn rpc(server: &mut TestAppServer, method: &str, params: &Value) -> Result<Value> {
    let id = server
        .send_raw_request(method, Some(params.clone()))
        .await?;
    timeout(TIMEOUT, server.read_response(id)).await?
}
