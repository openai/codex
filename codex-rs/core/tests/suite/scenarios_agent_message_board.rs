//! Exercises board tools through the runtime, including resume and native mailbox notifications.

use anyhow::Context;
use codex_core::TurnInputRequest;
use codex_features::Feature;
use codex_message_board::PostMetadata;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::user_input::UserInput;
use core_test_support::context_snapshot;
use core_test_support::context_snapshot::ContextSnapshotOptions;
use core_test_support::context_snapshot::SnapshotEntry;
use core_test_support::responses;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_message_item_added;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::sse;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use tokio::sync::oneshot;

#[path = "scenarios_agent_message_board_http.rs"]
mod http;

#[path = "scenarios_agent_message_board_remote.rs"]
mod remote;

enum BoardClock {
    Available,
    Unavailable,
}

impl codex_core::TimeProvider for BoardClock {
    fn current_time(
        &self,
        _thread_id: codex_protocol::ThreadId,
    ) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
        match self {
            Self::Available => Ok(
                chrono::DateTime::parse_from_rfc3339("2026-09-18T12:00:00Z")?
                    .with_timezone(&chrono::Utc),
            ),
            Self::Unavailable => Err(anyhow::anyhow!("board clock unavailable")),
        }
    }

    fn sleep(
        &self,
        _thread_id: codex_protocol::ThreadId,
        _duration: std::time::Duration,
    ) -> codex_core::SleepFuture<'_> {
        Box::pin(async { Ok(()) })
    }
}

fn tool(call: &str, name: &str, arguments: Value) -> String {
    sse(vec![
        ev_function_call_with_namespace(call, "collaboration", name, &arguments.to_string()),
        ev_completed(call),
    ])
}

fn done() -> String {
    sse(vec![
        ev_assistant_message("done", "Done."),
        ev_completed("done"),
    ])
}

fn configure(config: &mut codex_core::config::Config) {
    super::configure_scenario_catalog(config);
    config
        .features
        .enable(Feature::AgentMessageBoard)
        .expect("enable board");
    config
        .features
        .enable(Feature::MultiAgentV2)
        .expect("enable agent paths");
}

#[test_case::test_case(false, true, false; "feature_off")]
#[test_case::test_case(true, false, false; "legacy_agents")]
#[test_case::test_case(true, true, true; "ephemeral")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_board_calls_return_model_errors(
    board_enabled: bool,
    multi_agent_v2: bool,
    ephemeral: bool,
) -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            tool(
                "missing-board",
                "post",
                json!({"new_channel_name":"design", "text":"A decision."}),
            ),
            done(),
        ],
    )
    .await;
    let test = test_codex()
        .with_config(move |config| {
            configure(config);
            config.multi_agent_v2.disable_direct_message = true;
            if !board_enabled {
                config
                    .features
                    .disable(Feature::AgentMessageBoard)
                    .expect("disable board");
            }
            if !multi_agent_v2 {
                config
                    .features
                    .disable(Feature::MultiAgentV2)
                    .expect("disable agent paths");
            }
            config.ephemeral = ephemeral;
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_turn("Try posting the decision on the board.")
        .await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1]
            .function_call_output_text("missing-board")
            .as_deref(),
        Some("unsupported call: collaborationpost")
    );
    for name in ["post", "send_message", "followup_task"] {
        assert!(
            responses::namespace_child_tool(&requests[0].body_json(), "collaboration", name)
                .is_none()
        );
    }
    assert!(
        !test
            .config
            .sqlite_config()
            .home()
            .join("agent_message_board_1.sqlite")
            .exists()
    );
    Ok(())
}

