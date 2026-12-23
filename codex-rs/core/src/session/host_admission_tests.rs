#![cfg(test)]
//! Prompt submission while the worker is waiting for host capacity.

use super::*;
use codex_protocol::protocol::AdditionalContextEntry;
use codex_protocol::protocol::AdditionalContextKind;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookExecutionMode;
use futures::FutureExt;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn start_or_steer_preserves_input_when_the_old_turn_finishes() -> anyhow::Result<()> {
    let (mut session, old, _events) = make_session_and_context_with_rx().await;
    let attempts = gate_host_admission(&mut session);
    let finish = Arc::new(Notify::new());
    session
        .spawn_held_turn(Arc::clone(&old), TurnKind::Regular, Arc::clone(&finish))
        .await;
    let limit = Duration::from_secs(5);
    timeout(limit, attempts.recv()).await??.send(()).unwrap();

    let content = vec![ResolvedUserInput::text("follow up".into())];
    let context = BTreeMap::from([(
        "editor".into(),
        AdditionalContextEntry::new("selection".into(), AdditionalContextKind::Application),
    )]);
    let client = HashMap::from([("source".into(), "desktop".into())]);
    let request = TurnInputRequest::new(SubmittedTurnInput::UserInput {
        content: content.clone(),
        client_id: Some("message".into()),
    })
    .with_additional_context(context.clone())
    .with_responses_metadata(Some(client.clone()));

    // Block the steer while it reserves its input order, then finish its target.
    let boundary = session
        .code_mode_message_tasks
        .communication_boundary
        .acquire()
        .await?;
    let submit = crate::session::turn_input::handle(
        &session,
        request,
        TurnInputMode::StartOrSteer,
        "new".into(),
    );
    tokio::pin!(submit);
    assert!(submit.as_mut().now_or_never().is_none());
    assert!(session.active_turn.try_lock().is_ok());
    finish_active_task(&session, &finish).await;
    drop(boundary);

    let TurnInputSubmission::Started {
        turn_id,
        root_turn_id,
        user_item_uuid: Some(item_id),
    } = timeout(limit, submit).await??
    else {
        panic!("expected a new turn with a user item receipt");
    };
    assert_eq!(turn_id, "new");
    assert_eq!(root_turn_id, "new");
    // Hold host admission so we can inspect the entire batch before sampling.
    let _pending = timeout(limit, attempts.recv()).await??;
    let new = session.turn_context_for_sub_id("new").await.unwrap();
    let inputs = new.take_initial_input().unwrap();
    let [
        TurnInput::UserInput {
            content: actual,
            client_id,
            metadata,
        },
    ] = inputs.as_slice()
    else {
        panic!("expected exactly one user input");
    };
    assert_eq!(actual, &content);
    assert_eq!(client_id.as_deref(), Some("message"));
    assert_eq!(metadata.user_item_uuid, Some(item_id));
    assert_eq!(new.turn_metadata_state.client_metadata_for_child(), client);
    assert!(
        old.turn_metadata_state
            .client_metadata_for_child()
            .is_empty()
    );
    assert_eq!(
        new.extension_data
            .get::<SubmittedAdditionalContext>()
            .as_deref(),
        Some(&SubmittedAdditionalContext(context))
    );
    session.abort_turn(TurnAbortReason::Interrupted).await;
    Ok(())
}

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
    session.abort_turn(TurnAbortReason::Interrupted).await;
    // Async hooks publish their result before leaving the task set.
    assert!(!session.hooks().has_pending_async_tasks());
    assert!(session.async_hook_results.is_empty());
    Ok(())
}
