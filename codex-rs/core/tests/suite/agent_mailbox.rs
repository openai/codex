//! Exercises retained child history and message delivery across interruption and eviction.

use super::*;
use crate::suite::abort_lifecycle::AbortGate;
use crate::suite::settings_commits::COMMITTED_MODEL;
use crate::suite::settings_commits::PauseAfterCommit;
use codex_core::config::Config;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::MessageLifecycleContributor;
use codex_extension_api::MessageLifecycleInput;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::TurnAbortReason;
use core_test_support::ThreadIdle;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use pretty_assertions::assert_eq;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
use test_case::test_case;
use tokio::sync::oneshot;

#[derive(Default)]
struct Messages(Mutex<HashSet<uuid::Uuid>>);
impl MessageLifecycleContributor for Messages {
    fn on_publish(&self, input: &MessageLifecycleInput) {
        let mut pending = self.0.lock().expect("messages lock");
        let token = uuid::Uuid::new_v4();
        input.data.insert(token);
        assert!(pending.insert(token));
    }
    fn on_consumed(&self, input: &MessageLifecycleInput, _recipient: ThreadId) {
        let mut pending = self.0.lock().expect("messages lock");
        let token = input.data.remove::<uuid::Uuid>().expect("published token");
        assert!(pending.remove(token.as_ref()));
    }
}

