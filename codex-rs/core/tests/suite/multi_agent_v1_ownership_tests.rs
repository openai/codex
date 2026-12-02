//! V1 tool ownership across live threads and saved rollouts.

use anyhow::Result;
use codex_protocol::ThreadId;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::ThreadHistoryMode;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::mount_sse_once_match;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::sse_completed;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use wiremock::matchers::header;

#[tokio::test]
async fn v1_session_ownership() -> Result<()> {
    let server = start_mock_server().await;
    let test = test_codex()
        .with_model_info_override("gpt-5.5", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V1);
        })
        .with_config(|config| {
            config.ephemeral = true;
            config.agent_max_threads = Some(1);
        })
        .build_with_auto_env(&server)
        .await?;
    let manager = &test.thread_manager;
    let call = async |tool: &str, args: Value| -> Result<String> {
        let id = ThreadId::new().to_string();
        let event = ev_function_call_with_namespace(&id, "multi_agent_v1", tool, &args.to_string());
        let response = sse(vec![event, ev_completed("tool")]);
        let mock = mount_sse_sequence(&server, vec![response, sse_completed("done")]).await;
        test.submit_text_turn(tool).await?;
        Ok(mock.function_call_output_text(&id).expect("tool output"))
    };

    for _ in 0..=1 {
        let child_request = header("x-openai-subagent", "collab_spawn");
        mount_sse_once_match(&server, child_request, sse_completed("child-done")).await;
        let response = call("spawn_agent", json!({"message": "ephemeral helper"})).await?;
        let spawned: Value = serde_json::from_str(&response)?;
        let child = ThreadId::from_string(spawned["agent_id"].as_str().expect("spawned agent ID"))?;
        let thread = manager.get_thread(child).await?;
        thread.shutdown_and_wait().await?;
        manager.remove_thread(&child).await;
        let response = call("close_agent", json!({"target": child})).await?;
        let closed: Value = serde_json::from_str(&response)?;
        assert_eq!(closed, json!({"previous_status": "not_found"}));
    }

    let mut options = test.start_thread_options().await;
    options.config.ephemeral = false;
    options.history_mode = Some(ThreadHistoryMode::Legacy);
    let mut resume_config = options.config.clone();
    let foreign = manager.start_thread(options).await?;
    let id = foreign.thread_id;
    foreign.thread.ensure_rollout_materialized().await;
    foreign.thread.flush_rollout().await?;
    let denied = format!("agent with id {id} not found");
    let interrupt = json!({"target": id, "message": "hello", "interrupt": true});
    assert_eq!(call("send_input", interrupt).await?, denied);
    assert_eq!(call("close_agent", json!({"target": id})).await?, denied);

    let path = foreign.thread.rollout_path().expect("saved rollout");
    let saved = std::fs::read_to_string(&path)?;
    let (header, history) = saved.split_once('\n').expect("session header");
    let mut header: Value = serde_json::from_str(header)?;
    let meta = &mut header["payload"];
    let parent = test.session_configured.thread_id;
    meta.as_object_mut().unwrap().remove("session_id");
    meta["source"] =
        json!({"subagent": {"thread_spawn": {"parent_thread_id": parent, "depth": 1}}});

    foreign.thread.shutdown_and_wait().await?;
    manager.remove_thread(&id).await;
    assert_eq!(call("resume_agent", json!({"id": id})).await?, denied);

    let external = tempfile::tempdir()?;
    let path = external.path().join(path.file_name().unwrap());
    std::fs::write(&path, format!("{header}\n{history}"))?;
    resume_config.agents_enabled = false;
    let resumed = manager
        .resume_legacy_thread_from_rollout(
            resume_config,
            path,
            manager.auth_manager(),
            /*parent_trace*/ None,
            Default::default(),
        )
        .await?;
    let session_id = resumed.session_configured.session_id;
    assert_eq!(session_id, test.session_configured.session_id);
    Ok(())
}
