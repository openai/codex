//! Exercises metadata pagination and disclosure through persisted thread history.

use anyhow::Context;
use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::create_final_assistant_message_sse_response;
use app_test_support::create_mock_responses_server_sequence_unchecked;
use app_test_support::write_models_cache_with_models;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::UserInput;
use codex_models_manager::model_info::model_info_from_slug;
use codex_protocol::openai_models::ApplyPatchToolType;
use codex_utils_absolute_path::test_support::PathExt;
use codex_utils_path_uri::LegacyAppPathString;
use core_test_support::responses;
use core_test_support::skip_if_remote;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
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
    let mut events = vec![responses::ev_response_created("search")];
    events.extend((0..17).map(|i| {
        responses::ev_web_search_call_done(&format!("search-{i}"), "completed", "source")
    }));
    events.extend([
        responses::ev_assistant_message("answer", "Found it."),
        responses::ev_completed("search"),
    ]);
    let model = create_mock_responses_server_sequence_unchecked(vec![responses::sse(events)]).await;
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
    assert_eq!(records.len(), 17);
    for (i, entry) in records.iter().enumerate() {
        assert_eq!(entry["sourceItemId"], format!("search-{i}"));
        assert_eq!(entry["record"]["query"], "source");
    }
    drop(writer);

    let mut reader = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    let resume = json!({"threadId": thread.id, "excludeTurns": true});
    let summary = json!({"threadId": thread.id, "itemsView": "summary"});
    let preview = rpc(&mut reader, LIST, &summary).await?;
    let revision = &preview["itemsRevision"];
    assert!(revision.is_string());
    let resumed = rpc(&mut reader, "thread/resume", &resume).await?;
    assert_eq!(&resumed["itemsRevision"], revision);
    let embedded = &preview["data"][0]["metadata"];
    assert_eq!(embedded["data"], json!(records[..16]));
    let cursor = &embedded["nextCursor"];
    let scope = json!({"threadId": thread.id, "turnId": turn, "cursor": cursor});
    let rest = rpc(&mut reader, METADATA_LIST, &scope).await?;
    assert_eq!(
        rest,
        json!({"data": records[16..], "nextCursor": null, "unavailableTurnIds": []})
    );
    let headers = json!({
        "threadId": thread.id,
        "itemsView": "notLoaded",
        "cursor": resumed["turnsBackwardsCursor"],
    });
    let refresh = rpc(&mut reader, LIST, &headers).await?;
    assert_eq!(&refresh["itemsRevision"], revision);
    assert_eq!(refresh["data"][0]["id"], turn);
    assert_eq!(refresh["data"][0]["status"], "completed");
    assert!(refresh["data"][0]["metadata"].is_null());
    drop(reader);

    let mut stable = TestAppServer::builder()
        .with_codex_home(home.path())
        .build()
        .await?;
    let info = codex_app_server_protocol::ClientInfo {
        name: app_test_support::DEFAULT_CLIENT_NAME.into(),
        title: None,
        version: "0.1.0".into(),
    };
    stable
        .initialize_with_capabilities(info, /*capabilities*/ None)
        .await?;
    let page = rpc(&mut stable, LIST, &summary).await?;
    assert_eq!(page["data"][0]["id"], turn);
    assert!(page["data"][0]["metadata"].is_null());
    assert!(page["itemsRevision"].is_null());
    Ok(())
}

