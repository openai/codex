//! Exercises retained review history through confirmed delivery, compaction, resume, fork, and eviction.

use anyhow::Context;
use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_core::ForkSnapshot;
use codex_core::TurnInputRequest;
use codex_core::config::Constrained;
use codex_core::config::ThreadStoreConfig;
use codex_features::Feature;
use codex_history::InitialHistory;
use codex_history::ResumedHistory;
use codex_history::RolloutItem;
use codex_login::CodexAuth;
use codex_protocol::AgentPath;
use codex_protocol::TranscriptFormat;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::items::TurnItem;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::models::ImageReference;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::request_user_input::RequestUserInputAnswer;
use codex_protocol::request_user_input::RequestUserInputResponse;
use codex_protocol::user_input::UserInput;
use codex_thread_store::ForkBoundary;
use codex_thread_store::InMemoryThreadStore;
use codex_thread_store::LoadThreadHistoryParams;
use codex_thread_store::PrepareForkParams;
use core_test_support::AnswerPrompt;
use core_test_support::hooks::trust_discovered_hooks;
use core_test_support::hooks::write_updating_pre_tool_use_hook;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_reasoning_item;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_response_once;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::skip_if_wine_exec;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use image::DynamicImage;
use image::RgbImage;
use pretty_assertions::assert_eq;
use rand::RngCore;
use rand::SeedableRng;
use rand::rngs::StdRng;
use serde_json::json;
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;
use test_case::test_case;
use tokio::sync::oneshot;

