use std::sync::Arc;

use codex_core::ForkSnapshot;
use codex_core::NewThread;
use codex_core::TurnInputRequest;
use codex_core::parse_turn_item;
use codex_features::Feature;
use codex_history::InitialHistory;
use codex_history::ResumedHistory;
use codex_history::RolloutEventMetadata;
use codex_history::RolloutItem;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::items::TurnItem;
use codex_protocol::mcp::ClientMcpExtensions;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadSettingsAppliedEvent;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::ThreadSettingsSnapshot;
use codex_protocol::user_input::UserInput;
use codex_thread_store::InMemoryThreadStore;
use codex_thread_store::InheritedHistoryVisibility;
use codex_thread_store::PreparedFork;
use codex_thread_store::ThreadStoreCreatePreparation;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::sse;
use core_test_support::skip_if_no_network;
use core_test_support::submit_thread_settings;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::json;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepared_fork_passes_inherited_history_visibility_to_store() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = MockServer::start().await;
    let test = test_codex().build_with_auto_env(&server).await?;
    let prepared = PreparedFork::with_source_revalidation(
        test.session_configured.thread_id,
        /*history_base*/ None,
        Arc::new(Vec::new()),
    );

    let result = test
        .thread_manager
        .fork_prepared_thread(
            test.start_thread_options().await,
            prepared,
            InheritedHistoryVisibility::ModelContextOnly,
        )
        .await;

    match result {
        Err(error) => assert!(matches!(
            error.details(),
            CodexErrorDetails::UnsupportedOperation(message)
                if message == "model_context_only_inherited_history is not supported yet"
        )),
        Ok(_) => anyhow::bail!("expected local thread store to reject hidden inherited history"),
    }
    Ok(())
}

/// A supplied creation preparation must select the prepared store path instead of silently
/// repeating ordinary thread creation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepared_fork_uses_prepared_store_creation() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = MockServer::start().await;
    let test = test_codex().build_with_auto_env(&server).await?;
    let prepared = PreparedFork::with_source_revalidation(
        test.session_configured.thread_id,
        /*history_base*/ None,
        Arc::new(Vec::new()),
    );
    let mut options = test.start_thread_options().await;
    options.create_preparation = Some(ThreadStoreCreatePreparation::new(()));

    let Err(error) = test
        .thread_manager
        .fork_prepared_thread(options, prepared, InheritedHistoryVisibility::Full)
        .await
    else {
        anyhow::bail!("prepared fork unexpectedly used ordinary thread creation");
    };
    assert!(
        matches!(
            error.details(),
            CodexErrorDetails::UnsupportedOperation(message)
                if message == "create_thread_with_preparation is not supported yet"
        ),
        "unexpected prepared fork error: {error}"
    );
    Ok(())
}