#[tokio::test]
async fn repeated_reverts_keep_metadata_only_for_visible_turns() -> Result<()> {
    let replies = (0..5)
        .map(|i| {
            let id = format!("search-{i}");
            responses::sse(vec![
                responses::ev_response_created(&id),
                responses::ev_web_search_call_done(&id, "completed", &id),
                responses::ev_web_search_call_done(&format!("{id}-more"), "completed", &id),
                responses::ev_assistant_message(&format!("answer-{i}"), "Found it."),
                responses::ev_completed(&id),
            ])
        })
        .collect();
    let model = create_mock_responses_server_sequence_unchecked(replies).await;
    let home = TempDir::new()?;
    MockResponsesConfig::new(&model.uri()).write(home.path())?;
    let mut server = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_args(&["-c", "web_search=\"live\""])
        .build_initialized()
        .await?;
    let thread = server
        .start_thread(ThreadStartParams {
            history_mode: Some(ThreadHistoryMode::Paginated),
            ..Default::default()
        })
        .await?
        .thread
        .id;
    let mut kept = vec![complete_with_metadata(&mut server, &thread).await?];
    let page = rpc(
        &mut server,
        METADATA_LIST,
        &json!({"threadId": thread, "limit": 1}),
    )
    .await?;
    for _ in 0..2 {
        let (discard, _) = complete_with_metadata(&mut server, &thread).await?;
        rpc(
            &mut server,
            "thread/revert",
            &json!({"threadId": thread, "beforeTurnId": discard}),
        )
        .await?;
        kept.push(complete_with_metadata(&mut server, &thread).await?);
    }
    drop(server);
    let mut server = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    let summary = rpc(
        &mut server,
        LIST,
        &json!({"threadId": thread, "itemsView": "summary", "sortDirection": "desc"}),
    )
    .await?;
    let turns = summary["data"].as_array().unwrap();
    assert_eq!(turns.len(), kept.len());
    for (row, (id, saved)) in turns.iter().zip(kept.iter().rev()) {
        assert_eq!(row["id"], *id);
        assert_eq!(row["metadata"]["data"], saved["data"]);
    }
    let rest = rpc(
        &mut server,
        METADATA_LIST,
        &json!({"threadId": thread, "cursor": page["nextCursor"]}),
    )
    .await?;
    assert_eq!(rest["data"], json!([kept[0].1["data"][1]]));
    Ok(())
}

const DELEGATION: &str = "<codex_delegation>
    <source_thread_id>11111111-1111-4111-8111-111111111111</source_thread_id>
    <input>Check the build.</input>
</codex_delegation>";