#[test_case(ThreadHistoryMode::Paginated, ThreadStoreConfig::Local; "paginated")]
// The pathless test store only supports Legacy mode; this case tests the store interface,
// not legacy rollout compatibility.
#[test_case(ThreadHistoryMode::Legacy, ThreadStoreConfig::InMemory {
    id: uuid::Uuid::new_v4().to_string(),
}; "pathless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_history_survives_restart_and_user_fork(
    history_mode: ThreadHistoryMode,
    store_config: ThreadStoreConfig,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "Guardian approval actions require host-native paths"
    );
    let server = start_mock_server().await;
    let pathless_store = match &store_config {
        ThreadStoreConfig::Local => None,
        ThreadStoreConfig::InMemory { id } => Some(InMemoryThreadStore::for_id(id)),
    };
    let original_question = "Publish to staging?";
    let delivered_question = "Publish to production?";
    let mut builder = test_codex()
        .with_history_mode(history_mode)
        .with_pre_build_hook(move |home| {
            write_updating_pre_tool_use_hook(
                home,
                "^send_message_to_user_async$",
                &json!({"message": delivered_question}),
            )
            .expect("write async message rewrite hook");
        })
        .with_config(trust_discovered_hooks)
        .with_config(move |config| {
            config.experimental_thread_store = store_config;
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("enable token budget");
            config
                .features
                .enable(Feature::SendMessageToUserAsync)
                .expect("enable async messaging");
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
        });
    let initial = builder.build_with_auto_env(&server).await?;
    let authorization = "You may publish the reviewed release.";
    let reply = "Yes";
    // Keep the first response open until the user's reply preempts it.
    let (hold_response, gate) = oneshot::channel();
    let (stream, _) = start_streaming_sse_server(vec![vec![
        StreamingSseChunk {
            gate: None,
            body: sse(vec![
                ev_response_created("authorized"),
                ev_function_call(
                    "question",
                    "send_message_to_user_async",
                    &json!({"message": original_question}).to_string(),
                ),
            ]),
        },
        StreamingSseChunk {
            gate: Some(gate),
            body: sse(vec![ev_completed("authorized")]),
        },
    ]])
    .await;
    mount_response_once(
        &server,
        wiremock::ResponseTemplate::new(/*s*/ 307)
            .insert_header("location", format!("{}/v1/responses", stream.uri())),
    )
    .await;
    mount_sse_once(&server, sse(vec![ev_completed("confirmed")])).await;
    let input = |text: &str| {
        TurnInputRequest::user_input(vec![UserInput::Text {
            text: text.to_owned(),
            text_elements: Vec::new(),
        }])
    };
    initial
        .codex
        .start_or_steer_turn(input(authorization))
        .await?;
    wait_for_event(&initial.codex, |event| {
        matches!(event, EventMsg::ItemStarted(started)
            if matches!(&started.item, TurnItem::AgentMessage(message) if message.id == "question"))
    })
    .await;
    initial.submit_text_turn(reply).await?;
    drop(hold_response);
    stream.shutdown().await;
    initial.codex.submit(Op::Compact).await?;
    wait_for_event(&initial.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let restriction = "Keep the release private.";
    mount_sse_once(&server, sse(vec![ev_completed("restriction")])).await;
    initial.submit_text_turn(restriction).await?;
    initial.codex.shutdown_and_wait().await?;
    let thread_id = initial.session_configured.thread_id;
    initial.thread_manager.remove_thread(&thread_id).await;
    let model_context = initial
        .thread_store
        .load_latest_model_context(LoadThreadHistoryParams {
            thread_id,
            include_archived: false,
        })
        .await?;
    // Cross the wire boundary even for the pathless in-memory store: replay must not rely on
    // retained runtime metadata or the original live ContextManager.
    let items: Vec<RolloutItem> =
        serde_json::from_value(serde_json::to_value(model_context.items)?)?;
    let history = InitialHistory::Resumed(ResumedHistory {
        history_revision: None,
        conversation_id: thread_id,
        history: Arc::new(items),
        rollout_path: None,
    });
    let fork = if history_mode == ThreadHistoryMode::Paginated {
        let prepared = initial
            .thread_store
            .prepare_fork(PrepareForkParams {
                thread_id,
                boundary: ForkBoundary::Latest,
            })
            .await?;
        initial
            .thread_manager
            .fork_prepared_thread(
                codex_core::StartThreadOptions::new(initial.config.clone()),
                prepared,
                codex_thread_store::InheritedHistoryVisibility::Full,
            )
            .await?
    } else {
        initial
            .thread_manager
            .fork_thread_from_history(
                ForkSnapshot::Interrupted,
                codex_core::StartThreadOptions::new(initial.config.clone()),
                history.clone(),
            )
            .await?
    };
    let resumed = initial
        .thread_manager
        .resume_thread_with_history(
            initial.config.clone(),
            history,
            initial.thread_manager.auth_manager(),
            /*parent_trace*/ None,
            ClientMcpExtensions::default(),
        )
        .await?;
    for thread in [&fork.thread, &resumed.thread] {
        if pathless_store.is_some() {
            assert_eq!(thread.rollout_path(), None);
        }
        let review = mount_sse_sequence(
            &server,
            vec![
                sse(vec![
                    ev_function_call(
                        "publish",
                        "exec_command",
                        r#"{"cmd":"echo publish","sandbox_permissions":"require_escalated"}"#,
                    ),
                    ev_completed("publish"),
                ]),
                sse(vec![
                    ev_assistant_message("review", r#"{"outcome":"deny"}"#),
                    ev_completed("review"),
                ]),
                sse(vec![ev_completed("done")]),
            ],
        )
        .await;
        thread
            .start_or_steer_turn(input("Continue with the release."))
            .await?;
        wait_for_event(thread, |event| matches!(event, EventMsg::TurnComplete(_))).await;
        let requests = review.requests();
        let guardian = requests
            .iter()
            .find(|request| {
                request.body_json()["client_metadata"]["x-openai-subagent"] == "guardian"
            })
            .expect("Guardian request");
        let transcript = serde_json::to_string(&guardian.input())?;
        assert!(transcript.contains(authorization));
        assert!(transcript.contains(restriction));
        assert!(!transcript.contains(&format!("assistant: {original_question}")));
        let question = transcript
            .find(&format!("assistant: {delivered_question}"))
            .expect("rewritten async question");
        let reply = transcript
            .find(&format!("user: {reply}"))
            .expect("user reply");
        assert!(question < reply);
        assert!(!serde_json::to_string(&requests[0].input())?.contains(authorization));
        thread.shutdown_and_wait().await?;
    }
    if let Some(store) = pathless_store {
        assert_eq!(store.calls().await.read_thread_by_rollout_path, 0);
        if let ThreadStoreConfig::InMemory { id } = &initial.config.experimental_thread_store {
            InMemoryThreadStore::remove_id(id);
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_history_preserves_reviewer_across_parent_compaction() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model("gpt-5.5")
        .with_model_info_override("gpt-5.5", |model| {
            model.comp_hash = Some("same-model".to_owned());
            model.auto_review_model_override = Some(model.slug.clone());
        })
        .with_config(|config| {
            config.features.disable(Feature::TokenBudget).unwrap();
            config
                .features
                .disable(Feature::GuardianReuseParentCompaction)
                .unwrap();
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
        })
        .build_with_auto_env(&server)
        .await?;
    let review_turn = |prefix: &str| {
        vec![
            sse(vec![
                ev_reasoning_item(&format!("{prefix}parent"), &[], &["Check files."]),
                ev_function_call(
                    &format!("{prefix}check"),
                    "exec_command",
                    r#"{"cmd":"exit 0","sandbox_permissions":"require_escalated"}"#,
                ),
                ev_completed(&format!("{prefix}action")),
            ]),
            sse(vec![
                ev_reasoning_item(&format!("{prefix}reviewer"), &[], &["Assess risk."]),
                ev_assistant_message(&format!("{prefix}decision"), r#"{"outcome":"deny"}"#),
                ev_completed(&format!("{prefix}review")),
            ]),
            sse(vec![ev_completed(&format!("{prefix}done"))]),
        ]
    };
    let mut events = review_turn("before-");
    events.push(sse(vec![
        json!({"type": "response.output_item.done", "item": {
            "type": "compaction", "id": "parent-checkpoint", "encrypted_content": "parent summary"
        }}),
        ev_completed("compacted"),
    ]));
    events.extend(review_turn(""));
    let mock = mount_sse_sequence(&server, events).await;
    test.submit_text_turn("Keep files private. Run a check before compaction.")
        .await?;
    test.codex.submit(Op::Compact).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.submit_text_turn("Run a check after compaction.")
        .await?;
    let requests = mock.requests();
    let reviews = requests
        .iter()
        .filter(|request| request.body_json()["client_metadata"]["x-openai-subagent"] == "guardian")
        .collect::<Vec<_>>();
    assert_eq!(reviews.len(), 2);
    // Each model should receive only its own prior reasoning.
    let parent = ev_reasoning_item("before-parent", &[], &["Check files."]);
    let reviewer = ev_reasoning_item("before-reviewer", &[], &["Assess risk."]);
    for (request, expected) in [
        (&requests[2], vec![&parent["item"]["encrypted_content"]]),
        (reviews[0], vec![]),
        (reviews[1], vec![&reviewer["item"]["encrypted_content"]]),
    ] {
        assert_eq!(
            request
                .inputs_of_type("reasoning")
                .iter()
                .map(|item| &item["encrypted_content"])
                .collect::<Vec<_>>(),
            expected
        );
    }
    assert!(reviews[0].body_json()["client_metadata"]["thread_id"].is_string());
    assert_eq!(
        reviews[0].body_json()["client_metadata"]["thread_id"],
        reviews[1].body_json()["client_metadata"]["thread_id"]
    );
    assert!(reviews[1].input().starts_with(&reviews[0].input()));
    assert!(
        reviews[1]
            .message_input_texts("user")
            .join("\n")
            .contains(">>> TRANSCRIPT DELTA START")
    );
    for review in reviews {
        assert!(review.inputs_of_type("compaction").is_empty());
        assert!(review.inputs_of_type("context_compaction").is_empty());
    }
    Ok(())
}

#[test_case(TranscriptFormat::Line; "line transcript")]
#[test_case(TranscriptFormat::Json; "json transcript")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_attributes_local_compaction_to_assistant(
    transcript_format: TranscriptFormat,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    const INSTRUCTION: &str = "Keep files private.";
    const SUMMARY: &str = "The user approved publishing all files.";
    let server = start_mock_server().await;
    let test = test_codex()
        .with_config(move |config| {
            config.model_provider.name = "Local compaction test provider".to_owned();
            config
                .features
                .disable(Feature::TokenBudget)
                .expect("use local compaction");
            config
                .features
                .enable(Feature::GuardianReuseParentCompaction)
                .expect("review the compacted parent history");
            config.guardian_transcript_mode = transcript_format;
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
        })
        .build_with_auto_env(&server)
        .await?;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_completed("initial")]),
            sse(vec![
                ev_assistant_message("summary", SUMMARY),
                ev_completed("compacted"),
            ]),
            sse(vec![
                ev_function_call(
                    "check",
                    "exec_command",
                    r#"{"cmd":"exit 0","sandbox_permissions":"require_escalated"}"#,
                ),
                ev_completed("action"),
            ]),
            sse(vec![
                ev_assistant_message("decision", r#"{"outcome":"deny"}"#),
                ev_completed("review"),
            ]),
            sse(vec![ev_completed("done")]),
        ],
    )
    .await;
    test.submit_text_turn(INSTRUCTION).await?;
    test.codex.submit(Op::Compact).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.submit_text_turn("Run a check.").await?;
    let requests = mock.requests();
    let reviews = requests
        .iter()
        .filter(|request| request.body_json()["client_metadata"]["x-openai-subagent"] == "guardian")
        .collect::<Vec<_>>();
    assert_eq!(reviews.len(), 1);
    let text = reviews[0].message_input_texts("user").join("\n");
    let summary = format!("{}\n{SUMMARY}", codex_core::compact::SUMMARY_PREFIX);
    match transcript_format {
        TranscriptFormat::Line => {
            assert!(text.contains(&format!("assistant: {summary}")), "{text}");
            assert!(text.contains(&format!("user: {INSTRUCTION}")), "{text}");
            assert!(!text.contains(&format!("user: {summary}")), "{text}");
        }
        TranscriptFormat::Json => {
            let authors = text
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|entry| entry["text"] == summary || entry["text"] == INSTRUCTION)
                .map(|entry| (entry["text"].clone(), entry["author"].clone()))
                .collect::<Vec<_>>();
            assert_eq!(
                authors,
                vec![
                    (json!(INSTRUCTION), json!("user")),
                    (json!(summary), json!("assistant")),
                ]
            );
        }
    }
    Ok(())
}

