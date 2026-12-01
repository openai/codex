//! Snapshots a worker's retained history and unread mail across idle eviction and follow-up.

use super::*;
use crate::suite::turn_input_submission::RecoveryLifecycleBarrier;
use crate::suite::turn_input_submission::TestAdmission;
use codex_core::ThreadEvictionOutcome;
use codex_exec_server::CreateDirectoryOptions;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnSettingsUpdate;
use codex_protocol::protocol::TurnSettingsUpdateOutcome;
use core_test_support::ThreadIdle;
use core_test_support::responses;
use core_test_support::submit_thread_settings;
use pretty_assertions::assert_eq;
use std::sync::atomic::Ordering;

#[test_case::test_case(MultiAgentVersion::V2; "v2_followup_task")]
#[test_case::test_case(MultiAgentVersion::V3; "v3_encrypted_send_message")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_eviction_preserves_worker_context_for_followup(
    version: MultiAgentVersion,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let wake = Arc::new(RecoveryLifecycleBarrier::default());
    let admission = Arc::new(TestAdmission::default());
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.turn_start_admission(admission.clone());
    extensions.thread_lifecycle_contributor(Arc::new(ThreadIdle));
    extensions.turn_lifecycle_contributor(wake.clone());
    let mut test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_config(move |config| {
            configure_scenario_catalog(config);
            config
                .features
                .set_enabled(
                    Feature::WakeOnAgentMessages,
                    version == MultiAgentVersion::V3,
                )
                .expect("configure message wake");
            // This scenario uses client_echo; omit platform-specific shell schemas.
            config
                .features
                .disable(Feature::ShellTool)
                .expect("disable shell tools");
            config
                .features
                .enable(Feature::SubagentThreadEnvironments)
                .expect("enable configured environment inheritance");
            config
                .features
                .enable(Feature::Collab)
                .expect("enable collaboration");
            config
                .features
                .enable(Feature::MultiAgentV2)
                .expect("enable the worker runtime");
            config
                .features
                .enable(Feature::MultiAgentV2DynamicTools)
                .expect("enable worker access to client_echo");
            // Even when V2 direct messages are disabled, V3 needs an explicit report path.
            config.multi_agent_v2.disable_direct_message = version == MultiAgentVersion::V3;
            config.multi_agent_v2.max_concurrent_threads_per_session = 2;
        })
        .with_model_info_override("gpt-5.6-sol", move |model| {
            model.multi_agent_version = Some(version);
        })
        .build_with_auto_env(&server)
        .await?;
    // Reuse the client-tool flow to hold each worker result until the parent is idle.
    // Otherwise completion mail can race the parent's next model request in the snapshot.
    test.codex.shutdown_and_wait().await?;
    let root = test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
                name: "client_echo".to_string(),
                description: "Echo the supplied message through the client.".to_string(),
                input_schema: json!({
                    "type": "object", "properties": {"message": {"type": "string"}},
                    "required": ["message"], "additionalProperties": false,
                }),
                defer_loading: false,
            })],
            environments: Some(Vec::new()),
            ..StartThreadOptions::new(test.config.clone())
        })
        .await?;
    test.codex = root.thread;
    test.session_configured = root.session_configured;
    let configured = test.codex.environment_selections().await;
    let mut temporary = test.executor_environment().selection().clone();
    temporary.cwd = test.workspace_path_uri("turn-only-workspace")?;
    temporary.workspace_roots = vec![temporary.cwd.clone()];
    test.fs()
        .create_directory(
            &temporary.cwd,
            CreateDirectoryOptions {
                recursive: false,
                follow_symlinks: true,
            },
            /*sandbox*/ None,
        )
        .await?;
    let parent_id = test.session_configured.session_id.to_string();
    let mut created = test.thread_manager.subscribe_thread_created();
    let mut child_id = None;

    let (idle_tool, idle_arguments, wake_tool, wake_message) = if version == MultiAgentVersion::V3 {
        (
            "list_agents",
            json!({"path_prefix": "/root/worker"}),
            "send_message",
            "Continue the migration using the new API.",
        )
    } else {
        (
            "send_message",
            json!({"target": "worker", "message": "Use the new API for the migration."}),
            "followup_task",
            "Continue the migration with the queued note.",
        )
    };
    for (tool, arguments, answer) in [
        (
            "spawn_agent",
            json!({
                "task_name": "worker", "fork_turns": "none",
                "message": "Check who owns the API migration."
            }),
            "Mira owns the API migration.",
        ),
        (idle_tool, idle_arguments, ""),
        (
            wake_tool,
            json!({"target": "worker", "message": wake_message}),
            "I will continue with Mira using the new API.",
        ),
    ] {
        let call_id = format!("eviction-{tool}");
        responses::mount_sse_once_match(
            &server,
            wiremock::matchers::header("thread-id", parent_id.clone()),
            sse(vec![
                ev_function_call_with_namespace(
                    &call_id,
                    "collaboration",
                    tool,
                    &arguments.to_string(),
                ),
                ev_completed("parent-call"),
            ]),
        )
        .await;
        let expected_parent = parent_id.clone();
        responses::mount_sse_once_match(
            &server,
            move |request: &wiremock::Request| {
                request
                    .headers
                    .get("thread-id")
                    .is_some_and(|id| id == expected_parent.as_str())
                    && String::from_utf8_lossy(&request.body).contains(&call_id)
            },
            sse(vec![ev_completed("parent-done")]),
        )
        .await;
        if tool != idle_tool {
            let parent_id = parent_id.clone();
            responses::mount_sse_once_match(
                &server,
                move |request: &wiremock::Request| {
                    request
                        .headers
                        .get("thread-id")
                        .is_some_and(|id| id != parent_id.as_str())
                },
                sse(vec![
                    responses::ev_function_call(
                        &format!("worker-echo-{tool}"),
                        "client_echo",
                        &json!({"message": answer}).to_string(),
                    ),
                    ev_completed("worker-echo"),
                ]),
            )
            .await;
        }
        test.submit_text_turn(&format!("Run {tool} for the API migration."))
            .await?;
        ThreadIdle::wait(&test.codex).await;

        if tool == idle_tool {
            let id = child_id.expect("spawned child");
            let child = test.thread_manager.get_thread(id).await?;
            assert_eq!(child.environment_selections().await, configured);
            // Flush submission dispatch before idle cleanup starts.
            submit_thread_settings(&child, ThreadSettingsOverrides::default()).await?;
            assert_eq!(
                test.thread_manager.try_evict_v2_thread(child).await?,
                ThreadEvictionOutcome::Evicted,
            );
            assert!(test.thread_manager.get_thread(id).await.is_err());
            assert_eq!(
                responses::received_responses_requests(&server)
                    .await
                    .iter()
                    .filter(|request| request.header("thread-id").as_deref()
                        != Some(parent_id.as_str()))
                    .count(),
                2,
                "queue-only mail and eviction must not start another model turn",
            );
        } else {
            let id = created.recv().await?;
            if let Some(child_id) = child_id {
                assert_eq!(id, child_id, "the follow-up must reload the same child");
            } else {
                child_id = Some(id);
            }
            let child = test.thread_manager.get_thread(id).await?;
            assert_eq!(child.environment_selections().await, configured);
            let call = wait_for_event_match(&child, |event| match event {
                EventMsg::DynamicToolCallRequest(call) => Some(call.clone()),
                _ => None,
            })
            .await;
            assert_eq!(call.call_id, format!("worker-echo-{tool}"));
            assert_eq!(
                child
                    .current_turn_environment_selections(&call.turn_id)
                    .await,
                Some(Vec::new()),
            );
            // A child-owned temporary attachment must disappear across idle eviction.
            let (reply, outcome) = tokio::sync::oneshot::channel();
            child
                .submit(Op::TurnSettings {
                    turn_id: call.turn_id,
                    update: TurnSettingsUpdate {
                        environments: Some(vec![temporary.clone().into_request()]),
                        ..Default::default()
                    },
                    reply,
                })
                .await?;
            assert_eq!(outcome.await?, TurnSettingsUpdateOutcome::Applied);
            let events = if version == MultiAgentVersion::V3 && tool == wake_tool {
                // Drain while the worker is still running and the root is idle.
                admission.0.store(true, Ordering::SeqCst);
                wake.block_next.store(true, Ordering::SeqCst);
                vec![
                    ev_function_call_with_namespace(
                        "report",
                        "collaboration",
                        "send_message",
                        &json!({"target": "/root", "message": answer}).to_string(),
                    ),
                    ev_function_call_with_namespace(
                        "stop",
                        "collaboration",
                        "stop_agent",
                        r#"{"target":"/root/worker"}"#,
                    ),
                    ev_completed("worker-stopped"),
                ]
            } else {
                vec![
                    ev_assistant_message("worker-result", answer),
                    ev_completed("worker-done"),
                ]
            };
            responses::mount_sse_once_match(
                &server,
                wiremock::matchers::header("thread-id", id.to_string()),
                sse(events),
            )
            .await;
            child
                .submit(Op::DynamicToolResponse {
                    id: call.call_id,
                    response: DynamicToolResponse {
                        content_items: vec![DynamicToolCallOutputContentItem::InputText {
                            text: answer.to_string(),
                        }],
                        success: true,
                    },
                })
                .await?;
            wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;
            ThreadIdle::wait(&child).await;
            submit_thread_settings(&test.codex, ThreadSettingsOverrides::default()).await?;
        }
    }

    if version == MultiAgentVersion::V3 {
        // The settings update fences delivery. Only reopening admission may wake the root.
        assert!(!test.codex.has_active_turn().await);
        admission.0.store(false, Ordering::SeqCst);
        admission.1.send_replace(());
        wake.entered.notified().await;
        // Stop the wake before the parent reads the report, then hand off the idle tree.
        test.codex.submit(Op::Interrupt).await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnAborted(_))
        })
        .await;
        submit_thread_settings(&test.codex, ThreadSettingsOverrides::default()).await?;
        let suspended = test
            .thread_manager
            .suspend_agent_tree(&test.codex)
            .await?
            .expect("suspended root");
        assert_eq!(suspended.root_turn_id, None);
        assert_eq!(suspended.wake_root_after, None);
        // Only the resumed worker's explicit report should survive the interrupted wake.
        let (history, _, _) = codex_rollout::RolloutRecorder::load_rollout_items(
            &test.codex.rollout_path().expect("root rollout"),
        )
        .await?;
        let reports: Vec<_> = history
            .iter()
            .filter_map(|item| match item {
                RolloutItem::ResponseItem(item) => match &item.item {
                    ResponseItem::AgentMessage { content, .. } => Some(content.as_slice()),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert!(
            matches!(
                reports.as_slice(),
                [[_, AgentMessageInputContent::EncryptedContent { encrypted_content }]]
                    if encrypted_content == "I will continue with Mira using the new API."
            ),
            "{reports:?}"
        );
    }
    let mut requests = responses::received_responses_requests(&server).await;
    // Preserve each stream's complete history while removing parent/child scheduling order.
    requests
        .sort_by_key(|request| request.header("thread-id").as_deref() != Some(parent_id.as_str()));
    assert_eq!(requests.len(), 10);
    let temporary_workspaces: Vec<_> = requests
        .iter()
        .map(|request| {
            request
                .message_input_texts("user")
                .into_iter()
                .rev()
                .find(|text| text.starts_with("<environment_context>"))
                .expect("environment context for each request")
                .contains("turn-only-workspace")
        })
        .collect();
    assert_eq!(
        temporary_workspaces,
        [
            false, false, false, false, false, false, false, true, false, true
        ]
    );
    let (snapshot, description) = if version == MultiAgentVersion::V3 {
        (
            "idle_eviction_v3_send_message",
            "A V3 worker finishes without sending an automatic result. After eviction an encrypted message wakes the same worker, which reports to the idle parent and stops.",
        )
    } else {
        (
            "idle_eviction_followup",
            "A parent with no configured environment delegates an API migration, queues a note while the worker is idle, and follows up after idle eviction. The worker temporarily attaches a workspace, then resumes with no environment, its earlier answer, and the unread note. Complete model streams are grouped as parent, then worker.",
        )
    };
    let history = context_snapshot::format_request_history_snapshot(
        description,
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    );
    // The shared formatter currently labels agent_message items without rendering their content.
    // Include the resumed worker's complete mailbox so the retained text and order are reviewable.
    let mut mailbox = responses::strip_metadata_from_json(
        responses::strip_response_item_ids_from_json(serde_json::Value::Array(
            requests
                .last()
                .expect("worker continuation")
                .inputs_of_type("agent_message"),
        )),
    );
    mailbox.sort_all_objects();
    let mailbox = serde_json::to_string_pretty(&mailbox)?;
    insta::assert_snapshot!(
        snapshot,
        format!("{history}\n\nResumed worker mailbox:\n{mailbox}")
    );
    test.thread_manager
        .shutdown_all_threads_bounded(Duration::from_secs(5))
        .await;
    Ok(())
}
