#![cfg(test)]

//! Exercise live settings through the nested Code Mode catalog.

use super::*;
use core_test_support::responses::sse_completed;
use core_test_support::wait_for_successful_turn;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_settings_from_code_mode() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(&server, vec![
        sse(vec![
            ev_custom_tool_call("list", "exec", r#"text(ALL_TOOLS.filter(t => t.name.startsWith("codex_settings__")).map(t => t.name));
const {supported_reasoning_efforts, ...current} = await tools.codex_settings__list({});
text(current);
text(supported_reasoning_efforts.map(level => level.effort));"#),
            ev_completed("list"),
        ]),
        sse_completed("done"),
    ]).await;
    let home = Arc::new(TempDir::new()?);
    fs::write(
        home.path().join("config.toml"),
        r#"model_reasoning_effort = "medium"
[features]
config_tools = true
[agents]
max_concurrent_threads_per_session = 3
"#,
    )?;
    let test = test_codex()
        .with_home(home)
        .with_model("gpt-6-astra")
        .with_config(configure_scenario_catalog)
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "What reasoning levels can you use and how many helpers can you run?",
        )]))
        .await?;
    wait_for_successful_turn(&test.codex).await;
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "The root can read its effective effort, supported levels, and helper limit from Code Mode.",
        &mock.requests(),
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    Ok(())
}
