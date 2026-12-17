//! Exercise MCP approval and handoff against a host store that outlives Core.

use super::*;
use codex_core::ForkSnapshot;
use codex_core::McpToolApprovalKey;
use codex_core::McpToolApprovalStore;
use codex_protocol::ThreadId;
use codex_protocol::mcp_approval_meta::CONVERSATION_GRANT_KEY;
use codex_protocol::openai_models::GuardianModelPolicy;
use codex_protocol::openai_models::GuardianReviewMode;
use core_test_support::AnswerPrompt;
use core_test_support::hooks::trust_discovered_hooks;
use core_test_support::wait_for_successful_turn;
use futures::future::BoxFuture;
use pretty_assertions::assert_eq;
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use test_case::test_case;
use wiremock::MockServer;

/// Each instance represents storage for one authenticated workspace member.
#[derive(Default)]
struct HostApprovals {
    grants: Mutex<HashSet<(ThreadId, McpToolApprovalKey)>>,
    fail_next_save: AtomicBool,
}

impl HostApprovals {
    fn attach(self: &Arc<Self>, test: &TestCodex) {
        let store: Arc<dyn McpToolApprovalStore> = self.clone();
        test.codex.thread_extension_data().insert(store);
    }
}

impl McpToolApprovalStore for HostApprovals {
    fn contains(&self, thread_id: ThreadId, key: &McpToolApprovalKey) -> bool {
        let grants = self.grants.lock().unwrap();
        grants.contains(&(thread_id, key.clone()))
    }

    fn save<'a>(
        &'a self,
        thread_id: ThreadId,
        key: &'a McpToolApprovalKey,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.fail_next_save.swap(false, Ordering::SeqCst) {
                anyhow::bail!("injected host write failure");
            }
            self.grants.lock().unwrap().insert((thread_id, key.clone()));
            Ok(())
        })
    }
}

async fn calendar_thread(server: &MockServer) -> Result<(TestCodex, String, Arc<HostApprovals>)> {
    let apps = AppsTestServer::mount(server).await?;
    mount_calendar_write_tool(server, Arc::new(Mutex::new(true))).await;
    let test = calendar_approval_builder(&apps.chatgpt_base_url)
        .build_with_auto_env(server)
        .await?;
    let host = Arc::new(HostApprovals::default());
    host.attach(&test);
    Ok((test, apps.chatgpt_base_url, host))
}