#[test_case::test_case(false; "disk")]
#[test_case::test_case(true; "in_memory")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn board_post_and_reads_reach_model_context_without_self_notices(
    in_memory: bool,
) -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let mock = responses::mount_sse_sequence(&server, vec![
        tool("create-design", "create_channel", json!({"channel_name":"design", "description":"Design decisions and tradeoffs."})),
        tool("find-channels", "get_channels", json!({})),
        tool("post-decision", "post", json!({"channel_name":"design", "text":"A shared decision.", "agents_to_notify":["/root"]})),
        tool("find-decision", "search_posts", json!({"channel_name":"design","query":"decision"})),
        done(),
    ]).await;
    let test = test_codex()
        .with_config(move |config| {
            configure(config);
            config.multi_agent_v2.message_board_in_memory = in_memory;
            config.current_time_reminder = Some(codex_core::config::CurrentTimeReminderConfig {
                clock_source: codex_features::CurrentTimeSource::External,
                ..Default::default()
            });
        })
        .with_external_time_provider(std::sync::Arc::new(BoardClock::Available))
        .build_with_auto_env(&server)
        .await?;
    test.submit_turn(
        "Create and describe a design channel, list it, then post and read the decision.",
    )
    .await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 5);
    assert!(
        responses::namespace_child_tool(&requests[0].body_json(), "collaboration", "post")
            .is_some()
    );
    let channel_result: Value = serde_json::from_str(
        &requests[2]
            .function_call_output_text("find-channels")
            .expect("channel list"),
    )?;
    assert_eq!(
        channel_result["results"],
        json!([{ "channel_name":"design", "description":"Design decisions and tradeoffs.", "created_at":"2026-09-18T12:00:00Z", "created_by":"/root", "message_count":0, "last_message_id":null }])
    );
    let output = requests[3]
        .function_call_output_text("post-decision")
        .expect("post result");
    let post: Value =
        serde_json::from_str(&output).with_context(|| format!("post result: {output}"))?;
    assert_eq!(post["author"], "/root");
    assert_eq!(post["created_at"], "2026-09-18T12:00:00Z");
    let result: Value = serde_json::from_str(
        &requests[4]
            .function_call_output_text("find-decision")
            .expect("search result"),
    )?;
    assert_eq!(result["results"][0]["text_preview"], "A shared decision.");
    assert!(
        requests
            .iter()
            .all(|request| !request.body_contains_text("Message Type: CHANNEL_POST"))
    );
    // Cargo and Bazel can enable different serde_json ordering features. Normalize only
    // the snapshot copies so the assertion compares JSON content, not object key order.
    let mut bodies = requests
        .iter()
        .map(ResponsesRequest::body_json)
        .collect::<Vec<_>>();
    for body in &mut bodies {
        for item in body["input"].as_array_mut().context("request input")? {
            if item["type"] == "function_call_output" {
                let mut output: Value =
                    serde_json::from_str(item["output"].as_str().context("board output")?)?;
                output.sort_all_objects();
                item["output"] = Value::String(output.to_string());
            }
        }
    }
    insta::assert_snapshot!(
        "agent_message_board_context",
        context_snapshot::format_context_snapshot(
            "An active agent describes a channel, lists it, posts a shared decision and reads it without a self-notification.",
            &bodies.iter().map(SnapshotEntry::body).collect::<Vec<_>>(),
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

#[test_case::test_case(false; "disk")]
#[test_case::test_case(true; "in_memory")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn board_is_shared_with_children_and_queues_idle_notices(
    in_memory: bool,
) -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let builder = test_codex().with_config(move |config| {
        configure(config);
        config.multi_agent_v2.disable_direct_message = true;
        config.multi_agent_v2.message_board_in_memory = in_memory;
        config.ephemeral = in_memory;
    });
    let mut builder = builder.with_model_info_override("gpt-5.5", |model| {
        model.multi_agent_version = Some(MultiAgentVersion::V3);
    });
    let root = builder.build_with_auto_env(&server).await?;
    responses::mount_sse_sequence(
        &server,
        vec![
            tool(
                "create-design",
                "create_channel",
                json!({"channel_name":"design"}),
            ),
            done(),
        ],
    )
    .await;
    root.submit_turn("Create the design channel and subscribe.")
        .await?;
    responses::mount_sse_sequence(
        &server,
        vec![
            tool(
                "spawn-worker",
                "spawn_agent",
                json!({"task_name":"worker","message":"Say ready.","fork_turns":"none"}),
            ),
            done(),
            done(),
        ],
    )
    .await;
    root.submit_turn("Spawn a worker and finish your turn.")
        .await?;
    let child_id = root
        .thread_manager
        .list_thread_ids()
        .await
        .into_iter()
        .find(|id| *id != root.session_configured.thread_id)
        .expect("child runtime");
    let child = root.thread_manager.get_thread(child_id).await?;
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    let call = |name, args| ev_function_call_with_namespace(name, "collaboration", name, args);
    let child_post = responses::mount_sse_sequence(
        &server,
        vec![
            // A failed report must reach the worker even when it stops in the same batch.
            sse(vec![
                call("post", r#"{"channel_name":"missing","text":"Decision"}"#),
                call("stop_agent", r#"{"target":"/root/worker"}"#),
                ev_completed("report-and-stop"),
            ]),
            tool(
                "worker-post",
                "post",
                json!({"channel_name":"design","text":"Worker's durable decision."}),
            ),
            done(),
        ],
    )
    .await;
    child
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Post your decision.".into(),
            text_elements: vec![],
        }]))
        .await?;
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    let retry = &child_post.requests()[1];
    assert_eq!(retry.tool_by_name("collaboration", "send_message"), None);
    assert!(retry.body_contains_text("channel not found in this board"));
    let stop = retry.function_call_output_text("stop_agent");
    assert_eq!(stop.as_deref(), Some(""));
    let output = child_post
        .function_call_output_text("worker-post")
        .expect("child post result");
    let post: Value =
        serde_json::from_str(&output).with_context(|| format!("child post result: {output}"))?;
    assert_eq!(post["author"], "/root/worker");
    assert!(matches!(
        root.codex.agent_status().await,
        codex_protocol::protocol::AgentStatus::Completed(_)
    ));
    let read = responses::mount_sse_sequence(
        &server,
        vec![
            tool(
                "root-read",
                "search_posts",
                json!({"channel_name":"design"}),
            ),
            done(),
        ],
    )
    .await;
    root.submit_turn("Read the worker's decision.").await?;
    assert!(read.requests()[1].body_contains_text("Message Type: CHANNEL_POST"));
    let output = read.requests()[1]
        .function_call_output_text("root-read")
        .expect("read result");
    let result: Value =
        serde_json::from_str(&output).with_context(|| format!("root read result: {output}"))?;
    assert_eq!(result["results"][0]["message_id"], post["message_id"]);
    child.shutdown_and_wait().await?;
    if in_memory {
        assert!(
            !root
                .config
                .sqlite_config()
                .home()
                .join("agent_message_board_1.sqlite")
                .exists()
        );
        return Ok(());
    }
    let resumed = test_codex()
        .with_config(configure)
        .restart(&server, &root)
        .await?;
    let read = responses::mount_sse_sequence(
        &server,
        vec![
            tool(
                "resumed-read",
                "read_post",
                json!({"message_id":post["message_id"]}),
            ),
            done(),
        ],
    )
    .await;
    resumed.submit_turn("Read the saved decision.").await?;
    let output = read.requests()[1]
        .function_call_output_text("resumed-read")
        .expect("resumed read result");
    let result: Value =
        serde_json::from_str(&output).with_context(|| format!("resumed read result: {output}"))?;
    assert_eq!(result["text"], "Worker's durable decision.");
    assert_eq!(result["author"], "/root/worker");
    Ok(())
}

