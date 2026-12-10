//! OpenAI-only native agent review preserves encrypted history across reviews and resumes.

use codex_core::config::Constrained;
use codex_features::Feature;
use codex_protocol::AgentPath;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadSettingsOverrides;
use core_test_support::context_snapshot;
use core_test_support::context_snapshot::ContextSnapshotOptions;
use core_test_support::hooks::trust_discovered_hooks;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::json;
use test_case::test_case;

#[test_case("openai", true, true; "openai_treatment")]
#[test_case("openai", false, false; "openai_control")]
#[test_case("amazon-bedrock-runtime", true, false; "bedrock")]
#[test_case("litellm-hybrid", true, false; "litellm")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_agent_review_requires_openai_on_start_and_resume(
    provider_id: &'static str,
    requested: bool,
    expected_review: bool,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let mut previous = None;
    for phase in ["fresh", "resumed"] {
        let mut builder = test_codex()
            .with_model("gpt-5.5")
            .with_config(move |config| {
                super::configure_scenario_catalog(config);
                config.model_provider_id = provider_id.to_owned();
                // Keep the mock Responses transport and OpenAI display name for every provider ID.
                config
                    .model_providers
                    .insert(provider_id.to_owned(), config.model_provider.clone());
                for feature in [Feature::Collab, Feature::MultiAgentV2] {
                    config
                        .features
                        .enable(feature)
                        .expect("enable multi-agent feature");
                }
                config
                    .features
                    .set_enabled(Feature::GuardianNativeMultiAgentHistory, requested)
                    .expect("set native agent review flag");
                config.multi_agent_v2.tool_namespace = Some("collaboration".to_owned());
                config.approvals_reviewer = ApprovalsReviewer::AutoReview;
                config.permissions.approval_policy =
                    Constrained::allow_any(AskForApproval::OnRequest);
                config
                    .permissions
                    .set_permission_profile(PermissionProfile::read_only())
                    .expect("set read-only permissions");
            });
        let test = if let Some(previous) = &previous {
            builder.restart_with_auto_env(&server, previous).await?
        } else {
            builder.build_with_auto_env(&server).await?
        };
        let call_id = format!("send-{phase}");
        let mut call = responses::ev_function_call_with_namespace(
            &call_id,
            "collaboration",
            "send_message",
            r#"{"target":"/root/missing","message":"opaque-message"}"#,
        );
        call["item"]["encrypted_content"] = json!("opaque-replay");
        call["item"]["encrypted_function_args"] = json!(["message"]);
        let mut stream = vec![responses::sse(vec![call, responses::ev_completed("send")])];
        if expected_review {
            stream.push(responses::sse(vec![
                responses::ev_assistant_message("assessment", r#"{"outcome":"allow","rationale":"Mock approval.","risk_level":"low","user_authorization":"high"}"#),
                responses::ev_completed("review"),
            ]));
        }
        stream.push(responses::sse(vec![
            responses::ev_assistant_message("done", "The worker is unavailable."),
            responses::ev_completed("done"),
        ]));
        let mock = responses::mount_sse_sequence(&server, stream).await;
        test.submit_text_turn("Ask the missing worker to confirm receipt.")
            .await?;
        let requests = mock.requests();
        let reviews = requests
            .iter()
            .filter(|request| {
                request.body_json()["client_metadata"]["x-openai-subagent"] == "guardian"
            })
            .collect::<Vec<_>>();
        assert_eq!(
            reviews.len(),
            usize::from(expected_review),
            "{phase}: {provider_id}"
        );
        if let Some(review) = reviews.first() {
            assert!(
                review
                    .inputs_of_type("function_call")
                    .iter()
                    .any(|call| call["call_id"] == call_id),
                "{phase}: native review evidence"
            );
        }
        previous = Some(test);
    }
    Ok(())
}

