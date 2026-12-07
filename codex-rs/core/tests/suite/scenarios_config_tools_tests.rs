#![cfg(test)]

//! Exercise live settings through the nested Code Mode catalog and real confirmations.

use super::super::code_mode::custom_tool_output_last_non_empty_text;
use super::super::reasoning_effort_override::effort_update;
use super::super::step_settings::apply_turn_settings;
use super::*;
use codex_protocol::approvals::ElicitationAction;
use codex_protocol::approvals::ElicitationRequest;
use codex_protocol::approvals::ElicitationRequestEvent;
use core_test_support::responses::sse_completed;
use core_test_support::wait_for_successful_turn;
use pretty_assertions::assert_eq;

const ORIGINAL: &str = r#"approval_policy = "on-request"
model_reasoning_effort = "medium"
[features]
config_tools = true
step_model_switching = true
[agents]
max_concurrent_threads_per_session = 3
"#;

async fn settings_session() -> Result<(wiremock::MockServer, TestCodex)> {
    settings_session_with_config(ORIGINAL).await
}

async fn settings_session_with_config(config: &str) -> Result<(wiremock::MockServer, TestCodex)> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    fs::write(home.path().join("config.toml"), config)?;
    let test = test_codex()
        .with_home(home)
        .with_model("gpt-6-astra")
        .with_extensions(skills_extensions())
        .with_config(configure_scenario_catalog)
        .build_with_auto_env(&server)
        .await?;
    Ok((server, test))
}

async fn respond(
    test: &TestCodex,
    request: ElicitationRequestEvent,
    content: serde_json::Value,
) -> Result<()> {
    test.codex
        .submit(Op::ResolveElicitation {
            server_name: request.server_name,
            request_id: request.id,
            decision: ElicitationAction::Accept,
            content: Some(content),
            meta: None,
        })
        .await?;
    Ok(())
}

async fn confirmation(test: &TestCodex) -> ElicitationRequestEvent {
    wait_for_event_match(&test.codex, |event| match event {
        EventMsg::ElicitationRequest(request) => Some(request.clone()),
        _ => None,
    })
    .await
}

#[test_case::test_case("", false; "tools off")]
#[test_case::test_case(
    r#"