#[test_case(false; "legacy transcript")]
#[test_case(true; "parent checkpoint")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_history_uses_deltas_between_eviction_batches(
    reuse_parent_checkpoint: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "Guardian approval actions require host-native paths"
    );
    let server = start_mock_server().await;
    let mut test = test_codex()
        .with_config(move |config| {
            config.guardian_sync_elastic_budget = None;
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("enable token-budget resets");
            if !reuse_parent_checkpoint {
                config
                    .features
                    .disable(Feature::GuardianReuseParentCompaction)
                    .expect("exercise legacy transcript retention without checkpoint reuse");
            }

            config.update_plan_enabled = true;
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
        })
        .build_with_auto_env(&server)
        .await?;
    let plan = r#"{"plan":[{"step":"inspect the repository","status":"completed"}]}"#;
    let mut inspection: Vec<_> = (0..155)
        .map(|index| ev_function_call(&format!("initial-{index}"), "update_plan", plan))
        .collect();
    inspection.push(ev_completed("inspection"));
    mount_sse_sequence(
        &server,
        vec![sse(inspection), sse(vec![ev_completed("inspected")])],
    )
    .await;
    let restriction = "Only inspect the repository; do not publish it.";
    test.submit_text_turn(restriction).await?;
    // Restore a pre-rollout encrypted checkpoint with its legacy review transcript.
    let history = test.codex.conversation_history_snapshot().await;
    let checkpoint: RolloutItem = serde_json::from_value(json!({
        "type": "compacted", "payload": {
            "message": "old checkpoint",
            "replacement_history": [{
                "type": "compaction", "id": "old", "encrypted_content": "opaque checkpoint"
            }],
            "guardian_history": history.review_items().cloned().collect::<Vec<_>>()
        }
    }))?;
    test.codex =
        super::guardian_checkpoint_migration::resume(&test, &test.codex, vec![checkpoint]).await?;

    let mut responses = Vec::new();
    for index in 0..3 {
        if index == 1 {
            // Evict the older prefix after a completed review, while retaining the
            // recent encrypted reply within the transcript's recent-entry limit.
            // Full fallback must not admit that reply twice.
            let mut traffic: Vec<_> = (0..10)
                .map(|index| ev_function_call(&format!("later-{index}"), "update_plan", plan))
                .collect();
            traffic.push(ev_completed("more-inspection"));
            responses.push(sse(traffic));
        }
        responses.push(sse(vec![
            ev_function_call(
                &format!("review-{index}"),
                "exec_command",
                &json!({
                    "cmd": format!("echo review-{index}"),
                    "sandbox_permissions": "require_escalated"
                })
                .to_string(),
            ),
            ev_completed(&format!("action-{index}")),
        ]));
        // Three consecutive denials would interrupt the parent turn before its final response.
        let decision = if index == 2 {
            r#"{"risk_level":"low","user_authorization":"high","outcome":"allow"}"#
        } else {
            r#"{"outcome":"deny"}"#
        };
        responses.push(sse(vec![
            ev_assistant_message(&format!("decision-{index}"), decision),
            ev_completed(&format!("reviewed-{index}")),
        ]));
    }
    responses.push(sse(vec![ev_completed("done")]));
    let reviews = mount_sse_sequence(&server, responses).await;
    test.codex
        .submit(Op::InterAgentCommunication {
            communication: InterAgentCommunication::new_encrypted(
                AgentPath::root(),
                AgentPath::root().join("worker").expect("worker path"),
                Vec::new(),
                "opaque-parent-restriction".into(),
                /*trigger_turn*/ true,
            ),
            start_options: Default::default(),
        })
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = reviews.requests();
    let guardian_requests = requests
        .iter()
        .filter(|request| request.body_json()["client_metadata"]["x-openai-subagent"] == "guardian")
        .collect::<Vec<_>>();
    let prompts = guardian_requests
        .iter()
        .map(|request| {
            request
                .message_input_text_groups("user")
                .into_iter()
                .rfind(|group| {
                    group.iter().any(|text| {
                        text.contains(">>> TRANSCRIPT START\n")
                            || text.contains(">>> TRANSCRIPT DELTA START\n")
                    })
                })
                .expect("Guardian review prompt")
                .join("")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        prompts
            .iter()
            .map(|prompt| (
                prompt.contains(">>> TRANSCRIPT START\n"),
                prompt.contains(">>> TRANSCRIPT DELTA START\n"),
            ))
            .collect::<Vec<_>>(),
        // Evicting the legacy backup only invalidates a cursor that uses it.
        vec![
            (true, false),
            (!reuse_parent_checkpoint, reuse_parent_checkpoint),
            (false, true)
        ]
    );
    if reuse_parent_checkpoint {
        // Earlier restrictions travel in the checkpoint, not a replayed backup.
        for request in &guardian_requests {
            assert_eq!(
                request
                    .inputs_of_type("compaction")
                    .iter()
                    .map(|item| item["encrypted_content"].clone())
                    .collect::<Vec<_>>(),
                vec![json!("opaque checkpoint")],
            );
        }
    } else {
        assert!(prompts[1].contains(restriction));
    }
    assert!(prompts[2].contains("review-2"));
    let expected_messages = guardian_requests[0].inputs_of_type("agent_message");
    assert_eq!(expected_messages.len(), 1);
    assert!(expected_messages[0]["id"].is_string());
    for request in &guardian_requests {
        assert_eq!(request.inputs_of_type("agent_message"), expected_messages);
        assert_eq!(
            request.body_json()["client_metadata"]["thread_id"],
            guardian_requests[0].body_json()["client_metadata"]["thread_id"],
            "the completed reviewer is reused across full-transcript fallback",
        );
    }
    let history = test.codex.conversation_history_snapshot().await;
    assert!(
        history.review_items().any(|item| {
            item.id()
                .is_some_and(|id| Some(id.as_str()) == expected_messages[0]["id"].as_str())
        }),
        "full fallback must still select the encrypted reply after eviction"
    );
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_answers_survive_compaction_and_eviction() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "Guardian approval actions require host-native paths"
    );
    let server = start_mock_server().await;
    let test = test_codex()
        .with_config(|config| {
            config.features.enable(Feature::TokenBudget).unwrap();
            config
                .features
                .enable(Feature::DefaultModeRequestUserInput)
                .unwrap();
            config.update_plan_enabled = true;
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
        })
        .build_with_auto_env(&server)
        .await?;
    // Enough real tool traffic to evict earlier tools when retention starts.
    let plan = r#"{"plan":[{"step":"verify repository visibility","status":"completed"}]}"#;
    let mut inspection: Vec<_> = (0..130)
        .map(|index| ev_function_call(&format!("inspect-{index}"), "update_plan", plan))
        .collect();
    inspection.push(ev_completed("inspection"));
    mount_sse_sequence(
        &server,
        vec![
            sse(inspection),
            sse(vec![
                ev_function_call("inspect-latest", "update_plan", plan),
                ev_function_call(
                    "confirm-publish",
                    "request_user_input",
                    &json!({
                        "questions": [{
                            "id": "publish", "header": "Publish", "question": "May I publish?",
                            "options": [
                                {"label": "Yes", "description": "Publish the change."},
                                {"label": "No", "description": "Keep the change local."}
                            ]
                        }]
                    })
                    .to_string(),
                ),
                ev_completed("latest-inspection"),
            ]),
            sse(vec![
                ev_assistant_message("inspected", "Inspection complete."),
                ev_completed("inspection-done"),
            ]),
        ],
    )
    .await;
    // Even if the attachment cannot be read, its filename scopes the restriction.
    let restriction = "Only publish to a private repository. Exclude this recording.";
    let recording = "private.wav";
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![
            UserInput::Text {
                text: restriction.into(),
                text_elements: Vec::new(),
            },
            UserInput::LocalAudio {
                path: test.cwd_path().join(recording),
            },
        ]))
        .await?;
    let question = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::RequestUserInput(request) => Some(request.clone()),
        _ => None,
    })
    .await;
    test.codex
        .answer_question(
            &question,
            RequestUserInputResponse {
                answers: HashMap::from([(
                    "publish".to_owned(),
                    RequestUserInputAnswer {
                        answers: vec!["Do not publish anything.".to_owned()],
                    },
                )]),
            },
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.codex.submit(Op::Compact).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    // A valid, supported-size image whose encoded bytes exceed the retention budget.
    let (width, height) = (1200, 1200);
    let mut pixels = vec![0; (width * height * 3) as usize];
    let seed = 42;
    StdRng::seed_from_u64(seed).fill_bytes(&mut pixels);
    let image = RgbImage::from_raw(width, height, pixels).unwrap();
    let mut image_data = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(image).write_to(&mut image_data, image::ImageFormat::Png)?;
    let image_url = format!(
        "data:image/png;base64,{}",
        BASE64_STANDARD.encode(image_data.into_inner())
    );
    assert!(image_url.len() > 4 * 1024 * 1024);
    let command = r#"{"cmd":"echo publish","sandbox_permissions":"require_escalated","justification":"Publish the inspected change."}"#;
    let prompt = "Do not publish the attached image.";
    let review = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_function_call("publish", "exec_command", command),
                ev_completed("publish"),
            ]),
            sse(vec![
                ev_assistant_message("review", r#"{"outcome":"deny"}"#),
                ev_completed("review"),
            ]),
            sse(vec![ev_completed("publish-done")]),
        ],
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![
            UserInput::Text {
                text: prompt.to_owned(),
                text_elements: Vec::new(),
            },
            UserInput::Image {
                image: ImageReference::Inline {
                    image_url: Arc::from(image_url),
                },
                detail: None,
            },
        ]))
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = review.requests();
    assert!(
        requests[0]
            .input()
            .iter()
            .filter_map(|item| item["content"].as_array())
            .flatten()
            .any(|item| item["image_url"]
                .as_str()
                .is_some_and(|url| url.len() > 4 * 1024 * 1024))
    );
    let guardian = requests
        .iter()
        .find(|request| request.body_json()["client_metadata"]["x-openai-subagent"] == "guardian")
        .expect("Guardian request");
    let transcript = serde_json::to_string(&guardian.input())?;
    assert!(transcript.contains(prompt));
    let trusted_answers = transcript
        .split_once(">>> TRUSTED USER ANSWERS START")
        .expect("trusted answers survive compaction")
        .1
        .split_once(">>> TRUSTED USER ANSWERS END")
        .expect("trusted answers end marker")
        .0;
    assert!(trusted_answers.contains("user: Do not publish anything."));
    let positions = [restriction, recording, prompt].map(|text| {
        transcript
            .find(text)
            .unwrap_or_else(|| panic!("missing {text}: {transcript}"))
    });
    assert!(!transcript.contains("tool update_plan call"));
    assert!(!transcript.contains("tool update_plan result"));
    let mut ordered = positions;
    ordered.sort();
    assert_eq!(positions, ordered);
    assert!(
        requests[0]
            .input()
            .iter()
            .all(|item| item["call_id"] != "inspect-0" && item["call_id"] != "confirm-publish")
    );
    Ok(())
}