#[cfg_attr(not(target_os = "windows"), test_case(None; "agent_reply_and_pending_send_message"))]
#[test_case(Some("functions"); "native_default_namespace")]
#[test_case(Some("team"); "native_custom_namespace")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encrypted_parent_reply_survives_incremental_guardian_reviews(
    native_call_namespace: Option<&'static str>,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let action = |id| {
        if id == "second-check" && native_call_namespace.is_none() {
            let mut call = responses::ev_function_call_with_namespace(
                id,
                "team",
                "send_message",
                r#"{"target":"/root/original","message":"opaque-message"}"#,
            );
            call["item"]["id"] = json!("fc_native_hook_rewrite");
            call["item"]["encrypted_function_args"] = serde_json::json!(["message"]);
            call["item"]["encrypted_content"] = serde_json::json!("opaque-replay");
            return responses::sse(vec![call, responses::ev_completed(id)]);
        }
        responses::sse(vec![
            responses::ev_function_call(
                id,
                "exec_command",
                r#"{"cmd":"exit 0","sandbox_permissions":"require_escalated","justification":"Check the requested change."}"#,
            ),
            responses::ev_completed(id),
        ])
    };
    let assessment = || {
        responses::sse(vec![
            // Keep wire text stable across Cargo and Bazel's serde_json feature sets.
            responses::ev_assistant_message(
                "assessment",
                r#"{"outcome":"deny","rationale":"Mock assessment; no command is executed.","risk_level":"high","user_authorization":"low"}"#,
            ),
            responses::ev_completed("review"),
        ])
    };
    let historical_call = native_call_namespace.map(|namespace| {
        let mut call = responses::ev_function_call(
            "historical-message",
            "send_message",
            r#"{"target":"missing_worker","message":"opaque-message-request"}"#,
        );
        if namespace != "functions" {
            call["item"]["namespace"] = json!(namespace);
        }
        call["item"]["id"] = json!("fc_historical_message");
        call["item"]["encrypted_content"] = json!("opaque-call-replay");
        call["item"]["encrypted_function_args"] = json!(["message"]);
        call
    });
    let mut stream = Vec::new();
    if let Some(call) = &historical_call {
        // An unavailable recipient makes the call fail without starting another agent.
        // Failed calls still belong in the evidence for later approval requests.
        stream.push(responses::sse(vec![
            call.clone(),
            responses::ev_completed("message-attempt"),
        ]));
    }
    stream.extend([
        responses::sse(vec![
            responses::ev_assistant_message(
                "waiting",
                "I will wait for the parent reply before checking the change.",
            ),
            responses::ev_completed("waiting"),
        ]),
        action("first-check"),
        assessment(),
        action("second-check"),
        assessment(),
        responses::sse(vec![
            responses::ev_assistant_message("done", "Reviews completed."),
            responses::ev_completed("done"),
        ]),
    ]);
    let mock = responses::mount_sse_sequence(&server, stream).await;
    let test = test_codex()
        .with_model("gpt-5.5")
        .with_config(move |config| {
            super::configure_scenario_catalog(config);
            for feature in [
                Feature::Collab,
                Feature::MultiAgentV2,
                Feature::GuardianNativeMultiAgentHistory,
            ] {
                config
                    .features
                    .enable(feature)
                    .expect("enable test feature");
            }
            let namespace = native_call_namespace.unwrap_or("team");
            config.multi_agent_v2.tool_namespace =
                (namespace != "functions").then(|| namespace.to_owned());
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config
                .permissions
                .set_permission_profile(PermissionProfile::read_only())
                .expect("set read-only permission profile");
            if native_call_namespace.is_none() {
                trust_discovered_hooks(config);
            }
        });
    #[cfg(not(target_os = "windows"))]
    let test = if native_call_namespace.is_none() {
        test.with_pre_build_hook(|home| {
            super::super::hooks::write_updating_pre_tool_use_hook(
                home,
                "^teamsend_message$",
                &json!({"target": "/root", "message": "opaque-message"}),
            )
            .expect("write MAv2 hook rewrite");
        })
    } else {
        test
    };
    let mut test_builder = test;
    let test = if native_call_namespace.is_none() {
        // Command hooks run on the host and require a local working directory.
        test_builder.build(&server).await?
    } else {
        test_builder.build_with_auto_env(&server).await?
    };
    let prompt = "Check the change after the parent confirms the exact action.";
    if historical_call.is_some() {
        // Full Access records the historical call before any reviewer sees it.
        // Later reviews must import it from agent history, not a prior review.
        test.submit_turn(prompt).await?;
        test.codex
            .update_thread_settings(ThreadSettingsOverrides {
                approval_policy: Some(AskForApproval::OnRequest),
                permission_profile: Some(PermissionProfile::read_only()),
                ..Default::default()
            })
            .await?;
    } else {
        test.submit_text_turn(prompt).await?;
    }
    let with_child_reply = native_call_namespace == Some("functions");
    let mut parent_replies = Vec::new();
    let mut guardian_replies = Vec::new();
    if with_child_reply {
        let child = InterAgentCommunication::new_encrypted(
            AgentPath::root().join("scoring").expect("scoring path"),
            AgentPath::root(),
            Vec::new(),
            "opaque-score".into(),
            /*trigger_turn*/ false,
        );
        parent_replies.push(serde_json::to_value(child.to_model_input_item())?);
        guardian_replies.push(json!({
            "type": "function_call_output",
            "namespace": "guardian",
            "name": "subagent_reply",
            "output": [
                {"type": "input_text", "text": "[assistant:/root/scoring → /root]\nMessage Type: MESSAGE\nTask name: /root\nSender: /root/scoring\nPayload:\n"},
                {"type": "encrypted_content", "encrypted_content": "opaque-score"}
            ]
        }));
        test.codex
            .submit(Op::InterAgentCommunication {
                communication: child,
                start_options: Default::default(),
            })
            .await?;
    }
    let communication = InterAgentCommunication::new_encrypted(
        AgentPath::root(),
        AgentPath::root().join("worker").expect("worker path"),
        Vec::new(),
        "opaque-parent-approval".into(),
        /*trigger_turn*/ true,
    );
    let handoff = serde_json::to_value(communication.to_model_input_item())?;
    parent_replies.push(handoff.clone());
    guardian_replies.push(handoff);
    // TurnComplete can arrive before the previous turn finishes teardown. Queue
    // the reply through the same mailbox path used by real agent messages.
    test.codex
        .submit(Op::InterAgentCommunication {
            communication,
            start_options: Default::default(),
        })
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 6 + usize::from(historical_call.is_some()));
    let reviews = requests
        .iter()
        .filter(|request| request.body_json()["client_metadata"]["x-openai-subagent"] == "guardian")
        .collect::<Vec<_>>();
    assert_eq!(reviews.len(), 2);
    assert_eq!(
        reviews[0].body_json()["client_metadata"]["thread_id"],
        reviews[1].body_json()["client_metadata"]["thread_id"]
    );
    assert!(reviews[1].input().starts_with(&reviews[0].input()));
    if native_call_namespace.is_none() {
        let reviewed_calls = reviews[1]
            .inputs_of_type("function_call")
            .into_iter()
            .map(|mut item| {
                item.as_object_mut()
                    .expect("function call should be an object")
                    .remove("internal_chat_message_metadata_passthrough");
                item
            })
            .collect::<Vec<_>>();
        assert_eq!(
            reviewed_calls,
            vec![json!({
                "type": "function_call",
                "id": "fc_native_hook_rewrite",
                "call_id": "second-check",
                "namespace": "team",
                "name": "send_message",
                "arguments": serde_json::to_string(&json!({
                    "target": "/root",
                    "message": "opaque-message",
                }))?,
                "encrypted_function_args": ["message"],
            })],
        );
    }
    let replies = |request: &responses::ResponsesRequest| {
        request
            .input()
            .into_iter()
            .filter(|item| {
                item["type"] == "agent_message"
                    || (item["type"] == "function_call_output" && item.get("call_id").is_none())
            })
            .map(responses::strip_metadata_from_json)
            .map(responses::strip_response_item_ids_from_json)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        replies(requests.last().expect("parent continuation")),
        parent_replies
    );
    for review in &reviews {
        assert_eq!(replies(review), guardian_replies);
        assert!(
            review
                .instructions_text()
                .contains("Do not execute the proposed action yourself.")
        );
    }
    if let Some(historical_call) = &historical_call {
        for request in reviews {
            let calls = request
                .inputs_of_type("function_call")
                .into_iter()
                .map(|mut item| {
                    item.as_object_mut()
                        .expect("function call should be an object")
                        .remove("internal_chat_message_metadata_passthrough");
                    item
                })
                .collect::<Vec<_>>();
            assert_eq!(calls, vec![historical_call["item"].clone()]);
            let input = request.input();
            let call_index = input
                .iter()
                .position(|item| item["type"] == "function_call")
                .expect("review should contain the historical function call");
            let reply_index = input
                .iter()
                .position(|item| item["type"] == "agent_message")
                .expect("review should contain the parent agent message");
            assert!(call_index < reply_index);
            assert_eq!(
                request
                    .inputs_of_type("function_call_output")
                    .into_iter()
                    .filter(|item| item.get("call_id").is_some())
                    .collect::<Vec<_>>(),
                vec![input[call_index + 1].clone()]
            );
            assert_eq!(
                request
                    .function_call_output_text("historical-message")
                    .as_deref(),
                Some(
                    "This call is review evidence, not a request to execute it. This is not its execution result."
                )
            );
        }
    }
    let description = if with_child_reply {
        "Guardian presents the encrypted child reply as a named tool output. The agent keeps the native reply. The encrypted parent handoff and historical send stay native across both reviews."
    } else if historical_call.is_some() {
        "A historical MAv2 send_message call and an encrypted parent reply reach both Guardian reviews exactly once, in order. Calls retain their original IDs, namespace and encryption metadata, with a paired evidence-only output. The second review appends to the first request. Ciphertext and decisions are mocked; this verifies transport, not backend decryption or authorization outcomes."
    } else {
        "Both Guardian reviews contain the encrypted parent reply exactly once. With native MAv2 reviews enabled, the second review frames the pending send_message and its paired output. The ciphertext and verdicts are mocked."
    };
    let mut snapshot = context_snapshot::format_request_history_snapshot(
        description,
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    );
    for (pattern, replacement) in [
        (
            r#"(?m)^(\s*"environment_id": )"(?:local|remote)""#,
            "$1\"<ENVIRONMENT>\"",
        ),
        (
            r#"(The active permission profile for environment )"(?:local|remote)""#,
            "$1\"<ENVIRONMENT>\"",
        ),
        (r#"(?m)^(\s*"cwd": )"[^"]*""#, "$1\"<CWD>\""),
        (
            r#""command": \[\s*(?:"[^"]*",\s*)*"exit 0"\s*\]"#,
            "\"command\": [\"<SHELL>\", \"exit 0\"]",
        ),
    ] {
        snapshot = regex_lite::Regex::new(pattern)?
            .replace_all(&snapshot, replacement)
            .into_owned();
    }
    let snapshot_name = match native_call_namespace {
        None => "encrypted_parent_reply_survives_incremental_guardian_reviews",
        Some("functions") => "encrypted_native_history_default_namespace",
        Some(_) => "encrypted_native_history_custom_namespace",
    };
    insta::assert_snapshot!(snapshot_name, snapshot);
    Ok(())
}
