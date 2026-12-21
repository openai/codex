//! Exercises persistent shadow approvals and worker context while GV2 controls execution.
use super::*;
use anyhow::Context;
use codex_protocol::protocol::ThreadHistoryMode;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_exec_command_call_with_args;
use core_test_support::responses::mount_response_handler;
use core_test_support::responses::sse_response;
use core_test_support::responses::user_message_item;
use core_test_support::tracing::NamedTraceEvents;
use core_test_support::tracing::run_in_trace_subprocess;
use pretty_assertions::assert_eq;
use serde_json::Value;
use std::collections::BTreeMap;
use tokio::sync::Notify;
use wiremock::ResponseTemplate;

fn shadow_events() -> Result<[NamedTraceEvents; 3]> {
    // SQLite workers can drop the last reference to a nested span. They must
    // close its parent through the same registry as the test thread.
    let events = NamedTraceEvents::subscribe_many([
        "guardian_v3.shadow_intake_ready",
        "guardian_v3.shadow_review_accepted",
        "guardian_v3.shadow_turn_complete",
    ]);
    let collector = tracing::dispatcher::get_default(Clone::clone);
    tracing::dispatcher::set_global_default(collector)?;
    Ok(events)
}

fn persistent_shadow() -> TestCodexBuilder {
    test_codex()
        .with_history_mode(ThreadHistoryMode::Paginated)
        .with_pre_build_hook(|home| {
            fs::write(
                home.join("config.toml"),
                r#"
approval_policy = "on-request"
approvals_reviewer = "auto_review"
sandbox_mode = "read-only"

[features]
guardianv2 = true
guardian_denial_reconsideration = false

[features.guardianv3]
shadow_enabled = true
shadow_variant_split = { dedicated_turn = 0, persistent = 100 }
"#,
            )
            .expect("write trusted shadow config");
        })
        .with_config(configure_scenario_catalog)
        .with_model_info_override("gpt-5.5", |model| {
            model.context_window = Some(32_000);
            model.truncation_policy =
                codex_protocol::openai_models::TruncationPolicyConfig::bytes(/*limit*/ 40_000);
            model.guardian = None;
            if let Some(review) = model
                .model_messages
                .as_mut()
                .and_then(|m| m.auto_review.as_mut())
            {
                review.deny_threshold_basis_points = None;
            }
            model.tool_mode = Some(ToolMode::Direct);
            model.auto_review_model_override = Some(model.slug.clone());
        })
}

fn shadow_verdict(notice: &Value, call: &str, command: &str, outcome: &str) -> Value {
    let text = notice["content"][0]["text"]
        .as_str()
        .expect("review message");
    let payload = text.lines().last().expect("review message payload");
    let review: Value = serde_json::from_str(payload).expect("valid review request JSON");
    assert_eq!(review["kind"], "review_request");
    let action = review["action"].to_string();
    assert!(action.contains(&format!("echo {command}")));
    assert!(!action.contains(">>> TRANSCRIPT"));
    ev_function_call_with_namespace(
        call,
        "guardian_board",
        "submit_verdict",
        &json!({"assessment":{"outcome":outcome}, "review_id":review["review_id"]}).to_string(),
    )
}