[features]
config_tools = true
[[skills.config]]
name = "match-settings-to-the-task"
enabled = false
"#, true; "skill disabled"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrency_hint_follows_config_tools_even_when_skill_is_disabled(
    config: &str,
    expect_hint: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session_with_config(config).await?;
    let mock = core_test_support::responses::mount_sse_once(&server, sse_completed("done")).await;
    test.submit_text_turn("Plan the review.").await?;
    let request = mock.single_request();
    assert!(!request.body_contains_text("- match-settings-to-the-task"));
    assert_eq!(
        request.body_contains_text("including you. This limit is configurable. If the user’s request suggests or the task could benefit from increasing the limit, consult the match-settings-to-the-task skill."),
        expect_hint
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_settings_from_code_mode() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            // Cargo and Bazel can order JSON keys differently. Sort before text() serializes the results.
            ev_custom_tool_call("change", "exec", r#"text(ALL_TOOLS.filter(t => t.name.startsWith("codex_settings__")).map(t => t.name));
const {supported_reasoning_efforts, ...before} = await tools.codex_settings__list({});
function sortKeys(value) {
  if (Array.isArray(value)) return value.map(sortKeys);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(Object.keys(value).sort().map(key => [key, sortKeys(value[key])]));
}
text(sortKeys(before));
text(supported_reasoning_efforts.map(level => level.effort));
text(sortKeys(await tools.codex_settings__update({reasoning_effort: "high", max_concurrent_subagents: 8})));
const {reasoning_effort, max_concurrent_subagents} = await tools.codex_settings__list({});
text({reasoning_effort, max_concurrent_subagents});"#),
            ev_completed("change"),
        ]),
        sse_completed("done"),
        sse(vec![
            ev_custom_tool_call("check", "exec", r#"const {reasoning_effort, max_concurrent_subagents} = await tools.codex_settings__list({});
text({reasoning_effort, max_concurrent_subagents});"#),
            ev_completed("check"),
        ]),
        sse_completed("done-again"),
    ]).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Use high effort and allow eight helpers for this session.",
        )]))
        .await?;
    let path = test.home.path().join("config.toml");
    let request = confirmation(&test).await;
    let ElicitationRequest::Form {
        message,
        requested_schema,
        ..
    } = &request.request
    else {
        panic!("expected confirmation");
    };
    let choices = requested_schema["properties"]["scope"]["oneOf"]
        .as_array()
        .expect("scope choices")
        .iter()
        .map(|choice| choice["title"].as_str().expect("choice title"))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("settings_choices", format!("{message}\n\n{choices}"));
    let fields = &requested_schema["properties"];
    assert_eq!(fields["reasoning_effort"]["default"], "high");
    assert_eq!(
        fields["reasoning_effort"]["enum"],
        json!(["low", "medium", "high", "xhigh", "max", "ultra"])
    );
    assert_eq!(fields["max_concurrent_subagents"]["default"], 8);
    respond(
        &test,
        request,
        json!({
            "scope": "now", "reasoning_effort": "high", "max_concurrent_subagents": 8,
        }),
    )
    .await?;
    wait_for_successful_turn(&test.codex).await;
    // A client can echo the live selection on every turn.
    let mut next = TurnInputRequest::user_input(vec![text("Which settings are active now?")]);
    next.thread_settings.effort = Some(Some(ReasoningEffort::High));
    test.codex.start_or_steer_turn(next).await?;
    wait_for_successful_turn(&test.codex).await;

    assert_eq!(fs::read_to_string(path)?, ORIGINAL);
    // Both records feed resume metadata. The last turn ran at high, but its
    // checkpoint must restore medium when the chat is loaded again.
    test.codex.flush_rollout().await?;
    let (items, _, _) = codex_rollout::RolloutRecorder::load_rollout_items(
        &test.codex.rollout_path().expect("rollout path"),
    )
    .await?;
    let latest = items
        .iter()
        .rev()
        .filter_map(|item| match item {
            RolloutItem::TurnContext(turn) => Some(("turn", turn.effort.as_ref())),
            RolloutItem::EventMsg {
                event: EventMsg::ThreadSettingsApplied(event),
                ..
            } => Some(("resume", event.thread_settings.reasoning_effort.as_ref())),
            _ => None,
        })
        .take(2)
        .collect::<Vec<_>>();
    assert_eq!(
        latest,
        [
            ("resume", Some(&ReasoningEffort::Medium)),
            ("turn", Some(&ReasoningEffort::High)),
        ]
    );
    // An explicit thread edit to that same value must survive reopening.
    test.codex
        .update_thread_settings(ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::High)),
            ..Default::default()
        })
        .await?;
    assert_eq!(
        test.codex.thread_settings_snapshot().await.reasoning_effort,
        Some(ReasoningEffort::High)
    );

    let requests = mock.requests();
    assert!(requests[0].body_contains_text("- match-settings-to-the-task"));
    // The snapshot normalizes role instructions. Check the new count includes the lead.
    assert!(requests[1].body_contains_text("9 available concurrency slots"));
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "One approval changes both settings for this turn and later turns in the session.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editing_only_the_subagent_limit_leaves_effort_unchanged() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            ev_custom_tool_call("limit", "exec", r#"const {updated} = await tools.codex_settings__update({max_concurrent_subagents: 8});
const {reasoning_effort, max_concurrent_subagents} = await tools.codex_settings__list({});
text({updated, reasoning_effort, max_concurrent_subagents});"#),
            ev_completed("limit"),
        ]),
        sse_completed("done"),
    ]).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Raise the subagent limit.",
        )]))
        .await?;
    let request = confirmation(&test).await;
    let ElicitationRequest::Form {
        requested_schema, ..
    } = &request.request
    else {
        panic!("expected settings form");
    };
    assert_eq!(
        requested_schema["required"],
        json!(["max_concurrent_subagents", "scope"])
    );
    assert!(
        requested_schema["properties"]
            .get("reasoning_effort")
            .is_none()
    );
    respond(
        &test,
        request,
        json!({"scope": "now", "max_concurrent_subagents": 32}),
    )
    .await?;
    wait_for_successful_turn(&test.codex).await;

    let output = custom_tool_output_last_non_empty_text(&mock.requests()[1], "limit").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output)?,
        json!({
            "updated": {"max_concurrent_subagents": 32},
            "reasoning_effort": "medium", "max_concurrent_subagents": 32,
        })
    );
    assert_eq!(
        fs::read_to_string(test.home.path().join("config.toml"))?,
        ORIGINAL
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_and_declined_changes_leave_settings_untouched() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_custom_tool_call(
                    "proposals",
                    "exec",
                    r#"const before = await tools.codex_settings__list({});
const replies = [];
for (const edit of [
  {},
  {approval_policy: "never", max_concurrent_subagents: 8},
  {reasoning_effort: "unsupported", max_concurrent_subagents: 8},
  {reasoning_effort: "high", max_concurrent_subagents: 0},
  {reasoning_effort: null, max_concurrent_subagents: 8},
  {max_concurrent_subagents: 8, scope: "save"},
  {reasoning_effort: "high", max_concurrent_subagents: 8},
  {max_concurrent_subagents: 9},
  {max_concurrent_subagents: 10},
  {max_concurrent_subagents: 11},
  {max_concurrent_subagents: 12},
  {max_concurrent_subagents: 13},
  {reasoning_effort: "high", max_concurrent_subagents: 14},
]) {
  const result = await tools.codex_settings__update(edit).catch(() => null);
  if (result) replies.push([edit.max_concurrent_subagents, result.updated]);
}
const after = await tools.codex_settings__list({});
text({replies, unchanged: JSON.stringify(before) === JSON.stringify(after)});"#,
                ),
                ev_completed("proposals"),
            ]),
            sse_completed("done"),
        ],
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Propose an update.",
        )]))
        .await?;
    respond(&test, confirmation(&test).await, json!({"scope": "no"})).await?;
    // Neither a bare acceptance nor a cancelled form grants permission.
    for (decision, content) in [
        (ElicitationAction::Accept, None),
        (
            ElicitationAction::Cancel,
            Some(json!({"scope": "now", "max_concurrent_subagents": 10})),
        ),
    ] {
        let request = confirmation(&test).await;
        test.codex
            .submit(Op::ResolveElicitation {
                server_name: request.server_name,
                request_id: request.id,
                decision,
                content,
                meta: None,
            })
            .await?;
    }
    // Invalid edits must not fall back to the proposal or apply a partial update.
    for content in [
        json!({"scope": "now"}),
        json!({"scope": "save", "max_concurrent_subagents": 8, "reasoning_effort": "high"}),
        json!({"scope": "now", "max_concurrent_subagents": 0}),
        json!({"scope": "save", "max_concurrent_subagents": 8, "reasoning_effort": "unsupported"}),
    ] {
        respond(&test, confirmation(&test).await, content).await?;
    }
    wait_for_successful_turn(&test.codex).await;
    assert_eq!(
        fs::read_to_string(test.home.path().join("config.toml"))?,
        ORIGINAL
    );
    let output = custom_tool_output_last_non_empty_text(&mock.requests()[1], "proposals")
        .expect("proposal results");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output)?,
        json!({"replies": [[8, null], [9, null], [10, null]], "unchanged": true})
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saving_defaults_allows_work_while_the_user_decides() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let path = test.home.path().join("config.toml");
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_custom_tool_call(
                    "propose",
                    "exec",
                    r#"const answer = tools.codex_settings__update({reasoning_effort: "low", max_concurrent_subagents: 6});
await yield_control();
text(await answer);"#,
                ),
                ev_completed("propose"),
            ]),
            sse(vec![
                ev_custom_tool_call(
                    "work",
                    "exec",
                    "text((await tools.codex_settings__list({})).max_concurrent_subagents);",
                ),
                ev_completed("work"),
            ]),
            sse(vec![
                ev_function_call_with_namespace(
                    "collect",
                    "functions",
                    "wait",
                    r#"{"cell_id":"1","yield_time_ms":60000}"#,
                ),
                ev_completed("collect"),
            ]),
            sse_completed("done"),
            sse_completed("next-turn"),
        ],
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Use low effort and allow six workers. Check the current limit while I decide.",
        )]))
        .await?;

    // Withhold the answer until another cell has run and the model asks
    // for the pending result. Either event can arrive first.
    let mut question = None;
    let mut collecting = false;
    wait_for_event(&test.codex, |event| {
        if let EventMsg::ElicitationRequest(request) = event {
            question = Some(request.clone());
        }
        collecting |= matches!(event, EventMsg::RawResponseItem(raw)
            if matches!(&raw.item, ResponseItem::FunctionCall { call_id, .. } if call_id == "collect"));
        collecting && question.is_some()
    }).await;
    assert_eq!(fs::read_to_string(&path)?, ORIGINAL);
    // A more specific limit added during confirmation counts the lead too.
    fs::write(
        &path,
        format!(
            "{ORIGINAL}\n[features.multi_agent_v2]\nmax_concurrent_threads_per_session = 4 # total\n"
        ),
    )?;
    // The user edits both fields before saving the defaults.
    respond(
        &test,
        question.unwrap(),
        json!({
            "scope": "save", "reasoning_effort": "high", "max_concurrent_subagents": 8,
        }),
    )
    .await?;
    wait_for_successful_turn(&test.codex).await;
    assert_eq!(
        test.codex.thread_settings_snapshot().await.reasoning_effort,
        Some(ReasoningEffort::High)
    );
    test.submit_text_turn("Continue with the saved settings.")
        .await?;

    let requests = mock.requests();
    assert_eq!(
        custom_tool_output_last_non_empty_text(&requests[2], "work").as_deref(),
        Some("3")
    );
    assert!(requests[3].body_contains_text(r#""saved_as_default":true"#));
    assert!(requests[3].body_contains_text(r#""reasoning_effort":"high""#));
    assert!(requests[3].body_contains_text(r#""max_concurrent_subagents":8"#));
    assert!(requests[3].body_contains_text("9 available concurrency slots"));
    // A thread revert rebuilds the session from this config.
    assert_eq!(
        test.codex
            .config()
            .await
            .multi_agent_v2
            .max_concurrent_threads_per_session,
        9
    );
    // The top-level effort stays pinned. The appended updates govern each request.
    assert_eq!(
        requests[4].inputs_of_type("configuration_update"),
        [
            effort_update(ReasoningEffort::Medium),
            effort_update(ReasoningEffort::High),
        ]
    );
    assert_eq!(
        fs::read_to_string(path)?,
        format!(
            "{}\n[features.multi_agent_v2]\nmax_concurrent_threads_per_session = 9 # total\n",
            ORIGINAL.replace("\"medium\"", "\"high\"")
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_save_reports_the_live_change_and_preserves_the_file() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let on_resume = test.codex.thread_settings_snapshot().await;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            ev_custom_tool_call("save", "exec", r#"const result = await tools.codex_settings__update({reasoning_effort: "high", max_concurrent_subagents: 8});
const live = await tools.codex_settings__list({});
text({effort: live.reasoning_effort, limit: live.max_concurrent_subagents, saved: result.saved_as_default, warned: !!result.warning});"#),
            ev_completed("save"),
        ]),
        sse_completed("done"),
    ]).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Save high effort and eight helpers as my defaults.",
        )]))
        .await?;
    let request = confirmation(&test).await;
    let path = test.home.path().join("config.toml");
    fs::write(&path, "[unfinished edit")?;
    respond(
        &test,
        request,
        json!({
            "scope": "save", "reasoning_effort": "high", "max_concurrent_subagents": 8,
        }),
    )
    .await?;
    wait_for_successful_turn(&test.codex).await;

    assert_eq!(fs::read_to_string(path)?, "[unfinished edit");
    assert_eq!(test.codex.thread_settings_snapshot().await, on_resume);
    let output = custom_tool_output_last_non_empty_text(&mock.requests()[1], "save").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output)?,
        json!({
            "effort": "high", "limit": 8, "saved": false, "warned": true
        })
    );
    // Changing the thread model ends the temporary effort.
    test.codex
        .update_thread_settings(ThreadSettingsOverrides {
            model: Some("gpt-5.5".into()),
            ..Default::default()
        })
        .await?;
    assert_eq!(
        test.codex.config_snapshot().await.reasoning_effort,
        Some(ReasoningEffort::Medium)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_chat_preference_invalidates_the_entire_proposal() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            ev_custom_tool_call("save", "exec", r#"await tools.codex_settings__update({reasoning_effort: "high", max_concurrent_subagents: 8}).catch(e => text(String(e)));
const {reasoning_effort, max_concurrent_subagents, updatable} = await tools.codex_settings__list({});
text({reasoning_effort, max_concurrent_subagents, updatable});"#),
            ev_completed("save"),
        ]),
        sse_completed("done"),
        sse_completed("next-turn"),
    ]).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Use high and eight workers by default.",
        )]))
        .await?;
    let request = confirmation(&test).await;
    test.codex
        .update_thread_settings(ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::Low)),
            ..Default::default()
        })
        .await?;
    respond(
        &test,
        request,
        json!({
            "scope": "save", "reasoning_effort": "high", "max_concurrent_subagents": 8,
        }),
    )
    .await?;
    wait_for_successful_turn(&test.codex).await;
    test.submit_text_turn("Use my newer chat selection.")
        .await?;

    let requests = mock.requests();
    assert!(requests[1].body_contains_text("The chat settings changed"));
    let output = custom_tool_output_last_non_empty_text(&requests[1], "save").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output)?,
        json!({
            "reasoning_effort": "medium",
            "max_concurrent_subagents": 3,
            "updatable": ["max_concurrent_subagents"],
        })
    );
    assert_eq!(
        requests[2].inputs_of_type("configuration_update"),
        [
            effort_update(ReasoningEffort::Medium),
            effort_update(ReasoningEffort::Low),
        ]
    );
    assert_eq!(
        fs::read_to_string(test.home.path().join("config.toml"))?,
        ORIGINAL
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirmation_cannot_overwrite_a_newer_client_setting() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            ev_custom_tool_call("change", "exec", r#"await tools.codex_settings__update({reasoning_effort: "high"}).catch(e => text(String(e)));
text((await tools.codex_settings__list({})).reasoning_effort);"#),
            ev_completed("change"),
        ]),
        sse_completed("done"),
    ]).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text("Use high effort.")]))
        .await?;
    let request = confirmation(&test).await;
    apply_turn_settings(
        &test.codex,
        request.turn_id.as_deref().expect("active turn"),
        TurnSettingsUpdate {
            effort: Some(Some(ReasoningEffort::Low)),
            ..Default::default()
        },
    )
    .await?;
    respond(
        &test,
        request,
        json!({"scope": "save", "reasoning_effort": "high"}),
    )
    .await?;
    wait_for_successful_turn(&test.codex).await;
    assert_eq!(
        fs::read_to_string(test.home.path().join("config.toml"))?,
        ORIGINAL
    );
    let request = &mock.requests()[1];
    assert!(request.body_contains_text("Turn settings changed concurrently"));
    assert_eq!(
        custom_tool_output_last_non_empty_text(request, "change").as_deref(),
        Some("low")
    );
    Ok(())
}