#[test_case::test_case(false, "Finished."; "before_final")]
#[test_case::test_case(true, "Finished."; "after_final")]
#[test_case::test_case(false, ""; "before_empty_final")]
#[test_case::test_case(true, ""; "after_empty_final")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn board_notifications_do_not_reopen_a_final_answer(
    after_final: bool,
    final_answer: &str,
) -> anyhow::Result<()> {
    let response = |body| vec![StreamingSseChunk { gate: None, body }];
    let (release_final, final_gate) = oneshot::channel();
    let (release_child, child_gate) = oneshot::channel();
    let final_phase = |mut event: Value| {
        event["item"]["phase"] = json!("final_answer");
        event
    };
    let started = final_phase(ev_message_item_added("root-final", ""));
    let finished = final_phase(ev_assistant_message("root-final", final_answer));
    let (before_gate, after_gate) = if after_final {
        // Starting an empty item confirms the answer was processed without adding mailbox work.
        (
            vec![
                started,
                finished,
                final_phase(ev_message_item_added("after-final", "")),
            ],
            vec![final_phase(ev_assistant_message("after-final", ""))],
        )
    } else {
        (vec![started], vec![finished])
    };
    let (streaming, _) = start_streaming_sse_server(vec![
        response(tool(
            "create",
            "create_channel",
            json!({"channel_name":"design"}),
        )),
        response(tool(
            "spawn",
            "spawn_agent",
            json!({"task_name":"worker","message":"Say ready.","fork_turns":"none"}),
        )),
        response(done()),
        response(done()),
        vec![
            StreamingSseChunk {
                gate: None,
                body: sse([vec![ev_response_created("root")], before_gate].concat()),
            },
            StreamingSseChunk {
                gate: Some(final_gate),
                body: sse([after_gate, vec![ev_completed("root")]].concat()),
            },
        ],
        response(tool(
            "worker-post",
            "post",
            json!({"channel_name":"design","text":"Late update."}),
        )),
        vec![StreamingSseChunk {
            gate: Some(child_gate),
            body: done(),
        }],
        // Native mail is drained after the new task's first model step.
        response(tool("next-step", "get_channels", json!({}))),
        response(done()),
    ])
    .await;
    let server = responses::start_mock_server().await;
    let base_url = format!("{}/v1", streaming.uri());
    let root = test_codex()
        .with_config(move |config| {
            configure(config);
            config.model_provider.base_url = Some(base_url);
            config
                .features
                .disable(Feature::EnableRequestCompression)
                .expect("read raw requests");
        })
        .with_model_info_override("gpt-5.5", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V2);
        })
        .build_with_auto_env(&server)
        .await?;
    root.submit_turn("Create the channel and spawn a worker.")
        .await?;
    let child_id = root
        .thread_manager
        .list_thread_ids()
        .await
        .into_iter()
        .find(|id| *id != root.session_configured.thread_id)
        .context("child runtime")?;
    let child = root.thread_manager.get_thread(child_id).await?;
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    root.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Finish your answer.".into(),
            text_elements: vec![],
        }]))
        .await?;
    let target_turn = wait_for_event_match(&root.codex, |event| match event {
        EventMsg::TurnStarted(event) => Some(event.turn_id.clone()),
        _ => None,
    })
    .await;
    wait_for_event(&root.codex, |event| match event {
        EventMsg::ItemStarted(event) => match &event.item {
            TurnItem::AgentMessage(message) => {
                message.id
                    == if after_final {
                        "after-final"
                    } else {
                        "root-final"
                    }
            }
            _ => false,
        },
        _ => false,
    })
    .await;
    child
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Post an update.".into(),
            text_elements: vec![],
        }]))
        .await?;
    // The child's follow-up confirms fanout completed, but its final would separately notify root.
    streaming.wait_for_request_count(/*count*/ 7).await;
    let requests = streaming.requests().await;
    let request: Value = serde_json::from_slice(requests.last().context("child follow-up")?)?;
    let post = request["input"]
        .as_array()
        .context("child follow-up input")?
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == "worker-post")
        .context("child post result")?;
    let post: PostMetadata = serde_json::from_str(post["output"].as_str().context("post output")?)?;
    assert_eq!(post.author.as_str(), "/root/worker");
    release_final.send(()).expect("release root response");
    wait_for_event(&root.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    release_child.send(()).expect("release child response");
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    root.submit_turn("Start another turn.").await?;

    let requests = streaming
        .requests()
        .await
        .into_iter()
        .map(|body| serde_json::from_slice::<Value>(&body))
        .collect::<serde_json::Result<Vec<_>>>()?;
    let notification = format!("Message ID: {}", post.message_id);
    let next_turn = requests.last().context("next root request")?["client_metadata"]["turn_id"]
        .as_str()
        .context("next root turn ID")?;
    for (turn, expected_requests, notified) in
        [(target_turn.as_str(), 1, false), (next_turn, 2, true)]
    {
        let requests = requests
            .iter()
            .filter(|request| request["client_metadata"]["turn_id"] == turn)
            .collect::<Vec<_>>();
        assert_eq!(
            requests.len(),
            expected_requests,
            "unexpected sampling count for root turn {turn}"
        );
        assert_eq!(
            requests.last().context("root request")?["input"]
                .to_string()
                .contains(&notification),
            notified
        );
    }
    child.shutdown_and_wait().await?;
    root.codex.shutdown_and_wait().await?;
    streaming.shutdown().await;
    Ok(())
}