#[test_case::test_case("codex_app", "send_message_to_thread", DELEGATION, None, false; "desktop")]
#[test_case::test_case("codex_tui", "create_thread", DELEGATION, None, false; "tui")]
#[test_case::test_case("tasks", "assign", "Check the build.", Some("delegation"), false; "delegation")]
#[test_case::test_case("tasks", "assign", "Check the build.", Some("automation"), false; "automation")]
#[test_case::test_case("codex_app", "send_message_to_thread", DELEGATION, Some("toolResult"), false; "receipt")]
#[test_case::test_case("tasks", "assign", "Check the build.", Some("delegation"), true; "steered delegation")]
#[test_case::test_case("codex_app", "send_message_to_thread", DELEGATION, None, true; "steered legacy delivery")]
#[tokio::test]
async fn tool_output_summary_when_the_user_steers(
    namespace: &str,
    name: &str,
    output: &str,
    kind: Option<&str>,
    is_steer: bool,
) -> Result<()> {
    let (release, gate) = tokio::sync::oneshot::channel();
    let (finish, answer_gate) = tokio::sync::oneshot::channel();
    let (model, _completions) = start_streaming_sse_server(vec![
        vec![StreamingSseChunk {
            gate: Some(gate),
            body: responses::sse(vec![
                responses::ev_response_created("first"),
                responses::ev_completed("first"),
            ]),
        }],
        vec![StreamingSseChunk {
            gate: Some(answer_gate),
            body: create_final_assistant_message_sse_response("Done.")?,
        }],
    ])
    .await;
    let home = TempDir::new()?;
    MockResponsesConfig::new(model.uri()).write(home.path())?;
    let mut server = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    let thread = server
        .start_thread(ThreadStartParams {
            history_mode: Some(ThreadHistoryMode::Paginated),
            ..Default::default()
        })
        .await?
        .thread
        .id;
    let mut start = json!({
        "threadId": thread, "input": [],
        "toolOutput": {"namespace": namespace, "name": name, "output": output}
    });
    if let Some(kind) = kind {
        start["toolOutput"]["kind"] = json!(kind);
    }
    // A context-only turn has no visible opening item. A second turn/start steers it.
    let context_only = json!({
        "threadId": thread, "input": [],
        "additionalContext": {"browser_tabs": {"kind": "untrusted", "value": "Build log"}}
    });
    let initial = if is_steer { &context_only } else { &start };
    let started = rpc(&mut server, "turn/start", initial).await?;
    let turn = started["turn"]["id"].as_str().context("started turn ID")?;
    timeout(TIMEOUT, model.wait_for_request_count(/*count*/ 1)).await?;
    if is_steer {
        let delivery = rpc(&mut server, "turn/start", &start).await?;
        assert_eq!(delivery["turn"]["id"], turn);
    }
    let steer = json!({
        "threadId": thread, "expectedTurnId": turn, "clientUserMessageId": "steer",
        "input": [{"type": "text", "text": "Only report failures.", "text_elements": []}]
    });
    rpc(&mut server, "turn/steer", &steer).await?;
    assert!(release.send(()).is_ok(), "mock model response gate closed");

    // Reconnect after the steer is visible but before the model finishes the turn.
    let opening: Value = timeout(TIMEOUT, server.read_notification("item/completed")).await??;
    let steered: Value = timeout(TIMEOUT, server.read_notification("item/completed")).await??;
    assert_eq!(opening["item"]["output"], output);
    assert_eq!(opening["item"]["kind"], json!(kind));
    assert_eq!(steered["item"]["clientId"], "steer");
    let resume = json!({
        "threadId": thread, "excludeTurns": true, "initialTurnsPage": {"itemsView": "summary"}
    });
    let resumed = rpc(&mut server, "thread/resume", &resume).await?;
    let running = &resumed["initialTurnsPage"]["data"][0];
    assert_eq!(running["id"], turn);
    assert_eq!(running["status"], "inProgress");
    let opens_turn = !is_steer && kind != Some("toolResult");
    let expected = if opens_turn {
        &opening["item"]
    } else {
        &steered["item"]
    };
    assert_eq!(running["items"], json!([expected]));

    assert!(finish.send(()).is_ok(), "mock answer gate closed");
    timeout(
        TIMEOUT,
        server.read_stream_until_notification_message("turn/completed"),
    )
    .await??;
    let metadata = if opens_turn {
        Some(wait_for_metadata(&mut server, &thread, turn).await?)
    } else {
        None
    };
    let full = rpc(
        &mut server,
        LIST,
        &json!({"threadId": thread, "itemsView": "full"}),
    )
    .await?;
    let summary = rpc(
        &mut server,
        LIST,
        &json!({"threadId": thread, "itemsView": "summary"}),
    )
    .await?;
    let items = full["data"][0]["items"]
        .as_array()
        .context("full turn items")?;
    let [prompt, user, answer] = items.as_slice() else {
        panic!("expected tool output, steer and answer: {full}");
    };
    assert_eq!(prompt["output"], output);
    assert_eq!(prompt["kind"], json!(kind));
    if is_steer {
        assert_eq!(prompt["isSteer"], true);
    }
    let Some(metadata) = metadata else {
        // A receipt or a mid-turn delivery requires full history.
        assert_eq!(&summary["data"][0]["items"][0], user);
        assert!(summary["data"][0]["metadata"].is_null());
        return Ok(());
    };
    assert_eq!(summary["data"][0]["items"], json!([prompt, answer]));
    let records = metadata["data"]
        .as_array()
        .context("turn metadata records")?;
    let [entry] = records.as_slice() else {
        panic!("expected a single steer: {metadata}");
    };
    assert_eq!(entry["sourceItemId"], user["id"]);
    assert_eq!(
        entry["record"],
        json!({
            "type": "steer", "contentIndex": 0, "clientId": "steer", "input": user["content"][0]
        })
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
    let page = wait_for_metadata(server, thread, &turn).await?;
    Ok((turn, page))
}

async fn wait_for_metadata(server: &mut TestAppServer, thread: &str, turn: &str) -> Result<Value> {
    let params = json!({"threadId": thread, "turnId": turn});
    timeout(TIMEOUT, async {
        loop {
            let page = rpc(server, METADATA_LIST, &params).await?;
            if page["unavailableTurnIds"] == json!([]) {
                return Ok(page);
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

#[tokio::test]
async fn completed_file_metadata_discloses_the_ordered_original_patches() -> Result<()> {
    skip_if_remote!(Ok(()), "file edit metadata uses a local workspace fixture");
    let patches = [
        "*** Begin Patch
*** Update File: old.txt
*** Move to: new.txt
@@
-a
-b
+A
+B
*** Update File: reverted.txt
@@
-original
+changed
*** Add File: empty.txt
*** Add File: left/Cargo.toml
+one
*** Add File: right/Cargo.toml
+one
+two
*** End Patch",
        "*** Begin Patch
*** Update File: new.txt
@@
-A
+a
 B
*** Update File: reverted.txt
@@
-changed
+original
*** End Patch",
    ];
    let mut model_replies = Vec::new();
    for (index, patch) in patches.into_iter().enumerate() {
        let id = format!("patch-{index}");
        model_replies.push(responses::sse(vec![
            responses::ev_response_created(&id),
            responses::ev_apply_patch_custom_tool_call(&id, patch),
            responses::ev_completed(&id),
        ]));
    }
    model_replies.push(responses::sse(vec![
        responses::ev_response_created("done"),
        responses::ev_assistant_message("answer", "Done"),
        responses::ev_completed("done"),
    ]));
    let model = create_mock_responses_server_sequence_unchecked(model_replies).await;
    let home = TempDir::new()?;
    let workspace_root = TempDir::new()?;
    let workspace = workspace_root.path().abs().canonicalize()?.into_path_buf();
    std::fs::write(workspace.join("old.txt"), "a\nb\n")?;
    std::fs::write(workspace.join("reverted.txt"), "original\n")?;
    MockResponsesConfig::new(&model.uri())
        .with_sandbox_mode("danger-full-access")
        .write(home.path())?;
    let mut model_info = model_info_from_slug("mock-model");
    model_info.apply_patch_tool_type = Some(ApplyPatchToolType::Freeform);
    write_models_cache_with_models(home.path(), vec![model_info]).await?;
    let mut writer = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    let mut environment = writer.auto_env_params()?;
    environment.cwd = LegacyAppPathString::from_path(&workspace);
    let id = writer
        .send_thread_start_request(ThreadStartParams {
            cwd: Some(workspace.to_string_lossy().into_owned()),
            environments: Some(vec![environment]),
            history_mode: Some(ThreadHistoryMode::Paginated),
            ..Default::default()
        })
        .await?;
    let ThreadStartResponse { thread, .. } = timeout(TIMEOUT, writer.read_response(id)).await??;
    let (turn, metadata) = complete_with_metadata(&mut writer, &thread.id).await?;
    let reply = rpc(
        &mut writer,
        LIST,
        &json!({"threadId": thread.id, "itemsView": "summary"}),
    )
    .await?;
    let embedded = &reply["data"][0]["metadata"];
    assert_eq!(embedded["data"], metadata["data"]);
    assert_eq!(metadata["unavailableTurnIds"], json!([]));
    let records = metadata["data"].as_array().unwrap();
    let ids: Vec<_> = records.iter().map(|r| r["sourceItemId"].clone()).collect();
    assert_eq!(json!(ids), json!(["patch-0", "patch-1"]));
    let file = |path: &str, renamed: Option<&str>, counts: Option<(u32, u32)>| {
        let path: std::path::PathBuf = path.split('/').collect();
        json!({"path": workspace.join(path), "renamedTo": renamed.map(|name| workspace.join(name)),
               "added": counts.map(|c| c.0), "removed": counts.map(|c| c.1)})
    };
    let expected = [
        vec![
            file("empty.txt", None, Some((0, 0))),
            file("left/Cargo.toml", None, Some((1, 0))),
            file("old.txt", Some("new.txt"), None),
            file("reverted.txt", None, None),
            file("right/Cargo.toml", None, Some((2, 0))),
        ],
        vec![
            file("new.txt", None, Some((1, 1))),
            file("reverted.txt", None, None),
        ],
    ];
    for (entry, files) in records.iter().zip(expected) {
        assert_eq!(
            entry["record"],
            json!({"type":"fileEdits","cwd":null,"files":files})
        );
    }
    let disclosed = rpc(
        &mut writer,
        "thread/items/read",
        &json!({"threadId": thread.id, "turnId": turn, "itemIds": ids}),
    )
    .await?;
    let originals = disclosed["data"].as_array().unwrap();
    assert_eq!(originals.len(), ids.len());
    for (original, id) in originals.iter().zip(ids) {
        assert_eq!(original["item"]["type"], "fileChange");
        assert_eq!(original["item"]["id"], id);
    }
    Ok(())
}