async fn approved_calendar_thread(
    server: &MockServer,
) -> Result<(TestCodex, String, Arc<HostApprovals>)> {
    let (test, url, host) = calendar_thread(server).await?;
    create_calendar_event(&test, /*expected_prompt*/ true).await?;
    recorded_apps_tool_call_by_call_id(server, "original").await;
    assert_eq!(host.grants.lock().unwrap().len(), 1);
    Ok((test, url, host))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_without_a_link_keeps_only_its_warm_approval() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let apps = AppsTestServer::mount(&server).await?;
    mount_calendar_write_tool(&server, Arc::new(Mutex::new(false))).await;
    mount_sse_sequence(
        &server,
        ["first", "warm", "cold"]
            .into_iter()
            .flat_map(|id| calendar_responses(id, /*link_id*/ None))
            .collect(),
    )
    .await;
    let host = Arc::new(HostApprovals::default());
    let initial = calendar_approval_builder(&apps.chatgpt_base_url)
        .build_with_auto_env(&server)
        .await?;
    host.attach(&initial);
    create_calendar_event(&initial, /*expected_prompt*/ true).await?;
    create_calendar_event(&initial, /*expected_prompt*/ false).await?;
    let resumed = calendar_approval_builder(&apps.chatgpt_base_url)
        .restart_with_auto_env(&server, &initial)
        .await?;
    host.attach(&resumed);
    create_calendar_event(&resumed, /*expected_prompt*/ true).await?;
    assert!(host.grants.lock().unwrap().is_empty());
    assert_eq!(recorded_apps_tool_calls(&server).await.len(), 3);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_user_input_approvals_are_not_saved_by_the_host() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let apps = AppsTestServer::mount(&server).await?;
    mount_calendar_write_tool(&server, Arc::new(Mutex::new(true))).await;
    mount_sse_sequence(&server, calendar_responses("legacy", Some("link_a")).into()).await;
    let test = calendar_approval_builder(&apps.chatgpt_base_url)
        .with_config(|config| {
            config
                .features
                .disable(Feature::ToolCallMcpElicitation)
                .expect("disable MCP elicitation");
        })
        .build_with_auto_env(&server)
        .await?;
    let host = Arc::new(HostApprovals::default());
    host.attach(&test);
    submit_user_turn(
        &test,
        "Use [$calendar](app://calendar) to create a calendar event.",
        AskForApproval::OnRequest,
        PermissionProfile::Disabled,
        /*collaboration_mode*/ None,
    )
    .await?;
    let request = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::RequestUserInput(request) => Some(request.clone()),
        _ => None,
    })
    .await;
    test.codex
        .answer_question(
            &request,
            RequestUserInputResponse {
                answers: HashMap::from([(
                    request.questions[0].id.clone(),
                    RequestUserInputAnswer {
                        answers: vec!["Allow for this session".to_string()],
                    },
                )]),
            },
        )
        .await?;
    wait_for_successful_turn(&test.codex).await;
    assert!(host.grants.lock().unwrap().is_empty());
    assert_eq!(recorded_apps_tool_calls(&server).await.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_approval_choices_never_save_a_conversation_grant() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let choices = [
        ("once", ElicitationAction::Accept, None),
        ("decline", ElicitationAction::Decline, Some("session")),
        ("cancel", ElicitationAction::Cancel, Some("session")),
        ("always", ElicitationAction::Accept, Some("always")),
    ];
    mount_sse_sequence(
        &server,
        choices
            .into_iter()
            .flat_map(|(id, _, _)| calendar_responses(id, Some("link_a")))
            .collect(),
    )
    .await;
    let (test, _, host) = calendar_thread(&server).await?;
    for (id, decision, persist) in choices {
        let prompt = start_calendar_event(&test).await?.expect("fresh approval");
        assert!(matches!(
            &prompt.request,
            ElicitationRequest::Form { meta: Some(meta), .. }
                if meta.get(CONVERSATION_GRANT_KEY).and_then(serde_json::Value::as_bool) == Some(true)
        ));
        resolve_calendar_approval(&test, prompt, decision, persist).await?;
        assert!(host.grants.lock().unwrap().is_empty(), "{id}");
    }
    assert_eq!(recorded_apps_tool_calls(&server).await.len(), 2);
    recorded_apps_tool_call_by_call_id(&server, "once").await;
    recorded_apps_tool_call_by_call_id(&server, "always").await;
    let config = std::fs::read_to_string(test.home.path().join("config.toml"))?;
    let config: toml::Value = toml::from_str(&config)?;
    assert_eq!(
        config["apps"]["calendar"]["tools"]["calendar_create_event"]["approval_mode"].as_str(),
        Some("approve")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changing_approvers_during_a_prompt_blocks_the_write() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let replies = Vec::from(calendar_responses("changed", Some("link_a")));
    let responses = mount_sse_sequence(&server, replies).await;
    let (test, _, original) = calendar_thread(&server).await?;
    let prompt = start_calendar_event(&test).await?.expect("approval prompt");
    let replacement = Arc::new(HostApprovals::default());
    replacement.attach(&test);
    resolve_calendar_approval(&test, prompt, ElicitationAction::Accept, Some("session")).await?;
    assert!(original.grants.lock().unwrap().is_empty());
    assert!(replacement.grants.lock().unwrap().is_empty());
    assert!(recorded_apps_tool_calls(&server).await.is_empty());
    let output = responses.requests()[1].function_call_output("changed");
    assert!(output.to_string().contains("approval scope changed"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_approvals_survive_resume_and_compaction_without_following_forks() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let calls = [
        ("original", "link_a"),
        ("resumed", "link_a"),
        ("other-link", "link_b"),
        ("after-compact-a", "link_a"),
        ("after-compact-b", "link_b"),
        ("fork", "link_a"),
    ];
    mount_sse_sequence(
        &server,
        calls
            .into_iter()
            .flat_map(|(id, link)| calendar_responses(id, Some(link)))
            .collect(),
    )
    .await;
    let (initial, url, host) = approved_calendar_thread(&server).await?;
    let resumed = calendar_approval_builder(&url)
        .with_config(|config| {
            // Compact without sending a summarization request.
            config.features.enable(Feature::TokenBudget).unwrap();
        })
        .restart_with_auto_env(&server, &initial)
        .await?;
    host.attach(&resumed);
    create_calendar_event(&resumed, /*expected_prompt*/ false).await?;
    resumed.codex.submit(Op::Compact).await?;
    wait_for_successful_turn(&resumed.codex).await;
    create_calendar_event(&resumed, /*expected_prompt*/ true).await?;

    let mut restored = calendar_approval_builder(&url)
        .restart_with_auto_env(&server, &resumed)
        .await?;
    host.attach(&restored);
    create_calendar_event(&restored, /*expected_prompt*/ false).await?;
    create_calendar_event(&restored, /*expected_prompt*/ false).await?;
    restored.codex.flush_rollout().await?;
    let fork = restored
        .thread_manager
        .fork_legacy_thread(
            ForkSnapshot::Interrupted,
            restored.start_thread_options().await,
            restored.codex.rollout_path().expect("persisted parent"),
        )
        .await?;
    restored.codex.shutdown_and_wait().await?;
    restored.codex = fork.thread;
    restored.session_configured = fork.session_configured;
    host.attach(&restored);
    create_calendar_event(&restored, /*expected_prompt*/ true).await?;
    for (id, _) in calls {
        recorded_apps_tool_call_by_call_id(&server, id).await;
    }
    Ok(())
}

#[test_case(Some("prompt"); "managed prompt")]
#[test_case(Some("writes"); "managed writes")]
#[test_case(None; "different workspace member")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changed_policy_or_member_requires_fresh_approval(mode: Option<&str>) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mut replies = Vec::from(calendar_responses("original", Some("link_a")));
    replies.extend(calendar_responses("resumed", Some("link_a")));
    mount_sse_sequence(&server, replies).await;
    let (initial, url, mut host) = approved_calendar_thread(&server).await?;
    let mut builder = calendar_approval_builder(&url);
    if let Some(mode) = mode {
        let managed = CloudConfigBundleFixture::loader_with_enterprise_requirement(format!(
            "[apps.calendar.tools.calendar_create_event]\napproval_mode = '{mode}'"
        ));
        builder = builder.with_cloud_config_bundle(managed);
    } else {
        host = Arc::new(HostApprovals::default());
    }
    let resumed = builder.restart_with_auto_env(&server, &initial).await?;
    host.attach(&resumed);
    create_calendar_event(&resumed, /*expected_prompt*/ true).await?;
    recorded_apps_tool_call_by_call_id(&server, "resumed").await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_review_human_fallback_remembers_session_approval_after_restart() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let apps = AppsTestServer::mount(&server).await?;
    mount_calendar_write_tool(&server, Arc::new(Mutex::new(true))).await;
    mount_sse_sequence(
        &server,
        ["once", "session", "resumed"]
            .into_iter()
            .flat_map(|id| calendar_responses(id, Some("link_a")))
            .collect(),
    )
    .await;
    let builder = || {
        calendar_approval_builder(&apps.chatgpt_base_url)
            .with_config(|config| {
                config.approvals_reviewer = ApprovalsReviewer::AutoReview;
                config.features.enable(Feature::GuardianV2).unwrap();
            })
            .with_model_info_override("gpt-5.5", |model| {
                model.guardian = Some(GuardianModelPolicy {
                    mcp: Some(GuardianReviewMode::Disabled),
                    ..Default::default()
                });
            })
    };
    let host = Arc::new(HostApprovals::default());
    let initial = builder().build_with_auto_env(&server).await?;
    host.attach(&initial);
    let prompt = start_calendar_event(&initial)
        .await?
        .expect("human fallback");
    assert!(matches!(
        &prompt.request,
        ElicitationRequest::Form { meta: Some(meta), .. }
            if meta.get(CONVERSATION_GRANT_KEY).and_then(serde_json::Value::as_bool) == Some(true)
    ));
    resolve_calendar_approval(
        &initial,
        prompt,
        ElicitationAction::Accept,
        /*persist*/ None,
    )
    .await?;
    assert!(host.grants.lock().unwrap().is_empty());
    create_calendar_event(&initial, /*expected_prompt*/ true).await?;
    assert_eq!(host.grants.lock().unwrap().len(), 1);

    let resumed = builder().restart_with_auto_env(&server, &initial).await?;
    host.attach(&resumed);
    create_calendar_event(&resumed, /*expected_prompt*/ false).await?;
    recorded_apps_tool_call_by_call_id(&server, "resumed").await;
    Ok(())
}

fn auto_review_calendar_link_a(config: &mut Config) {
    let policy = toml::from_str(
        r#"
[apps.calendar]
default_tools_approval_mode = "auto"
approvals_reviewer = "user"
[apps.calendar.links.link_a]
approvals_reviewer = "auto_review"
"#,
    )
    .unwrap();
    config.config_layer_stack = config
        .config_layer_stack
        .with_user_config(&config.codex_home.join("config.toml").abs(), policy)
        .unwrap();
}

#[test_case(false; "text")]
#[test_case(true; "audio_on_a_manual_turn")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_auto_review_still_reviews_a_host_approved_tool(with_audio: bool) -> Result<()> {
    use codex_core::context::AudioTranscriber;
    use codex_core::context::AudioTranscriptProvider;
    use codex_protocol::openai_models::InputModality;

    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mut replies = Vec::from(calendar_responses("original", Some("link_a")));
    let [call, done] = calendar_responses("reviewed", Some("link_a"));
    replies.extend([
        call,
        sse(vec![
            ev_assistant_message("guardian", r#"{"outcome":"deny"}"#),
            ev_completed("guardian-review"),
        ]),
        done,
    ]);
    let responses = mount_sse_sequence(&server, replies).await;
    let (initial, url, host) = approved_calendar_thread(&server).await?;
    let mut builder = calendar_approval_builder(&url);
    let speech = "Only schedule the event after I confirm.";
    if with_audio {
        builder = builder.with_model_info_override("gpt-5.5", |model| {
            model.input_modalities.push(InputModality::Audio);
        });
    }
    let resumed = builder
        .with_config(|config| {
            config.apps_mcp_product_sku = Some("tpp".to_string());
            auto_review_calendar_link_a(config);
        })
        .restart_with_auto_env(&server, &initial)
        .await?;
    host.attach(&resumed);
    if with_audio {
        assert_eq!(resumed.config.approvals_reviewer, ApprovalsReviewer::User);
        // Legacy resume does not replay host extensions. Install this one on
        // the resumed thread, just like the approval store above.
        let provider = AudioTranscriptProvider::with_transcriber(move |_| {
            let resolve: AudioTranscriber = Box::new(move |clips, slots| {
                assert_eq!(clips.len(), 1);
                slots[0] = Some(speech.into());
                Box::pin(std::future::ready(()))
            });
            Box::pin(std::future::ready(Some(resolve)))
        });
        resumed.codex.thread_extension_data().insert(provider);
        let audio_url =
            super::super::audio_truncation::pcm_wav_data_url(/*sample_count*/ 4_000);
        resumed.codex.inject_response_items(vec![serde_json::from_value(json!({
            "type":"message", "role":"user", "content":[{"type":"input_audio","audio_url":audio_url}]
        }))?]).await?;
    }
    create_calendar_event(&resumed, /*expected_prompt*/ false).await?;
    let requests = responses.requests();
    let review = requests
        .iter()
        .find(|request| {
            request.body_json()["client_metadata"]["x-openai-subagent"] == "guardian"
                && request.body_contains_text("calendar_create_event")
        })
        .expect("the link override must trigger Guardian on a manual turn");
    assert_eq!(review.body_contains_text(speech), with_audio);
    if with_audio {
        assert!(requests.iter().any(|request| {
            !request.message_input_audio_urls("user").is_empty()
                && !request.body_contains_text(speech)
        }));
    }
    assert_eq!(recorded_apps_tool_calls(&server).await.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_request_hook_can_deny_a_host_approved_tool_after_restart() -> Result<()> {
    skip_if_no_network!(Ok(()));
    core_test_support::skip_if_wine_exec!(Ok(()), "command hooks require a host-native executor");
    let server = start_mock_server().await;
    let mut replies = Vec::from(calendar_responses("original", Some("link_a")));
    replies.extend(calendar_responses("blocked", Some("link_a")));
    let responses = mount_sse_sequence(&server, replies).await;
    let (initial, url, host) = approved_calendar_thread(&server).await?;
    let resumed = calendar_approval_builder(&url)
        .with_pre_build_hook(|home| {
            let output = json!({"hookSpecificOutput": {
                "hookEventName": "PermissionRequest",
                "decision": {"behavior": "deny", "message": "Calendar writes blocked by hook"}
            }});
            let hooks = json!({"hooks": {"PermissionRequest": [{"hooks": [{
                "type": "command", "command": format!("echo '{output}'")
            }]}]}});
            std::fs::write(home.join("hooks.json"), hooks.to_string()).unwrap();
        })
        .with_config(trust_discovered_hooks)
        .restart_with_auto_env(&server, &initial)
        .await?;
    host.attach(&resumed);
    create_calendar_event(&resumed, /*expected_prompt*/ false).await?;
    let requests = responses.requests();
    let output = requests[3].function_call_output("blocked").to_string();
    assert!(output.contains("Calendar writes blocked by hook"));
    assert_eq!(recorded_apps_tool_calls(&server).await.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_host_save_blocks_handoff_and_requires_fresh_approval() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mut replies = Vec::from(calendar_responses("original", Some("link_a")));
    replies.extend(calendar_responses("failed", Some("link_b")));
    replies.extend(calendar_responses("retry", Some("link_b")));
    let responses = mount_sse_sequence(&server, replies).await;
    let (test, _, host) = approved_calendar_thread(&server).await?;
    host.fail_next_save.store(true, Ordering::SeqCst);
    create_calendar_event(&test, /*expected_prompt*/ true).await?;
    let requests = responses.requests();
    let output = requests[3].function_call_output("failed").to_string();
    assert!(output.contains("failed to save conversation MCP approval"));
    assert_eq!(recorded_apps_tool_calls(&server).await.len(), 1);
    create_calendar_event(&test, /*expected_prompt*/ true).await?;
    recorded_apps_tool_call_by_call_id(&server, "retry").await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_preapproval_prompts_and_routes_stale_always_to_the_host() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let apps = AppsTestServer::mount(&server).await?;
    mount_calendar_write_tool(&server, Arc::new(Mutex::new(true))).await;
    mount_sse_sequence(
        &server,
        ["restricted", "other_member"]
            .into_iter()
            .flat_map(|id| calendar_responses(id, Some("link_a")))
            .collect(),
    )
    .await;
    let test = calendar_approval_builder(&apps.chatgpt_base_url)
        .with_config(|config| {
            set_calendar_approval_mode(config, AppToolApproval::Approve);
            config.config_layer_stack = config
                .config_layer_stack
                .clone()
                .with_app_tool_preapproval_disabled(/*disabled*/ true);
        })
        .build_with_auto_env(&server)
        .await?;
    let host = Arc::new(HostApprovals::default());
    host.attach(&test);
    let path = test.home.path().join("config.toml");
    let read_config = || path.try_exists()?.then(|| std::fs::read(&path)).transpose();
    let before = read_config()?;
    let prompt = start_calendar_event(&test).await?.expect("approval prompt");
    let ElicitationRequest::Form {
        meta: Some(meta), ..
    } = &prompt.request
    else {
        panic!("expected approval metadata");
    };
    assert_eq!(
        meta.get(codex_protocol::mcp_approval_meta::PERSIST_KEY)
            .and_then(serde_json::Value::as_str),
        Some("session")
    );
    // A stale client can still submit a choice that the prompt no longer offers.
    resolve_calendar_approval(&test, prompt, ElicitationAction::Accept, Some("always")).await?;
    recorded_apps_tool_call_by_call_id(&server, "restricted").await;
    assert_eq!(read_config()?, before);
    assert_eq!(host.grants.lock().unwrap().len(), 1);

    // An approval for the first member must not be cached locally for the next one.
    Arc::new(HostApprovals::default()).attach(&test);
    create_calendar_event(&test, /*expected_prompt*/ true).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restricted_thread_blocks_all_direct_apps_calls_and_user_reviewed_model_writes()
-> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let apps = AppsTestServer::mount(&server).await?;
    mount_calendar_write_tool(&server, Arc::new(Mutex::new(true))).await;
    let responses = mount_sse_sequence(
        &server,
        ["first", "warm", "restricted"]
            .into_iter()
            // Select the human-reviewed account, even though the catalog advertises link_a.
            .flat_map(|id| calendar_responses(id, Some("link_b")))
            .collect(),
    )
    .await;
    let test = calendar_approval_builder(&apps.chatgpt_base_url)
        .with_config(auto_review_calendar_link_a)
        .build_with_auto_env(&server)
        .await?;
    create_calendar_event(&test, /*expected_prompt*/ true).await?;
    create_calendar_event(&test, /*expected_prompt*/ false).await?;
    assert_eq!(recorded_apps_tool_calls(&server).await.len(), 2);
    let direct = |link: &str| {
        test.codex.call_mcp_tool(
            "codex_apps",
            /*environment_id*/ None,
            "calendar_create_event",
            Some(json!({"link_id": link, "title": "Lunch", "starts_at": "2026-03-10T12:00:00Z"})),
            /*meta*/ None,
        )
    };
    // This account uses automatic review. An unmarked thread can call it directly.
    direct("link_a").await?;
    assert_eq!(recorded_apps_tool_calls(&server).await.len(), 3);

    test.codex
        .thread_extension_data()
        .insert(codex_core::DenyUserReviewedAppActions);

    for link in ["link_a", "link_b"] {
        assert_eq!(direct(link).await?.is_error, Some(true));
    }
    // The model still uses per-action policy, even with a remembered grant for link_b.
    create_calendar_event(&test, /*expected_prompt*/ false).await?;
    assert_eq!(recorded_apps_tool_calls(&server).await.len(), 3);
    let output = responses
        .last_request()
        .unwrap()
        .function_call_output("restricted");
    assert!(
        output["output"]
            .to_string()
            .contains("user-facing root agent")
    );
    Ok(())
}