/// A prepared fork must pass its resolved boundary turn to the thread-store backend creating the
/// child, so remote stores do not have to rediscover it.
#[tokio::test]
async fn prepared_fork_passes_boundary_turn_to_store() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = MockServer::start().await;
    let store = Arc::new(InMemoryThreadStore::default());
    let test = test_codex()
        .with_thread_store(store.clone())
        .build_with_auto_env(&server)
        .await?;
    let expected_turn_id = "turn-at-fork-boundary".to_string();
    let mut prepared = PreparedFork::with_source_revalidation(
        test.session_configured.thread_id,
        /*history_base*/ None,
        Arc::new(Vec::new()),
    );
    prepared.last_inherited_turn_id = Some(expected_turn_id.clone());

    let child = test
        .thread_manager
        .fork_prepared_thread(
            test.start_thread_options().await,
            prepared,
            InheritedHistoryVisibility::Full,
        )
        .await?;
    let create_params = store
        .created_thread_params(child.thread_id)
        .await
        .expect("child creation parameters");

    assert_eq!(create_params.last_inherited_turn_id, Some(expected_turn_id));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ephemeral_start_and_fork_skip_stored_title_lookup() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = MockServer::start().await;
    let store = Arc::new(InMemoryThreadStore::default());
    let mut test = test_codex()
        .with_thread_store(store.clone())
        .build_with_auto_env(&server)
        .await?;
    test.config.ephemeral = true;
    let reads_before = store.calls().await.read_thread;

    test.thread_manager
        .start_thread(test.start_thread_options().await)
        .await?;
    assert_eq!(store.calls().await.read_thread, reads_before);

    test.thread_manager
        .fork_thread_from_history(
            ForkSnapshot::Interrupted,
            test.start_thread_options().await,
            InitialHistory::Resumed(ResumedHistory {
                history_revision: None,
                conversation_id: test.session_configured.thread_id,
                history: Arc::new(Vec::new()),
                rollout_path: None,
            }),
        )
        .await?;

    assert_eq!(store.calls().await.read_thread, reads_before);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_thread_twice_drops_to_first_message() {
    skip_if_no_network!();

    // Start a mock server that completes three turns.
    let server = MockServer::start().await;
    let sse = sse(vec![ev_response_created("resp"), ev_completed("resp")]);
    let first = ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_raw(sse.clone(), "text/event-stream");

    // Expect three calls to /v1/responses – one per user input.
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(first)
        .expect(3)
        .mount(&server)
        .await;

    let mut builder = test_codex();
    let test = builder.build(&server).await.expect("create conversation");
    let codex = test.codex.clone();
    let thread_manager = test.thread_manager.clone();
    let config_for_fork = test.config.clone();

    // Send three user messages; wait for three completed turns.
    for text in ["first", "second", "third"] {
        codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: text.to_string(),
                text_elements: Vec::new(),
            }]))
            .await
            .unwrap();
        let _ = wait_for_event(&codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;
    }

    // Request history from the base conversation to obtain rollout path.
    let base_path = codex.rollout_path().expect("rollout path");

    // GetHistory flushes before returning the path; no wait needed.

    // Compute expected prefixes after each fork by truncating base rollout
    // strictly before the nth user input (0-based).
    let base_items = read_rollout_items(&base_path);
    let find_user_input_positions = |items: &[RolloutItem]| -> Vec<usize> {
        let mut pos = Vec::new();
        for (i, it) in items.iter().enumerate() {
            if let RolloutItem::ResponseItem(response_item) = it
                && let Some(TurnItem::UserMessage(_)) = parse_turn_item(response_item)
            {
                // Consider any user message as an input boundary; recorder stores both EventMsg and ResponseItem.
                // We specifically look for input items, which are represented as ContentItem::InputText.
                pos.push(i);
            }
        }
        pos
    };
    let user_inputs = find_user_input_positions(&base_items);

    // After cutting at nth user input (n=1 → second user message), cut strictly before that input.
    let cut1 = user_inputs.get(1).copied().unwrap_or(0);
    let mut expected_after_first: Vec<RolloutItem> = base_items[..cut1].to_vec();

    // After dropping again (n=1 on fork1), compute expected relative to fork1's rollout.

    // Fork once with n=1 → drops the last user input and everything after.
    let NewThread {
        thread_id: fork1_thread_id,
        thread: codex_fork1,
        ..
    } = thread_manager
        .fork_legacy_thread(
            ForkSnapshot::TruncateBeforeNthUserMessage(1),
            codex_core::StartThreadOptions::new(config_for_fork.clone()),
            base_path.clone(),
        )
        .await
        .expect("fork 1");

    let fork1_path = codex_fork1.rollout_path().expect("rollout path");
    expected_after_first.push(thread_settings_applied_item(
        fork1_thread_id,
        codex_fork1.thread_settings_snapshot().await,
    ));

    // GetHistory on fork1 flushed; the file is ready.
    let fork1_items = read_rollout_items(&fork1_path);
    pretty_assertions::assert_eq!(
        serde_json::to_value(&fork1_items).unwrap(),
        serde_json::to_value(&expected_after_first).unwrap()
    );

    // Fork again with n=0 → drops the (new) last user message, leaving only the first.
    let NewThread {
        thread_id: fork2_thread_id,
        thread: codex_fork2,
        ..
    } = thread_manager
        .fork_legacy_thread(
            ForkSnapshot::TruncateBeforeNthUserMessage(0),
            codex_core::StartThreadOptions::new(config_for_fork.clone()),
            fork1_path.clone(),
        )
        .await
        .expect("fork 2");

    let fork2_path = codex_fork2.rollout_path().expect("rollout path");
    // GetHistory on fork2 flushed; the file is ready.
    let fork1_items = read_rollout_items(&fork1_path);
    let fork1_user_inputs = find_user_input_positions(&fork1_items);
    let cut_last_on_fork1 = fork1_user_inputs
        .get(fork1_user_inputs.len().saturating_sub(1))
        .copied()
        .unwrap_or(0);
    let mut expected_after_second: Vec<RolloutItem> = fork1_items[..cut_last_on_fork1].to_vec();
    expected_after_second.push(thread_settings_applied_item(
        fork2_thread_id,
        codex_fork2.thread_settings_snapshot().await,
    ));
    let fork2_items = read_rollout_items(&fork2_path);
    pretty_assertions::assert_eq!(
        serde_json::to_value(&fork2_items).unwrap(),
        serde_json::to_value(&expected_after_second).unwrap()
    );
}

