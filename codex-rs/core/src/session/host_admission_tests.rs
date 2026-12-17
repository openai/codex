#![cfg(test)]
//! Prompt submission while the worker is waiting for host capacity.

use super::*;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookExecutionMode;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn interrupted_prompt_does_not_schedule_async_submit_hook() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let hooks = json!({"hooks": {"UserPromptSubmit": [{"hooks": [
        {"type": "command", "command": "echo {}", "async": true}
    ]}]}});
    std::fs::write(home.path().join("hooks.json"), hooks.to_string())?;
    let (mut session, turn, _events) = make_session_and_context_with_auth_config_home_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        Vec::new(),
        home.path(),
        |config| {
            config.bypass_hook_trust = true;
            config.features.enable(Feature::CodexHooks).unwrap();
        },
    )
    .await;
    let attempts = gate_host_admission(&mut session);
    session.refresh_hooks(Arc::clone(&turn.config)).await;
    assert_eq!(
        session
            .hooks()
            .execution_mode_for_event(HookEventName::UserPromptSubmit),
        Some(HookExecutionMode::Async),
    );
    let prompt = TurnInputRequest::user_input(vec![ResolvedUserInput::text("Interrupted".into())]);
    crate::session::turn_input::handle(
        &session,
        prompt,
        TurnInputMode::StartOrSteer,
        "test-submission".into(),
    )
    .await?;
    let _pending = timeout(Duration::from_secs(10), attempts.recv()).await??;
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    // Async hooks publish their result before leaving the task set.
    assert!(!session.hooks().has_pending_async_tasks());
    assert!(session.async_hook_results.is_empty());
    Ok(())
}