#[test_case(ev_assistant_message("sampled", "Keep this answer."); "message")]
#[test_case(ev_function_call_with_namespace("sampled", MULTI_AGENT_V2_NAMESPACE, "send_message",
    r#"{"target":"/root","message":"Should never be sent."}"#); "tool")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_retains_one_sampled_item(mut done: serde_json::Value) -> Result<()> {
    skip_if_no_network!(Ok(()));
    done["item"]["id"] = json!("sampled");
    if done["item"]["type"] == "message" {
        done["item"]["phase"] = json!("final_answer");
    }
    let chunk = |gate, events| StreamingSseChunk {
        gate,
        body: sse(events),
    };
    let complete = |id| vec![chunk(None, vec![ev_completed(id)])];
    let call =
        |name, args| ev_function_call_with_namespace(name, MULTI_AGENT_V2_NAMESPACE, name, args);
    let (spawned, spawn_gate) = oneshot::channel();
    let (release_item, item_gate) = oneshot::channel();
    let (_finish_response, response_gate) = oneshot::channel();
    let (server, _) = start_streaming_sse_server(vec![
        vec![
            chunk(
                None,
                vec![call(
                    "spawn_agent",
                    r#"{"task_name":"worker","message":"Work","fork_turns":"none"}"#,
                )],
            ),
            chunk(Some(spawn_gate), vec![ev_completed("spawn")]),
        ],
        vec![
            chunk(None, vec![ev_response_created("child")]),
            chunk(
                Some(item_gate),
                vec![done.clone(), ev_assistant_message("later", "Discard this.")],
            ),
            chunk(Some(response_gate), vec![ev_completed("child")]),
        ],
        vec![chunk(
            None,
            vec![
                call("interrupt_agent", r#"{"target":"worker"}"#),
                ev_completed("interrupt"),
            ],
        )],
        complete("interrupt-result"),
        complete("resume"),
    ])
    .await;
    let test = test_codex()
        .with_model("gpt-5.6-sol")
        .with_config(|config| {
            config
                .features
                .enable(Feature::MultiAgentV2)
                .expect("enable the parent collaboration tools");
            config
                .features
                .disable(Feature::EnableRequestCompression)
                .expect("capture uncompressed request bodies");
            config
                .features
                .disable(Feature::WakeOnAgentMessages)
                .expect("keep the parent idle after interrupting the child");
            config.multi_agent_v2.interrupt_at_item_boundary = true;
        })
        .build_with_streaming_server(&server)
        .await?;
    let mut created = test.thread_manager.subscribe_thread_created();
    let (spawn, ()) = tokio::join!(test.submit_turn(FIRST_PROMPT), async {
        server.wait_for_request_count(/*count*/ 2).await;
        spawned
            .send(())
            .expect("release the parent after the child starts sampling");
    });
    spawn?;
    let child = test
        .thread_manager
        .get_thread(created.recv().await?)
        .await?;
    // The settings reply confirms the child accepted the interrupt while its item is held.
    child
        .update_thread_settings(ThreadSettingsOverrides::default())
        .await?;
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnStarted(_))).await;
    let resumed = child.start_or_steer_turn(codex_core::TurnInputRequest::user_input(vec![
        codex_protocol::user_input::UserInput::Text {
            text: "Resume.".into(),
            text_elements: vec![],
        },
    ]));
    tokio::pin!(resumed);
    assert!(futures::poll!(resumed.as_mut()).is_pending());
    assert_eq!(child.agent_status().await, AgentStatus::Running);
    release_item.send(()).expect("release the sampled item");
    let next = |event: &EventMsg| match event {
        EventMsg::RawResponseItem(raw) => raw.item.id().is_some_and(|id| id.as_str() == "sampled"),
        EventMsg::TurnStarted(_) | EventMsg::TurnAborted(_) | EventMsg::TurnComplete(_) => true,
        _ => false,
    };
    assert!(matches!(
        wait_for_event(&child, next).await,
        EventMsg::RawResponseItem(_)
    ));
    assert!(matches!(
        wait_for_event(&child, next).await,
        EventMsg::TurnAborted(event) if event.reason == TurnAbortReason::Interrupted
    ));
    assert!(matches!(
        resumed.await?,
        codex_core::TurnInputSubmission::Started { .. }
    ));
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnStarted(_))).await;
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    let requests = server.requests().await;
    assert_eq!(requests.len(), 5);
    let first: serde_json::Value = serde_json::from_slice(&requests[1])?;
    let resumed: serde_json::Value = serde_json::from_slice(&requests[4])?;
    let prefix = first["input"].as_array().context("child input")?;
    let items = resumed["input"].as_array().context("resumed input")?;
    assert_eq!(items.get(..prefix.len()), Some(prefix.as_slice()));
    assert_eq!(
        items
            .iter()
            .filter(|item| item["role"] == "user"
                && item["content"] == json!([{"type": "input_text", "text": "Resume."}]))
            .count(),
        1
    );
    let retained = &items[prefix.len()];
    if done["item"]["type"] == "message" {
        assert_eq!(retained["content"], done["item"]["content"]);
        assert_eq!(retained["phase"], done["item"]["phase"]);
    } else {
        assert_eq!(retained["arguments"], done["item"]["arguments"]);
        assert_eq!(retained["call_id"], "sampled");
        let output = &items[prefix.len() + 1];
        assert_eq!(output["call_id"], "sampled");
        assert_eq!(output["output"], "aborted before dispatch");
    }
    assert!(
        !items
            .iter()
            .any(|item| item.to_string().contains("Discard this."))
    );
    server.shutdown().await;
    Ok(())
}