#[test_case::test_case(false; "direct_messages")]
#[test_case::test_case(true; "channels_only")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn board_unsubscribe_survives_post_and_resume_until_resubscribed(
    disable_direct_message: bool,
) -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let root = test_codex()
        .with_config(move |config| {
            configure(config);
            config.multi_agent_v2.disable_direct_message = disable_direct_message;
        })
        .with_model_info_override("gpt-5.5", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V2);
        })
        .build_with_auto_env(&server)
        .await?;
    let posted = responses::mount_sse_sequence(
        &server,
        vec![
            tool(
                "start-discussion",
                "post",
                json!({"new_channel_name":"design","text":"A shared decision."}),
            ),
            tool(
                "read-discussion",
                "search_posts",
                json!({"channel_name":"design"}),
            ),
            done(),
        ],
    )
    .await;
    root.submit_turn("Start a discussion.").await?;
    let post: Value = serde_json::from_str(
        &posted
            .function_call_output_text("start-discussion")
            .context("initial post result")?,
    )?;
    let read: Value = serde_json::from_str(
        &posted
            .function_call_output_text("read-discussion")
            .context("read result")?,
    )?;
    assert_eq!(read["results"][0]["message_id"], post["message_id"]);
    let thread_id = &post["thread_id"];
    let opted_out = responses::mount_sse_sequence(
        &server,
        vec![
            tool("opt-out", "unsubscribe", json!({"thread_id":thread_id})),
            tool(
                "last-detail",
                "post",
                json!({"thread_id":thread_id,"text":"One last detail."}),
            ),
            done(),
        ],
    )
    .await;
    root.submit_turn("Unsubscribe and add one last detail.")
        .await?;
    let subscription: Value = serde_json::from_str(
        &opted_out
            .function_call_output_text("opt-out")
            .context("unsubscribe result")?,
    )?;
    assert_eq!(subscription["enabled"], false);
    let _: PostMetadata = serde_json::from_str(
        &opted_out
            .function_call_output_text("last-detail")
            .context("post after unsubscribe")?,
    )?;

    let response = |body| vec![StreamingSseChunk { gate: None, body }];
    let (release_wait, wait_gate) = oneshot::channel();
    let mut streams = vec![
        vec![
            StreamingSseChunk {
                gate: None,
                body: sse(vec![ev_function_call_with_namespace(
                    "spawn-worker",
                    "collaboration",
                    "spawn_agent",
                    &json!({"task_name":"worker","message":"Say ready.","fork_turns":"none"})
                        .to_string(),
                )]),
            },
            StreamingSseChunk {
                // Dispatch wait only after spawn, while keeping the completion in this batch.
                gate: Some(wait_gate),
                body: sse(vec![
                    ev_function_call_with_namespace(
                        "settle-worker",
                        "collaboration",
                        "wait_agent",
                        "{}",
                    ),
                    ev_completed("spawn-and-wait"),
                ]),
            },
        ],
        response(done()),
        response(done()),
    ];
    let mut phases = Vec::new();
    for (phase, subscribed) in [("opted-out", false), ("resubscribed", true)] {
        if subscribed {
            streams.push(response(tool(
                "opt-in",
                "subscribe",
                json!({"thread_id":thread_id}),
            )));
        }
        let (release, gate) = oneshot::channel();
        let mut working = ev_assistant_message(phase, "Waiting for the worker's reply.");
        working["item"]["phase"] = json!("commentary");
        streams.push(vec![
            StreamingSseChunk {
                gate: None,
                body: sse(vec![ev_response_created(phase), working]),
            },
            StreamingSseChunk {
                gate: Some(gate),
                // TurnComplete precedes parent notification. Drain the worker's final mail
                // before advancing phases, and force a follow-up so silence is observable.
                body: tool(&format!("checkpoint-{phase}"), "wait_agent", json!({})),
            },
        ]);
        streams.push(response(tool(
            &format!("reply-{phase}"),
            "post",
            json!({"thread_id":thread_id,"text":format!("Reply while {phase}.")}),
        )));
        streams.push(response(done()));
        streams.push(response(done()));
        phases.push((phase, subscribed, release));
    }
    let (streaming, _) = start_streaming_sse_server(streams).await;
    let base_url = format!("{}/v1", streaming.uri());
    let resumed = test_codex()
        .with_config(move |config| {
            configure(config);
            config.multi_agent_v2.disable_direct_message = disable_direct_message;
            config.model_provider.base_url = Some(base_url);
            config
                .features
                .disable(Feature::EnableRequestCompression)
                .expect("read raw request bodies from the gated mock");
        })
        .with_model_info_override("gpt-5.5", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V2);
        })
        .restart(&server, &root)
        .await?;
    resumed
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Spawn a worker and finish your turn.".into(),
            text_elements: vec![],
        }]))
        .await?;
    let child_id = wait_for_event_match(&resumed.codex, |event| match event {
        EventMsg::ItemCompleted(event) => match &event.item {
            TurnItem::SubAgentActivity(activity) if activity.id == "spawn-worker" => {
                Some(activity.agent_thread_id)
            }
            _ => None,
        },
        _ => None,
    })
    .await;
    release_wait.send(()).expect("release wait after spawn");
    wait_for_event(&resumed.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let child = resumed.thread_manager.get_thread(child_id).await?;
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    assert!(
        streaming
            .requests()
            .await
            .iter()
            .any(|body| { String::from_utf8_lossy(body).contains("Message Type: FINAL_ANSWER") })
    );

    for (phase_index, (phase, subscribed, release)) in phases.into_iter().enumerate() {
        resumed
            .codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: format!("Observe the discussion while {phase}."),
                text_elements: vec![],
            }]))
            .await?;
        let turn_id = wait_for_event_match(&resumed.codex, |event| match event {
            EventMsg::TurnStarted(event) => Some(event.turn_id.clone()),
            _ => None,
        })
        .await;
        // The gate keeps the recipient active until the child's post and fanout finish.
        wait_for_event(&resumed.codex, |event| {
            matches!(event, EventMsg::ItemCompleted(event)
                if matches!(&event.item, TurnItem::AgentMessage(message) if message.id == phase))
        })
        .await;
        child
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: format!("Reply to the discussion while {phase}."),
                text_elements: vec![],
            }]))
            .await?;
        wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;
        let requests = streaming
            .requests()
            .await
            .iter()
            .map(|body| serde_json::from_slice::<Value>(body))
            .collect::<serde_json::Result<Vec<_>>>()?;
        let reply_call = format!("reply-{phase}");
        let output = requests
            .iter()
            .filter_map(|request| request["input"].as_array())
            .flatten()
            .find(|item| item["type"] == "function_call_output" && item["call_id"] == reply_call)
            .context("child post output")?;
        let reply: PostMetadata =
            serde_json::from_str(output["output"].as_str().context("child post result")?)?;
        assert_eq!(reply.author.as_str(), "/root/worker");
        release.send(()).expect("release active recipient");
        wait_for_event(&resumed.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;

        let requests = streaming
            .requests()
            .await
            .iter()
            .map(|body| serde_json::from_slice::<Value>(body))
            .collect::<serde_json::Result<Vec<_>>>()?;
        // A delivered notice can start the recipient's next request before the child finishes.
        let request = requests
            .iter()
            .rfind(|request| request["client_metadata"]["turn_id"] == turn_id)
            .context("recipient request")?;
        let input = request["input"].as_array().context("recipient input")?;
        assert_eq!(
            input
                .iter()
                .filter(|item| {
                    item["type"] == "agent_message"
                        && item["author"] == "/root/worker"
                        && item["content"]
                            .to_string()
                            .contains("Message Type: FINAL_ANSWER")
                })
                .count(),
            phase_index + 2,
            "worker completion must be drained before leaving phase: {phase}"
        );
        let notices = input
            .iter()
            .filter(|item| {
                item["type"] == "agent_message"
                    && item["content"]
                        .to_string()
                        .contains("Message Type: CHANNEL_POST")
            })
            .map(|item| {
                (
                    item["author"].clone(),
                    item["recipient"].clone(),
                    item["content"].clone(),
                )
            })
            .collect::<Vec<_>>();
        let expected = if subscribed {
            vec![(
                json!("/root/worker"),
                json!("/root"),
                json!([{"type":"input_text","text":format!(
                    "Message Type: CHANNEL_POST\nSender: /root/worker\nChannel: design\nMessage ID: {}\nThread ID: {}\nPayload:\nReply while {phase}.",
                    reply.message_id, reply.thread_id,
                )}]),
            )]
        } else {
            Vec::new()
        };
        assert_eq!(notices, expected, "phase: {phase}");
    }
    let requests = streaming.requests().await;
    for body in &requests {
        let request: Value = serde_json::from_slice(body)?;
        for name in ["send_message", "followup_task"] {
            assert_eq!(
                responses::namespace_child_tool(&request, "collaboration", name).is_some(),
                !disable_direct_message,
                "{name}",
            );
        }
        for name in [
            "spawn_agent",
            "wait_agent",
            "interrupt_agent",
            "list_agents",
            "post",
        ] {
            assert!(
                responses::namespace_child_tool(&request, "collaboration", name).is_some(),
                "{name}"
            );
        }
    }
    child.shutdown_and_wait().await?;
    resumed.codex.shutdown_and_wait().await?;
    streaming.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn board_clock_failure_does_not_fall_back_or_create_a_channel() -> anyhow::Result<()> {
    let server = responses::start_mock_server().await;
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            tool(
                "failed-post",
                "post",
                json!({"new_channel_name":"design","text":"Not accepted."}),
            ),
            tool("channels-after-failure", "get_channels", json!({})),
            done(),
        ],
    )
    .await;
    let test = test_codex()
        .with_config(|config| {
            configure(config);
            config.include_environment_context = false;
            config.current_time_reminder = Some(codex_core::config::CurrentTimeReminderConfig {
                clock_source: codex_features::CurrentTimeSource::External,
                ..Default::default()
            });
        })
        .with_external_time_provider(std::sync::Arc::new(BoardClock::Unavailable))
        .build_with_auto_env(&server)
        .await?;
    test.submit_turn("Post the decision and list channels.")
        .await?;
    let requests = mock.requests();
    assert!(
        requests[1]
            .function_call_output_text("failed-post")
            .expect("clock error")
            .contains("board clock unavailable")
    );
    let result: Value = serde_json::from_str(
        &requests[2]
            .function_call_output_text("channels-after-failure")
            .expect("channels result"),
    )?;
    assert_eq!(
        result,
        json!({"results":[],"n_returned":0,"has_more":false,"next_cursor":null})
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_instances_share_board_with_fixed_access() -> anyhow::Result<()> {
    use codex_extension_api::ExtensionRegistryBuilder;
    use codex_extension_api::IsolatedSessionExtensions;
    use codex_extension_api::SessionIsolation;
    use codex_extension_api::ToolName;
    use codex_message_board::LocalBoard;
    use codex_protocol::protocol::InternalSessionSource;
    use codex_protocol::protocol::SessionSource;
    use codex_state::SqliteConfig;
    use std::sync::Arc;

    let server = responses::start_mock_server().await;
    let response = |body| vec![StreamingSseChunk { gate: None, body }];
    let (release, gate) = oneshot::channel();
    let mut started = ev_message_item_added("watching", "");
    started["item"]["phase"] = json!("commentary");
    let mut working = ev_assistant_message("watching", "Watching the policy board.");
    working["item"]["phase"] = json!("commentary");
    let (streaming, _) = start_streaming_sse_server(vec![
        response(tool(
            "publish",
            "post",
            json!({"new_channel_name":"policy", "text":"A shared policy"}),
        )),
        response(done()),
        response(tool("permissions", "get_channels", json!({}))),
        response(tool("read", "search_posts", json!({}))),
        response(tool(
            "denied",
            "post",
            json!({"channel_name":"policy", "text":"Cannot publish"}),
        )),
        response(tool("deny-create", "create_channel", json!({"channel_name":"denied"}))),
        response(tool("deny-new", "post", json!({"new_channel_name":"denied", "text":"Cannot publish"}))),
        response(tool("deny-reply", "post", json!({"thread_id":"00000000-0000-4000-8000-000000000099", "text":"Cannot reply"}))),
        response(tool("deny-subscribe", "subscribe", json!({"channel_name":"policy", "target_agent":"/root/00000000000040008000000000000000"}))),
        response(done()),
        response(tool(
            "subscribe",
            "subscribe",
            json!({"channel_name":"policy"}),
        )),
        vec![
            StreamingSseChunk {
                gate: None,
                body: sse(vec![ev_response_created("watching"), started]),
            },
            StreamingSseChunk {
                gate: Some(gate),
                body: sse(vec![
                    working,
                    ev_function_call_with_namespace("checkpoint", "collaboration", "get_channels", "{}"),
                    ev_completed("checkpoint"),
                ]),
            },
        ],
        // Separate responses order the writes before snapshotting last_message_id.
        // Non-parallel tools exclude one another but can acquire the lock in either order.
        response(tool(
            "wrong-board",
            "post",
            json!({
                "channel_name":"policy", "text":"Must not publish",
                "agents_to_notify":["/root/00000000000040008000000000000002"]
            }),
        )),
        response(tool(
            "update",
            "post",
            json!({"channel_name":"policy", "text":"A new policy"}),
        )),
        response(tool(
            "explicit-update",
            "post",
            json!({
                "channel_name":"policy", "text":"An explicit update",
                "agents_to_notify":["/root/00000000000040008000000000000001"]
            }),
        )),
        response(done()),
        // Queued board notices preempt the commentary before its planned checkpoint.
        response(tool("checkpoint", "get_channels", json!({}))),
        response(done()),
    ])
    .await;
    let base_url = format!("{}/v1", streaming.uri());
    let test = test_codex()
        .with_config(move |config| {
            super::configure_scenario_catalog(config);
            config.ephemeral = true;
            config.model_provider.base_url = Some(base_url);
            config
                .features
                .disable(Feature::EnableRequestCompression)
                .expect("capture gated requests");
            config.multi_agent_v2.tool_namespace = Some("collaboration".into());
            config.current_time_reminder = Some(codex_core::config::CurrentTimeReminderConfig {
                clock_source: codex_features::CurrentTimeSource::External,
                ..Default::default()
            });
        })
        .with_external_time_provider(Arc::new(BoardClock::Available))
        .build_with_auto_env(&server)
        .await?;
    let storage = tempfile::tempdir()?;
    let database_home = storage.path().join("data");
    let alias = storage.path().join("alias");
    std::fs::create_dir(&database_home)?;
    core_test_support::create_directory_symlink(&database_home, &alias);
    let board_id = codex_protocol::SessionId::new();
    let writer_board = LocalBoard::new(
        SqliteConfig::new_for_testing(database_home.try_into()?),
        board_id,
    );
    let guardian_board =
        LocalBoard::new(SqliteConfig::new_for_testing(alias.try_into()?), board_id);
    let mut extensions = ExtensionRegistryBuilder::new();
    codex_agent_message_board_host::install_agent_message_board(
        &mut extensions,
        Arc::downgrade(&test.thread_manager),
    );
    let extensions = Arc::new(extensions.build());
    let mut instances = Vec::new();
    for (index, (connection, source)) in [
        (writer_board.read_write(), SessionSource::Cli),
        (
            guardian_board.read_only(),
            SessionSource::Internal(InternalSessionSource::Guardian),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut options = test.start_thread_options().await;
        let internal = source.is_internal();
        options.session_source = Some(source);
        options.reserved_thread_id = Some(codex_protocol::ThreadId::from_string(&format!(
            "00000000-0000-4000-8000-00000000000{index}"
        ))?);
        options
            .thread_extension_init
            .insert(SessionIsolation::Isolated);
        options
            .thread_extension_init
            .insert(IsolatedSessionExtensions(extensions.clone()));
        let mut policy = codex_guardian_reviewer::reviewer_tool_policy();
        policy.allowed_tools.as_mut().unwrap().extend(
            [
                "post",
                "create_channel",
                "get_channels",
                "search_posts",
                "subscribe",
            ]
            .map(|name| ToolName::namespaced("collaboration", name)),
        );
        options.thread_extension_init.insert(policy);
        options.thread_extension_init.insert(connection);
        let instance = if internal {
            test.thread_manager
                .spawn_internal_session(test.session_configured.thread_id, options)
                .await?
        } else {
            test.thread_manager.start_thread(options).await?
        }
        .thread;
        instance
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: "Use the shared policy board.".into(),
                text_elements: vec![],
            }]))
            .await?;
        wait_for_event(&instance, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
        instances.push(instance);
    }
    assert_eq!(streaming.requests().await.len(), 10);

    // Keep the Guardian active while the independent writer delivers a subscribed notice.
    let writer = &instances[0];
    let guardian = &instances[1];
    // A same-tree internal runtime has no board access unless its host supplies a connection.
    let writer_id =
        codex_protocol::ThreadId::from_string(writer.thread_extension_data().level_id())?;
    let mut options = test.start_thread_options().await;
    options.session_source = Some(SessionSource::Internal(InternalSessionSource::Guardian));
    options.reserved_thread_id = Some(codex_protocol::ThreadId::from_string(
        "00000000-0000-4000-8000-000000000002",
    )?);
    let unconnected = test
        .thread_manager
        .spawn_internal_session(writer_id, options)
        .await?;
    assert_eq!(unconnected.session_configured.session_id, writer_id.into());
    guardian
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Watch for updates.".into(),
            text_elements: vec![],
        }]))
        .await?;
    let guardian_turn = wait_for_event_match(guardian, |event| match event {
        EventMsg::TurnStarted(event) => Some(event.turn_id.clone()),
        _ => None,
    })
    .await;
    wait_for_event(guardian, |event| {
        matches!(event, EventMsg::ItemStarted(event)
        if matches!(&event.item, TurnItem::AgentMessage(message) if message.id == "watching"))
    })
    .await;
    writer
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Publish an update.".into(),
            text_elements: vec![],
        }]))
        .await?;
    wait_for_event(writer, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    // Acknowledgement is ordered after both notices in the recipient's submission queue.
    guardian
        .update_thread_settings(ThreadSettingsOverrides::default())
        .await?;
    assert_eq!(
        guardian
            .wait_for_input_activity(&guardian_turn, std::time::Duration::from_secs(/*secs*/ 10))
            .await,
        codex_core::InputWaitOutcome::MailboxActivity,
    );
    release
        .send(())
        .expect("release Guardian after notification delivery");
    wait_for_event(guardian, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    let requests = streaming.requests().await;
    assert!(
        requests
            .iter()
            .any(|body| String::from_utf8_lossy(body).contains("Message Type: CHANNEL_POST"))
    );
    let resumed: Value = serde_json::from_slice(&requests[16])?;
    assert!(
        resumed["input"]
            .to_string()
            .contains("Message Type: CHANNEL_POST")
    );
    assert!(
        !resumed["input"]
            .as_array()
            .context("resumed input")?
            .iter()
            .any(|item| item["call_id"] == "checkpoint"),
        "queued board mail must be read before the planned checkpoint runs",
    );
    let last: Value = serde_json::from_slice(requests.last().unwrap())?;
    let checkpoint = last["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["call_id"] == "checkpoint" && item["type"] == "function_call_output")
        .context("channel checkpoint")?;
    let channels: Value = serde_json::from_str(checkpoint["output"].as_str().unwrap())?;
    assert_eq!(channels["results"][0]["message_count"], 3); // The unconnected runtime's notice was rejected before writing.
    let mut bodies = streaming
        .requests()
        .await
        .iter()
        .map(|body| serde_json::from_slice::<Value>(body))
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert_eq!(bodies.len(), 18);
    for body in &mut bodies {
        for item in body["input"].as_array_mut().context("request input")? {
            if let Some(Value::String(output)) = item.get_mut("output") {
                *output = context_snapshot::normalize_json_lines(output);
            }
        }
    }
    insta::assert_snapshot!(
        "board_connections",
        context_snapshot::format_context_snapshot(
            "Independent Codex runtimes share a local board: a writer publishes, an isolated Guardian reads and cannot publish.",
            &bodies.iter().map(SnapshotEntry::body).collect::<Vec<_>>(),
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );

    unconnected.thread.shutdown_and_wait().await?;
    for instance in instances {
        instance.shutdown_and_wait().await?;
    }
    streaming.shutdown().await;
    Ok(())
}
