#![cfg(test)]

//! Exercise live settings through the nested Code Mode catalog and real confirmations.

use super::super::code_mode::custom_tool_output_last_non_empty_text;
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

async fn respond(test: &TestCodex, request: ElicitationRequestEvent, scope: &str) -> Result<()> {
    test.codex
        .submit(Op::ResolveElicitation {
            server_name: request.server_name,
            request_id: request.id,
            decision: ElicitationAction::Accept,
            content: Some(json!({"scope": scope})),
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

#[test_case::test_case(""; "tools off")]
#[test_case::test_case(
    r#"
[features]
config_tools = true
[[skills.config]]
name = "match-settings-to-the-task"
enabled = false
"#; "skill disabled"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_skill_respects_disabled_tools_and_skills(config: &str) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session_with_config(config).await?;
    let mock = core_test_support::responses::mount_sse_once(&server, sse_completed("done")).await;
    test.submit_text_turn("Plan the review.").await?;
    assert!(
        !mock
            .single_request()
            .body_contains_text("match-settings-to-the-task")
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_settings_from_code_mode() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            ev_custom_tool_call("change", "exec", r#"text(ALL_TOOLS.filter(t => t.name.startsWith("codex_settings__")).map(t => t.name));
const {supported_reasoning_efforts, ...before} = await tools.codex_settings__list({});
text(before);
text(supported_reasoning_efforts.map(level => level.effort));
text(await tools.codex_settings__update({max_concurrent_subagents: 8}));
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
            "Allow eight helpers for this session.",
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
    respond(&test, request, "now").await?;
    wait_for_successful_turn(&test.codex).await;
    test.submit_text_turn("Which settings are active now?")
        .await?;

    assert_eq!(fs::read_to_string(path)?, ORIGINAL);
    let requests = mock.requests();
    assert!(requests[0].body_contains_text("match-settings-to-the-task"));
    // The snapshot normalizes role instructions. Check the new count includes the lead.
    assert!(requests[1].body_contains_text("9 available concurrency slots"));
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "The user approves a new helper limit for this turn and later turns in the session.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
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
  {reasoning_effort: "high", max_concurrent_subagents: 8},
  {max_concurrent_subagents: 0},
  {max_concurrent_subagents: null},
  {max_concurrent_subagents: 8, scope: "save"},
  {max_concurrent_subagents: 8},
  {max_concurrent_subagents: 9},
  {max_concurrent_subagents: 10},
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
    // Only the final three proposals reach the user.
    respond(&test, confirmation(&test).await, "no").await?;
    // Neither a bare acceptance nor a cancelled form grants permission.
    for (decision, content) in [
        (ElicitationAction::Accept, None),
        (ElicitationAction::Cancel, Some(json!({"scope": "now"}))),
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
                    r#"const answer = tools.codex_settings__update({max_concurrent_subagents: 8});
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
        ],
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Allow eight workers. Check the current limit while I decide.",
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
    respond(&test, question.unwrap(), "save").await?;
    wait_for_successful_turn(&test.codex).await;

    let requests = mock.requests();
    assert_eq!(
        custom_tool_output_last_non_empty_text(&requests[2], "work").as_deref(),
        Some("3")
    );
    assert!(requests[3].body_contains_text(r#""saved_as_default":true"#));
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
    assert_eq!(
        fs::read_to_string(path)?,
        format!(
            "{ORIGINAL}\n[features.multi_agent_v2]\nmax_concurrent_threads_per_session = 9 # total\n"
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_save_reports_the_live_change_and_preserves_the_file() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (server, test) = settings_session().await?;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            ev_custom_tool_call("save", "exec", r#"const result = await tools.codex_settings__update({max_concurrent_subagents: 8});
const live = await tools.codex_settings__list({});
text({limit: live.max_concurrent_subagents, saved: result.saved_as_default, warned: !!result.warning});"#),
            ev_completed("save"),
        ]),
        sse_completed("done"),
    ]).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Save eight helpers as my default.",
        )]))
        .await?;
    let request = confirmation(&test).await;
    let path = test.home.path().join("config.toml");
    fs::write(&path, "[unfinished edit")?;
    respond(&test, request, "save").await?;
    wait_for_successful_turn(&test.codex).await;

    assert_eq!(fs::read_to_string(path)?, "[unfinished edit");
    let output = custom_tool_output_last_non_empty_text(&mock.requests()[1], "save").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output)?,
        json!({
            "limit": 8, "saved": false, "warned": true
        })
    );
    Ok(())
}