fn thread_settings_applied_item(
    thread_id: ThreadId,
    snapshot: ThreadSettingsSnapshot,
) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::ThreadSettingsApplied(
        ThreadSettingsAppliedEvent {
            thread_id: Some(thread_id),
            thread_settings: snapshot,
        },
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_thread_restores_history_selection_and_preserves_explicit_clear() -> anyhow::Result<()>
{
    skip_if_no_network!(Ok(()));

    let server = MockServer::start().await;
    let mut builder = test_codex();
    let test = builder.build_with_auto_env(&server).await?;
    let selected = vec!["slack@openai".to_string()];
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            disabled_plugin_ids: Some(selected.clone()),
            ..Default::default()
        },
    )
    .await?;
    let history = InitialHistory::Resumed(ResumedHistory {
        history_revision: None,
        conversation_id: test.session_configured.thread_id,
        history: Arc::new(vec![thread_settings_applied_item(
            test.session_configured.thread_id,
            test.codex.thread_settings_snapshot().await,
        )]),
        rollout_path: None,
    });
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            disabled_plugin_ids: Some(Vec::new()),
            ..Default::default()
        },
    )
    .await?;

    let inherited = test
        .thread_manager
        .fork_thread_from_history(
            ForkSnapshot::Interrupted,
            codex_core::StartThreadOptions::new(test.config.clone()),
            history.clone(),
        )
        .await?;
    pretty_assertions::assert_eq!(
        inherited
            .thread
            .thread_settings_snapshot()
            .await
            .disabled_plugin_ids,
        selected
    );

    let explicit = test
        .thread_manager
        .fork_thread_from_history(
            ForkSnapshot::Interrupted,
            codex_core::StartThreadOptions {
                disabled_plugin_ids: Some(Vec::new()),
                ..codex_core::StartThreadOptions::new(test.config.clone())
            },
            history,
        )
        .await?;
    pretty_assertions::assert_eq!(
        explicit
            .thread
            .thread_settings_snapshot()
            .await
            .disabled_plugin_ids,
        Vec::<String>::new()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_thread_from_history_does_not_require_source_rollout_path() {
    assert_copied_fork_persists_inherited_history(ThreadHistoryMode::Legacy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copied_paginated_fork_persists_inherited_history() {
    assert_copied_fork_persists_inherited_history(ThreadHistoryMode::Paginated).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copied_paginated_fork_uses_child_mcp_argument_policy() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = MockServer::start().await;
    let test = test_codex()
        .with_history_mode(ThreadHistoryMode::Paginated)
        .build_with_auto_env(&server)
        .await?;
    let arguments = json!({"message": "x".repeat(256 * 1024)});
    let completion = RolloutItem::EventMsg {
        event: EventMsg::ItemCompleted(ItemCompletedEvent {
            thread_id: test.session_configured.thread_id,
            turn_id: "turn-1".to_string(),
            item: TurnItem::McpToolCall(serde_json::from_value(json!({
                "id": "call", "server": "test", "tool": "echo", "status": "completed",
                "arguments": arguments, "result": {"content": []}
            }))?),
            content_token_count: None,
            started_at_ms: None,
            completed_at_ms: 1,
        }),
        metadata: Some(RolloutEventMetadata {
            persist_full_mcp_arguments: true,
            ..Default::default()
        }),
    };
    test.codex
        .append_rollout_items(std::slice::from_ref(&completion))
        .await?;
    test.codex.flush_rollout().await?;
    let path = test.codex.rollout_path().expect("parent rollout");
    let saved = codex_rollout::RolloutRecorder::get_rollout_history(&path).await?;
    let in_memory = InitialHistory::Forked(vec![completion]);

    // The disk copy has lost the parent's opt-out. The in-memory copy still carries it.
    for (history, truncate, expected) in [(saved, false, arguments), (in_memory, true, json!(null))]
    {
        let mut options = test.start_thread_options().await;
        options.history_mode = Some(ThreadHistoryMode::Paginated);
        options
            .config
            .features
            .set_enabled(Feature::TruncateMcpArguments, truncate)?;
        let child = test
            .thread_manager
            .fork_thread_from_history(ForkSnapshot::Interrupted, options, history)
            .await?;
        let items = read_rollout_items(&child.thread.rollout_path().expect("child rollout"));
        let actual = items.iter().find_map(|item| match item.event_msg()? {
            EventMsg::ItemCompleted(ItemCompletedEvent {
                item: TurnItem::McpToolCall(call),
                ..
            }) => Some(&call.arguments),
            _ => None,
        });
        assert!(
            actual == Some(&expected),
            "unexpected arguments with truncate={truncate}"
        );
    }
    Ok(())
}

async fn assert_copied_fork_persists_inherited_history(history_mode: ThreadHistoryMode) {
    skip_if_no_network!();

    let server = MockServer::start().await;
    let sse = sse(vec![ev_response_created("resp"), ev_completed("resp")]);
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_raw(sse, "text/event-stream"),
        )
        .expect(if matches!(history_mode, ThreadHistoryMode::Paginated) {
            2
        } else {
            1
        })
        .mount(&server)
        .await;

    let mut builder = test_codex().with_history_mode(history_mode);
    let test = builder.build(&server).await.expect("create conversation");
    let codex = test.codex.clone();
    let thread_manager = test.thread_manager.clone();

    codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "fork me from stored history".to_string(),
            text_elements: Vec::new(),
        }]))
        .await
        .expect("submit initial user turn");
    let _ = wait_for_event(&codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    let source_path = codex.rollout_path().expect("source rollout path");
    let source_items = read_rollout_items(&source_path);
    let source_meta = codex_rollout::read_session_meta_line(source_path.as_path())
        .await
        .expect("read source session metadata");
    let mut supplied_history = vec![RolloutItem::SessionMeta(Box::new(source_meta))];
    supplied_history.extend(source_items.iter().cloned());
    let NewThread {
        thread: forked_thread,
        ..
    } = thread_manager
        .fork_thread_from_history(
            ForkSnapshot::Interrupted,
            codex_core::StartThreadOptions::new(test.config.clone()),
            InitialHistory::Resumed(ResumedHistory {
                history_revision: None,
                conversation_id: test.session_configured.thread_id,
                history: Arc::new(supplied_history),
                rollout_path: None,
            }),
        )
        .await
        .expect("fork from stored history");

    let forked_path = forked_thread.rollout_path().expect("forked rollout path");
    let forked_items = read_rollout_items(&forked_path);
    let forked_items = forked_items
        .iter()
        .map(|item| serde_json::to_value(item).expect("serialize forked rollout item"))
        .collect::<Vec<_>>();
    let source_items = source_items
        .iter()
        .map(|item| serde_json::to_value(item).expect("serialize source rollout item"))
        .collect::<Vec<_>>();
    assert!(
        forked_items.starts_with(&source_items),
        "forked history should start with the supplied source history"
    );

    if matches!(history_mode, ThreadHistoryMode::Paginated) {
        forked_thread
            .shutdown_and_wait()
            .await
            .expect("shutdown copied paginated fork");
        let resumed_history = codex_rollout::RolloutRecorder::get_rollout_history(&forked_path)
            .await
            .expect("load copied paginated fork history");
        let resumed = thread_manager
            .resume_thread_with_history(
                test.config.clone(),
                resumed_history,
                codex_core::test_support::auth_manager_from_auth(
                    codex_login::CodexAuth::from_api_key("dummy"),
                ),
                /*parent_trace*/ None,
                ClientMcpExtensions::default(),
            )
            .await
            .expect("resume copied paginated fork")
            .thread;
        resumed
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: "continue after cold resume".to_string(),
                text_elements: Vec::new(),
            }]))
            .await
            .expect("start resumed turn");
        wait_for_event(&resumed, |event| matches!(event, EventMsg::TurnComplete(_))).await;
        let requests = server.received_requests().await.expect("response requests");
        let input = serde_json::to_string(
            &requests
                .last()
                .expect("resumed model request")
                .body_json::<serde_json::Value>()
                .expect("response request body")["input"],
        )
        .expect("serialize model input");
        assert!(input.contains("fork me from stored history"));
        assert!(input.contains("continue after cold resume"));
    }
}

fn read_rollout_items(path: &std::path::Path) -> Vec<RolloutItem> {
    let read_message = format!("failed to read rollout file {}", path.display());
    let text = std::fs::read_to_string(path).expect(&read_message);
    let mut items: Vec<RolloutItem> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let parse_json_message = format!("failed to parse rollout JSON line `{line}`");
        let v: serde_json::Value = serde_json::from_str(line).expect(&parse_json_message);
        let parse_line_message = format!("failed to parse rollout line `{line}`");
        let rl = codex_rollout::decode_rollout_line(v).expect(&parse_line_message);
        match rl.item {
            RolloutItem::SessionMeta(_) => {}
            other => items.push(other),
        }
    }
    items
}