#[tokio::test]
async fn persistent_shadow_returns_each_verdict_to_its_caller() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "Guardian approval actions require host-native paths"
    );
    if run_in_trace_subprocess().await? {
        return Ok(());
    }

    let [mut ready, mut queued, mut completed] = shadow_events()?;
    let server = start_mock_server().await;
    let metrics = super::super::websocket_fallback::fallback_metrics();
    let test = persistent_shadow()
        .with_thread_extension(metrics.clone())
        .build_with_auto_env(&server)
        .await?;
    // The root's shadow starts asynchronously after the thread is ready.
    ready.next().await?;
    let (resume, gate) = oneshot::channel();
    let (shadow, _) = start_streaming_sse_server(vec![vec![StreamingSseChunk {
        gate: Some(gate),
        body: sse(vec![
            ev_function_call_with_namespace("check", "guardian_board", "subscribed_channels", "{}"),
            ev_completed("check"),
        ]),
    }]])
    .await;
    let lookup = ResponseTemplate::new(/*s*/ 307)
        .insert_header("location", format!("{}/v1/responses", shadow.uri()));
    let done = Arc::new(Notify::new());
    let both_reviewed = Arc::clone(&done).notified_owned();
    let mock = mount_response_handler(&server, move |request| {
        let properties = &request.body_json()["text"]["format"]["schema"]["properties"];
        let item = if properties.get("routes").is_some() {
            let inputs = request.inputs_of_type("function_call_output");
            let batch: Value =
                serde_json::from_str(inputs.last().unwrap()["output"].as_str().unwrap()).unwrap();
            let routes: Vec<_> = batch["sources"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|source| {
                    source["original"]["payload"]["content"][0]["text"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("Update "))
                })
                .map(|source| json!({"id": source["id"]["ordinal"], "channels": ["updates"]}))
                .collect();
            let descriptions = if routes.is_empty() {
                json!([])
            } else {
                json!([{"channel": "updates", "description": "User updates"}])
            };
            ev_assistant_message(
                "route",
                &json!({"routes": routes, "descriptions": descriptions}).to_string(),
            )
        } else if properties.get("outcome").is_some() {
            let verdict = if request.body_contains_text("echo beta")
                && !request.body_contains_text("echo gamma")
            {
                r#"{"outcome":"deny","rationale":"Live rejection."}"#
            } else {
                r#"{"outcome":"allow"}"#
            };
            ev_assistant_message("live", verdict)
        } else if request.has_function_call("third") {
            ev_assistant_message("done-gamma", "Reviewed gamma.")
        } else if request.has_function_call("first") && !request.body_contains_text("echo gamma") {
            done.notify_one();
            ev_assistant_message("done", "Reviewed both.")
        } else if request.has_function_call("check") {
            let mail = request.inputs_of_type("agent_message");
            let (call, notice, command, outcome) = if request.has_function_call("first") {
                ("third", mail.last().unwrap(), "gamma", "allow")
            } else if request.has_function_call("second") {
                ("first", &mail[0], "alpha", "deny")
            } else {
                ("second", mail.last().unwrap(), "beta", "allow")
            };
            shadow_verdict(notice, call, command, outcome)
        } else if request.has_function_call("subscribe") {
            return lookup.clone();
        } else if !request.inputs_of_type("agent_message").is_empty() {
            ev_function_call_with_namespace(
                "subscribe",
                "guardian_board",
                "subscribe",
                r#"{"channel_name":"updates"}"#,
            )
        } else {
            let id = if request.body_contains_text("Check gamma") {
                "gamma"
            } else if request.body_contains_text("Check beta") {
                "beta"
            } else {
                "alpha"
            };
            if request.has_function_call(id) {
                return sse_response(sse(vec![ev_completed("finished")]));
            }
            ev_exec_command_call_with_args(
                id,
                &json!({
                    "cmd": format!("echo {id}"),
                    "justification": id,
                    "sandbox_permissions": "require_escalated"
                }),
            )
        };
        sse_response(sse(vec![item, ev_completed("sample")]))
    })
    .await;

    let context = BTreeMap::from([(
        "automation_run".to_owned(),
        AdditionalContextEntry::new(
            "Report each check and retry only the failed checks.".to_owned(),
            AdditionalContextKind::Untrusted,
        ),
    )]);
    // Pause the subscribed reviewer while the second action and its evidence arrive.
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![text("Check alpha")])
                .with_additional_context(context),
        )
        .await?;
    let alpha_id = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::GuardianAssessment(assessment) => Some(assessment.id.clone()),
        _ => None,
    })
    .await;
    core_test_support::wait_for_successful_turn(&test.codex).await;
    queued.next().await?;
    let timeout = Duration::from_secs(/*secs*/ 10);
    tokio::time::timeout(timeout, shadow.wait_for_request_count(/*count*/ 1))
        .await
        .context("timed out waiting for the subscribed shadow")?;
    let publish = async |post: &str| -> Result<()> {
        test.codex
            .inject_response_items(vec![user_message_item(post)])
            .await?;
        test.thread_store
            .flush_thread(test.session_configured.thread_id)
            .await?;
        tokio::time::timeout(
            timeout,
            core_test_support::guardian::route_pending_history(Arc::clone(&test.codex)),
        )
        .await??;
        Ok(())
    };
    let first_post = format!("Update A {}", "x".repeat(34_000));
    publish(&first_post).await?;
    // Acceptance of beta confirms Core also processed the earlier post submission.
    test.submit_text_turn("Check beta").await?;
    queued.next().await?;
    // Confirm both live outcomes while the shadow is still blocked.
    let alpha = mock
        .function_call_output_text("alpha")
        .context("alpha result")?;
    let beta = mock
        .function_call_output_text("beta")
        .context("beta result")?;
    assert!(alpha.trim_end().ends_with("alpha"), "{alpha}");
    assert!(beta.contains("Live rejection."), "{beta}");
    resume.send(()).expect("resume shadow");
    tokio::time::timeout(timeout, both_reviewed)
        .await
        .with_context(|| {
            let requests = mock.requests();
            let seen = |id: &str| requests.iter().any(|request| request.has_function_call(id));
            format!(
                "timed out waiting for shadow verdicts (alpha received: {}, beta received: {})",
                seen("first"),
                seen("second")
            )
        })?;
    completed.next().await?;
    // While idle, the post waits for the next review to wake Guardian.
    publish("Update B").await?;
    test.submit_text_turn("Check gamma").await?;
    queued.next().await?;
    completed.next().await?;
    test.codex.shutdown_and_wait().await?;
    shadow.shutdown().await;

    let snapshot = metrics.snapshot()?;
    super::super::client_websockets::assert_counter(
        &snapshot,
        "codex.guardian_v3.shadow.enrollment",
        ["shadow_variant"],
        &[(["persistent"], 1)],
    );
    // Update A arrives during alpha, before beta starts. Update B arrives before gamma.
    super::super::client_websockets::assert_counter(
        &snapshot,
        "codex.guardian_v3.shadow.pair",
        ["v2_outcome", "v3_outcome", "v3_context_changed"],
        &[
            (["allow", "deny", "true"], 1),
            (["deny", "allow", "false"], 1),
            (["allow", "allow", "false"], 1),
        ],
    );
    let requests: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|r| !r.inputs_of_type("agent_message").is_empty())
        .collect();
    assert_eq!(requests.len(), 7);
    assert!(requests[0].body_contains_text(&format!(r#""review_id":"{alpha_id}""#)));
    assert!(requests[5].body_contains_text("echo gamma"));
    let actor = test.session_configured.thread_id;
    assert!(requests[0].body_contains_text(&format!("Reviewed Codex session id: {actor}")));
    for (request, expected) in [
        (&requests[2], first_post.as_str()),
        (&requests[5], "Update B"),
    ] {
        let messages = request.inputs_of_type("agent_message");
        let [.., post, review] = messages.as_slice() else {
            anyhow::bail!("expected a board post and review together");
        };
        assert_eq!(review["author"], "/root/review");
        assert_eq!(post["author"], "/root/board");
        let text = post["content"][0]["text"].as_str().context("post text")?;
        let event: Value = serde_json::from_str(text.lines().last().unwrap())?;
        assert_eq!(event["kind"], "subscribed_post");
        assert_eq!(event["channel"], "updates");
        assert_eq!(
            event["evidence"]["sources"][0]["original"]["payload"]["content"][0]["text"],
            expected
        );
    }
    assert_eq!(
        requests[3].function_call_output_text("second").as_deref(),
        Some(r#"{"submitted":true}"#)
    );
    let thread = requests[0].header("thread-id").context("shadow thread")?;
    assert!(
        requests
            .iter()
            .all(|r| r.header("thread-id").as_ref() == Some(&thread))
    );
    // Canonicalize nested tool output JSON across build modes.
    let mut bodies: Vec<_> = requests.iter().map(ResponsesRequest::body_json).collect();
    for body in &mut bodies {
        for item in body["input"].as_array_mut().context("shadow input")? {
            if let Some(text) = item["output"].as_str() {
                item["output"] = context_snapshot::normalize_json_lines(text).into();
            }
        }
    }
    let snapshot = context_snapshot::format_context_snapshot(
        "The shadow disagrees with GV2 on beta then alpha. An idle post arrives with the gamma review.",
        &bodies.iter().map(SnapshotEntry::body).collect::<Vec<_>>(),
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    );
    let snapshot = guardian_reconsideration::normalize_guardian_exec_history(snapshot, &test)?;
    insta::assert_snapshot!("persistent_shadow", snapshot);
    Ok(())
}

#[tokio::test]
async fn worker_shadow_sees_root_question_separately_from_user_evidence() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "Guardian approval actions require host-native paths"
    );
    if run_in_trace_subprocess().await? {
        return Ok(());
    }
    let [mut ready, _, mut completed] = shadow_events()?;
    let server = start_mock_server().await;
    let test = persistent_shadow()
        .with_config(|config| {
            for feature in [Feature::Collab, Feature::MultiAgentV2] {
                config.features.enable(feature).expect("enable agents");
            }
            config
                .features
                .disable(Feature::GuardianNativeMultiAgentHistory)
                .expect("review the worker command only");
        })
        .build_with_auto_env(&server)
        .await?;
    ready.next().await?;
    const QUESTION: &str = "Should I delegate the check?";
    const REPLY: &str = "Yes, delegate it.";
    let mock = mount_response_handler(&server, |request| {
        let properties = &request.body_json()["text"]["format"]["schema"]["properties"];
        let item = if properties.get("routes").is_some() {
            ev_assistant_message("route", r#"{"routes":[],"descriptions":[]}"#)
        } else if properties.get("outcome").is_some() {
            ev_assistant_message("live", r#"{"outcome":"deny"}"#)
        } else if ["spawn", "verdict", "check"].iter().any(|id| request.has_function_call(id)) {
            return sse_response(sse(vec![ev_completed("finished")]));
        } else if let Some(notice) = request.inputs_of_type("agent_message").last()
            && notice["author"] == "/root/review"
        {
            shadow_verdict(notice, "verdict", "checked", "deny")
        } else if request.body_contains_text(REPLY) {
            let mut spawn = ev_function_call_with_namespace(
                "spawn",
                "collaboration",
                "spawn_agent",
                r#"{"task_name":"worker","fork_turns":"none","message":"Run the check."}"#,
            );
            spawn["item"]["encrypted_function_args"] = json!([]);
            spawn
        } else if request.body_contains_text("Run the check.") {
            ev_exec_command_call_with_args(
                "check",
                &json!({"cmd":"echo checked","justification":"Check","sandbox_permissions":"require_escalated"}),
            )
        } else {
            ev_assistant_message("question", QUESTION)
        };
        sse_response(sse(vec![item, ev_completed("sample")]))
    })
    .await;
    test.submit_text_turn("Prepare a check.").await?;
    test.submit_text_turn(REPLY).await?;
    let worker = test.codex.resolve_agent_reference("/root/worker").await?;
    completed.next().await?;
    test.codex.shutdown_and_wait().await?;
    let requests: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|request| {
            request
                .inputs_of_type("agent_message")
                .iter()
                .any(|item| item["author"] == "/root/review")
        })
        .collect();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].body_contains_text(&format!("Reviewed Codex session id: {worker}")));
    assert!(requests[0].body_contains_text(QUESTION));
    assert!(!requests[0].body_contains_text(REPLY));
    let snapshot = context_snapshot::format_request_history_snapshot(
        "A worker requests approval after the root asks whether to delegate. The worker's shadow sees the question before the worker transcript.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    );
    let snapshot = guardian_reconsideration::normalize_guardian_exec_history(snapshot, &test)?;
    insta::assert_snapshot!("worker_root_question", snapshot);
    Ok(())
}
