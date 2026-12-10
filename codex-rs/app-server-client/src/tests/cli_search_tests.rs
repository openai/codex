//! Local CLI Search MCP preferences at thread launch.
use super::*;
use pretty_assertions::assert_eq;
use serde_json::json;

fn request(method: &str, params: serde_json::Value) -> ClientRequest {
    serde_json::from_value(json!({"id": 1, "method": method, "params": params})).unwrap()
}

#[tokio::test]
async fn embedded_exec_applies_search_preference_at_thread_start() {
    let client = start_test_client_with_options(
        SessionSource::Exec,
        DEFAULT_IN_PROCESS_CHANNEL_CAPACITY,
        &[Feature::PreferSearchMcp],
    )
    .await;
    let started: ThreadStartResponse = client
        .request_typed(request("thread/start", json!({"ephemeral": true})))
        .await
        .unwrap();

    // Only a thread routed to Search MCP requires a model step for raw web_run.
    let call = request(
        "mcpServer/tool/call",
        json!({
            "threadId": started.thread.id,
            "server": "codex_apps",
            "tool": "search_service.web_run",
            "arguments": {}
        }),
    );
    let error = client.request(call).await.unwrap().unwrap_err();
    assert!(error.message.contains("executing model step"), "{error:?}");
    client.shutdown().await.unwrap();
}

#[test]
fn search_preference_respects_explicit_choices_and_isolated_requests() {
    for (method, params, expected) in [
        ("thread/start", json!({"useSearchMcp": false}), Some(false)),
        ("thread/resume", json!({"threadId":"source"}), Some(true)),
        ("thread/fork", json!({"threadId":"source"}), Some(true)),
        (
            "thread/fork",
            json!({"threadId":"source","experimentalPredictionMode":true,"ephemeral":true}),
            None,
        ),
        (
            "thread/start",
            json!({"threadSource":ThreadSource::Feature("temporary".into()),"environments":[]}),
            None,
        ),
    ] {
        let mut request = request(method, params);
        apply_search_preference(&mut request);
        assert_eq!(json!(request)["params"]["useSearchMcp"], json!(expected));
    }
}