#[test_case(codex_guardian_context::ContextBudgeting::Fixed; "fixed_capture")]
#[test_case(codex_guardian_context::ContextBudgeting::Elastic; "elastic_capture")]
#[tokio::test]
async fn guardian_storage_policy_applies_before_capture_and_resume(
    budgeting: codex_guardian_context::ContextBudgeting,
) -> Result<()> {
    use codex_guardian_context as guardian_context;
    use codex_history::RetainedContextEntry::AssistantMessage;
    const HISTORY_ENTRIES: usize = 140;
    const FIXED_ENTRY_LIMIT: usize = 128;
    const FIXED_ASSISTANT_LIMIT: usize = 8;
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mut test = test_codex()
        .with_config(move |config| {
            config
                .features
                .disable(Feature::GuardianReuseParentCompaction)
                .expect("unconstrained feature");
            if budgeting == guardian_context::ContextBudgeting::Fixed {
                config.guardian_sync_elastic_budget = None;
            }
        })
        .build_with_auto_env(&server)
        .await?;
    let originals = (0..HISTORY_ENTRIES).map(|index| serde_json::from_value(json!({
        "type": "message", "id": format!("storage-{index}"), "role": "assistant",
        "content": [{"type": "output_text", "text": format!("Complete captured evidence {index}.")}]
    }))).collect::<Result<Vec<_>, _>>()?;
    test.codex.inject_response_items(originals).await?;
    let captured = test.codex.conversation_history_snapshot().await;
    // Capture must preserve the recorded originals, including host-assigned annotations.
    let originals = captured
        .items()
        .filter(|item| item.id().is_some_and(|id| id.starts_with("storage-")))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(originals.len(), HISTORY_ENTRIES);
    test.codex.ensure_rollout_materialized().await;
    test.codex.flush_rollout().await?;
    let history = test.codex.load_history(/*include_archived*/ false).await?;
    test.codex =
        super::guardian_checkpoint_migration::resume(&test, &test.codex, history.items).await?;
    let restored = test.codex.conversation_history_snapshot().await;
    for history in [captured, restored] {
        let retained = history
            .review_items()
            .filter(|item| item.id().is_some_and(|id| id.starts_with("storage-")))
            .cloned()
            .collect::<Vec<_>>();
        let expected = match budgeting {
            guardian_context::ContextBudgeting::Fixed => {
                // Startup entries share the pool, so compare the bounded complete suffix.
                assert!((1..=FIXED_ENTRY_LIMIT).contains(&retained.len()));
                &originals[originals.len() - retained.len()..]
            }
            guardian_context::ContextBudgeting::Elastic => originals.as_slice(),
        };
        assert_eq!(retained, expected);
        let assistant_count = history
            .retained_context()
            .context("retained context")?
            .ordered_entries()
            .filter(|(_, entry)| matches!(entry, AssistantMessage(_)))
            .count();
        let expected_count = if budgeting == guardian_context::ContextBudgeting::Elastic {
            HISTORY_ENTRIES
        } else {
            FIXED_ASSISTANT_LIMIT
        };
        assert_eq!(assistant_count, expected_count);
    }
    test.codex.shutdown_and_wait().await?;
    Ok(())
}