fn one_worker_slot(
    extensions: ExtensionRegistryBuilder<Config>,
) -> core_test_support::test_codex::TestCodexBuilder {
    test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_model_info_override("gpt-5.6-sol", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V3);
            model.tool_mode = Some(codex_protocol::openai_models::ToolMode::Direct);
        })
        .with_config(|config| {
            config
                .features
                .enable(Feature::MultiAgentV2)
                .expect("configure agent tools");
            config
                .features
                .disable(Feature::WakeOnAgentMessages)
                .expect("configure agent tools");
            config.multi_agent_v2.max_concurrent_threads_per_session = 2;
        })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v3_stop_then_spawn_with_one_worker_slot() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let chunk = |gate, events| StreamingSseChunk {
        gate,
        body: sse(events),
    };
    let spawn = |name: &str, gate| {
        let args = json!({"task_name": name, "message": "Work", "fork_turns": "none"});
        vec![
            chunk(
                None,
                vec![ev_function_call_with_namespace(
                    name,
                    MULTI_AGENT_V2_NAMESPACE,
                    "spawn_agent",
                    &args.to_string(),
                )],
            ),
            chunk(gate, vec![ev_completed(name)]),
        ]
    };
    let complete = |id| vec![chunk(None, vec![ev_completed(id)])];
    let (release_parent, parent_gate) = oneshot::channel();
    let (release_item, item_gate) = oneshot::channel();
    let (stream, _) = start_streaming_sse_server(vec![
        spawn("first", Some(parent_gate)),
        vec![
            chunk(None, vec![ev_response_created("worker")]),
            chunk(
                Some(item_gate),
                vec![
                    ev_assistant_message("item", "First result."),
                    ev_completed("worker"),
                ],
            ),
        ],
        complete("first-spawned"),
        spawn("second", None),
        complete("done-1"),
        complete("done-2"),
    ])
    .await;
    let server = start_mock_server().await;
    let base_url = format!("{}/v1", stream.uri());
    let abort_gate = Arc::new(AbortGate::default());
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.turn_lifecycle_contributor(abort_gate.clone());
    let test = one_worker_slot(extensions)
        .with_config(move |config| config.model_provider.base_url = Some(base_url))
        .build_with_auto_env(&server)
        .await?;
    let mut created = test.thread_manager.subscribe_thread_created();
    let (started, ()) = tokio::join!(test.submit_turn("Start the first worker."), async {
        stream.wait_for_request_count(/*count*/ 2).await;
        release_parent.send(()).expect("first worker is sampling");
    });
    started?;
    let first_id = created.try_recv()?;
    let first = test.thread_manager.get_thread(first_id).await?;
    let stop = first.stop_worker();
    tokio::pin!(stop);
    assert!(futures::poll!(stop.as_mut()).is_pending());
    // The settings reply confirms the interrupt was dispatched with the sample still held.
    first
        .update_thread_settings(ThreadSettingsOverrides::default())
        .await?;
    assert!(futures::poll!(stop.as_mut()).is_pending());
    release_item.send(()).expect("release the sampled item");

    // The worker still occupies the only resident slot while its abort callback runs.
    abort_gate.entered.notified().await;
    assert!(
        futures::poll!(stop.as_mut()).is_pending(),
        "stop must wait until the worker can be evicted"
    );
    abort_gate.release.notify_one();
    stop.await?;

    test.submit_turn("Start the second worker.").await?;
    let second_id = created.try_recv().context("replacement worker")?;
    assert_ne!(first_id, second_id);
    let second = test.thread_manager.get_thread(second_id).await?;
    core_test_support::wait_for_successful_turn(&second).await;
    assert!(matches!(
        wait_for_event(&first, |event| matches!(event, EventMsg::TurnAborted(_) | EventMsg::TurnComplete(_))).await,
        EventMsg::TurnAborted(event) if event.reason == TurnAbortReason::Interrupted
    ));
    test.codex.shutdown_and_wait().await?;
    stream.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v3_message_wakes_require_a_slot_only_for_idle_workers() -> Result<()> {
    const BLOCKED: &str = "This attempt should be rejected";
    const ACTIVE: &str = "Finish the current task";
    const RETRY: &str = "Continue the original task";
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.thread_lifecycle_contributor(Arc::new(ThreadIdle));
    let test = one_worker_slot(extensions)
        .with_pre_build_hook(|home| {
            let hooks = json!({"hooks": {"SubagentStop": [{"hooks": [
                {"type": "command", "command": "echo {}"}
            ]}]}});
            std::fs::write(home.join("hooks.json"), hooks.to_string()).unwrap();
        })
        .with_config(core_test_support::hooks::trust_discovered_hooks)
        .build_with_auto_env(&server)
        .await?;
    let mut created = test.thread_manager.subscribe_thread_created();
    let call = async |id, tool, args| {
        let mock = mount_root_collaboration_call(&server, id, id, tool, args).await;
        test.submit_turn(id).await?;
        ThreadIdle::wait(&test.codex).await;
        mock.function_call_output_text(id)
            .context("parent tool output")
    };
    let spawn = async |id, name: &str, task: &str| {
        call(
            id,
            "spawn_agent",
            json!({"task_name": name, "message": task, "fork_turns": "none"}),
        )
        .await
    };
    let send = async |id, target: &str, message: &str| {
        call(
            id,
            "send_message",
            json!({"target": target, "message": message}),
        )
        .await
    };

    mount_completed_worker(&server, FIRST_TASK, "spawn-first").await;
    spawn("spawn-first", "first", FIRST_TASK).await?;
    let first = created.recv().await?;
    ThreadIdle::wait(test.thread_manager.get_thread(first).await?.as_ref()).await;

    let wait = async |task: &'static str, parent_call: &'static str| {
        mount_sse_once_match(
            &server,
            move |r: &wiremock::Request| {
                body_contains(r, task) && !has_function_call_output(r, parent_call)
            },
            sse(vec![
                ev_function_call_with_namespace(
                    "waiting",
                    MULTI_AGENT_V2_NAMESPACE,
                    "wait_agent",
                    "{}",
                ),
                ev_completed("waiting"),
            ]),
        )
        .await
    };
    wait(SECOND_TASK, "spawn-second").await;
    spawn("spawn-second", "second", SECOND_TASK).await?;
    let second = test
        .thread_manager
        .get_thread(created.recv().await?)
        .await?;
    wait_for_event(
        &second,
        |event| matches!(event, EventMsg::ItemStarted(item) if item.item.id() == "waiting"),
    )
    .await;
    assert_eq!(
        send("blocked-wake", "first", BLOCKED).await?,
        "collab tool failed: agent thread limit reached"
    );
    let stop = |id| {
        ev_function_call_with_namespace(
            id,
            MULTI_AGENT_V2_NAMESPACE,
            "stop_agent",
            r#"{"target":"/root/second"}"#,
        )
    };
    // The stream closes after the stop call but before response.completed.
    mount_sse_once_match(
        &server,
        |r: &wiremock::Request| has_function_call_output(r, "waiting") && body_contains(r, ACTIVE),
        sse(vec![stop("cut-short")]),
    )
    .await;
    // On retry, the failed send must reach the worker despite the same-batch stop.
    mount_sse_once_match(
        &server,
        |r: &wiremock::Request| has_function_call_output(r, "cut-short"),
        sse(vec![
            ev_function_call_with_namespace(
                "send-full",
                MULTI_AGENT_V2_NAMESPACE,
                "send_message",
                &json!({"target": "/root/first", "message": BLOCKED}).to_string(),
            ),
            stop("stop-self"),
            ev_completed("report-and-stop"),
        ]),
    )
    .await;
    let mut progress = ev_assistant_message("progress", "Checking the first worker.");
    progress["item"]["phase"] = json!("commentary");
    let correction = mount_sse_once_match(
        &server,
        |r: &wiremock::Request| has_function_call_output(r, "send-full"),
        sse(vec![progress, stop("finish"), ev_completed("done")]),
    )
    .await;
    assert_eq!(send("send-active", "second", ACTIVE).await?, "");
    let mut stops = 0;
    let end = wait_for_event(&second, |event| {
        if let EventMsg::HookCompleted(hook) = event
            && hook.run.event_name == HookEventName::SubagentStop
        {
            stops += 1;
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert!(
        matches!(&end, EventMsg::TurnComplete(done) if done.error.is_none()),
        "{end:?}"
    );
    assert_eq!(stops, 1);
    ThreadIdle::wait(&second).await;
    assert_eq!(second.agent_status().await, AgentStatus::Completed(None));
    assert_eq!(
        correction.function_call_output_text("send-full").as_deref(),
        Some("collab tool failed: agent thread limit reached")
    );
    assert_eq!(
        correction.function_call_output_text("stop-self").as_deref(),
        Some("")
    );
    let requests = server.received_requests().await.unwrap();
    assert!(
        !requests
            .iter()
            .any(|r| has_function_call_output(r, "finish"))
    );

    // Self-stop freed the only slot. The parent can now wake and stop the first worker.
    let retry = wait(RETRY, "retry-wake").await;
    assert_eq!(send("retry-wake", "first", RETRY).await?, "");
    let first = test.thread_manager.get_thread(first).await?;
    wait_for_event(
        &first,
        |event| matches!(event, EventMsg::ItemStarted(item) if item.item.id() == "waiting"),
    )
    .await;
    assert_eq!(
        call("stop-first", "stop_agent", json!({"target":"first"})).await?,
        ""
    );
    assert_eq!(first.agent_status().await, AgentStatus::Interrupted);
    let request = retry
        .requests()
        .into_iter()
        .find(|r| r.body_contains_text(RETRY) && !r.has_function_call("retry-wake"))
        .context("retried worker request")?;
    assert!(request.body_contains_text(FIRST_TASK));
    assert!(!request.body_contains_text(BLOCKED));
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_mail_survives_eviction_and_preserves_followup_order() -> Result<()> {
    const MAIL: &str = "Keep this note for later";
    const LATE_MAIL: &str = "Another note while unloaded";
    const FOLLOWUP: &str = "Read the pending note";
    const AFTER_FOLLOWUP: &str = "This note must follow the new task";
    let server = start_mock_server().await;
    mount_root_collaboration_call(
        &server,
        FIRST_PROMPT,
        "first-call",
        "spawn_agent",
        json!({ "message": FIRST_TASK, "task_name": "first", "fork_turns": "none" }),
    )
    .await;
    mount_completed_worker(&server, FIRST_TASK, "first-call").await;
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.config_contributor(Arc::new(PauseAfterCommit {
        gate: Mutex::new(Some((entered_tx, release_rx))),
    }));
    extensions.thread_lifecycle_contributor(Arc::new(ThreadIdle));
    let messages = Arc::new(Messages::default());
    extensions.message_lifecycle_contributor(messages.clone());
    let test = test_codex()
        .with_model("gpt-5.6-sol")
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            config.features.enable(Feature::Collab).unwrap();
            config.features.enable(Feature::MultiAgentV2).unwrap();
            config.multi_agent_v2.max_concurrent_threads_per_session = 2;
            config.multi_agent_v2.hide_spawn_agent_metadata = true;
        })
        .build_with_auto_env(&server)
        .await?;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.submit_turn(FIRST_PROMPT).await?;
    ThreadIdle::wait(&test.codex).await;
    let first_id = created.recv().await?;
    let first = test.thread_manager.get_thread(first_id).await?;
    wait_for_event(&first, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    ThreadIdle::wait(&first).await;

    mount_root_collaboration_call(
        &server,
        "send a note",
        "queued-mail",
        "send_message",
        json!({ "target": "first", "message": MAIL }),
    )
    .await;
    test.submit_turn("send a note").await?;
    ThreadIdle::wait(&test.codex).await;
    // Wait for delivery through the submission queue before attempting eviction.
    submit_thread_settings(&first, ThreadSettingsOverrides::default()).await?;
    assert_eq!(
        first.agent_status().await,
        AgentStatus::Completed(Some("worker completed".into()))
    );
    drop(first);

    mount_root_collaboration_call(
        &server,
        "spawn while child is idle",
        "replacement-spawn",
        "spawn_agent",
        json!({ "message": SECOND_TASK, "task_name": "replacement", "fork_turns": "none" }),
    )
    .await;
    mount_completed_worker(&server, SECOND_TASK, "replacement-spawn").await;
    test.submit_turn("spawn while child is idle").await?;
    ThreadIdle::wait(&test.codex).await;
    let replacement_id = created.recv().await?;
    let replacement = test.thread_manager.get_thread(replacement_id).await?;
    wait_for_event(&replacement, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    ThreadIdle::wait(&replacement).await;
    assert!(test.thread_manager.get_thread(first_id).await.is_err());
    assert_eq!(test.thread_manager.list_thread_ids().await.len(), 2);
    mount_root_collaboration_call(
        &server,
        "send while unloaded",
        "late-mail",
        "send_message",
        json!({ "target": "first", "message": LATE_MAIL }),
    )
    .await;
    test.submit_turn("send while unloaded").await?;
    ThreadIdle::wait(&test.codex).await;
    assert!(test.thread_manager.get_thread(first_id).await.is_err());

    let retained = messages.0.lock().unwrap().clone();
    assert_eq!(retained.len(), 2);
    // Reload without starting a turn, then hold dispatch while both tools submit.
    // The older queued notes must precede the follow-up, and the newer note must follow it.
    test.thread_manager
        .ensure_multi_agent_v2_child_loaded(first_id)
        .await?;
    let resumed = test.thread_manager.get_thread(first_id).await?;
    resumed
        .submit(Op::ThreadSettings {
            thread_settings: ThreadSettingsOverrides {
                model: Some(COMMITTED_MODEL.to_string()),
                ..Default::default()
            },
            reply: None,
        })
        .await?;
    entered_rx.await?;
    mount_root_collaboration_call(
        &server,
        "drain the note",
        "followup",
        "followup_task",
        json!({ "target": "first", "message": FOLLOWUP }),
    )
    .await;
    let (at_sampling, pending_at_sampling) = mpsc::channel();
    mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| {
            let matches =
                body_contains(request, FOLLOWUP) && !has_function_call_output(request, "followup");
            if matches {
                at_sampling
                    .send(messages.0.lock().unwrap().clone())
                    .unwrap();
            }
            matches
        },
        sse(vec![
            ev_response_created("worker-wait"),
            ev_function_call_with_namespace(
                "wait-note",
                MULTI_AGENT_V2_NAMESPACE,
                "wait_agent",
                r#"{"timeout_ms":1}"#,
            ),
            ev_completed("worker-wait"),
        ]),
    )
    .await;
    let delivered = mount_sse_once_match(
        &server,
        |request: &wiremock::Request| has_function_call_output(request, "wait-note"),
        sse(vec![
            ev_assistant_message("done", "Read all notes"),
            ev_completed("done"),
        ]),
    )
    .await;
    test.submit_turn("drain the note").await?;
    ThreadIdle::wait(&test.codex).await;
    mount_root_collaboration_call(
        &server,
        "send after followup",
        "after-followup",
        "send_message",
        json!({ "target": "first", "message": AFTER_FOLLOWUP }),
    )
    .await;
    test.submit_turn("send after followup").await?;
    ThreadIdle::wait(&test.codex).await;
    release_tx.send(())?;
    wait_for_event(&resumed, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    ThreadIdle::wait(&resumed).await;
    assert!(
        pending_at_sampling.try_recv()?.is_disjoint(&retained),
        "both retained publications must be consumed before the first resumed sample"
    );
    let request = delivered
        .requests()
        .into_iter()
        .find(|request| request.function_call_output_text("wait-note").is_some())
        .expect("worker continuation after waiting for mail");
    let messages = request.inputs_of_type("agent_message");
    let expected = [MAIL, LATE_MAIL, FOLLOWUP, AFTER_FOLLOWUP];
    let received = messages
        .iter()
        .filter_map(|item| {
            expected
                .iter()
                .find(|text| item.to_string().contains(**text))
                .copied()
        })
        .collect::<Vec<_>>();
    assert_eq!(received, expected);
    assert_eq!(test.thread_manager.list_thread_ids().await.len(), 2);

    test.thread_manager
        .shutdown_all_threads_bounded(Duration::from_secs(5))
        .await;
    Ok(())
}
