#![cfg(test)]

//! Exercise the production mailbox across widget binding, replacement and recovery.

use super::*;
use crate::app::passive_pane::PassivePane;
use crate::app::thread_views::ThreadView;
use crate::backend_id::ThreadKey;
use crate::bottom_pane::QueuedInputAction;
use crate::tui::test_support::make_test_tui;
use codex_app_server_client::AppServerEvent;
use pretty_assertions::assert_eq;

fn widget(app: &App, tui: &mut tui::Tui) -> ChatWidget {
    ChatWidget::new_with_app_event(app.chatwidget_init_for_forked_or_resumed_thread(
        tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    ))
}

pub(in crate::app) async fn make_routed_test_app()
-> Result<(Box<App>, tui::Tui, mpsc::UnboundedReceiver<AppEvent>)> {
    let mut app = make_test_app().await;
    let mut tui = make_test_tui()?;
    let (tx, events) = mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::for_app(tx);
    app.chat_widget = widget(&app, &mut tui);
    Ok((app, tui, events))
}

async fn live_app() -> Result<(
    Box<App>,
    tui::Tui,
    AppServerSession,
    mpsc::UnboundedReceiver<AppEvent>,
)> {
    let (app, tui, events) = make_routed_test_app().await?;
    let server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    Ok((app, tui, server, events))
}

fn add_parked_widget(app: &mut App, tui: &mut tui::Tui) -> (ThreadKey, AppEventSender) {
    let key = app.thread_view_key(ThreadId::new());
    let widget = widget(app, tui);
    let sender = widget.event_sender().clone();
    app.thread_views.insert(key, ThreadView::new(widget));
    (key, sender)
}

fn row(text: &str) -> AppEvent {
    let line = Line::from(text.to_owned());
    AppEvent::InsertHistoryCell(Box::new(PlainHistoryCell::new(vec![line])))
}

fn rows(view: &ThreadView) -> Vec<String> {
    view.transcript_cells
        .iter()
        .flat_map(|cell| cell.raw_lines())
        .map(|line| line.to_string())
        .collect()
}

#[tokio::test]
async fn callbacks_follow_the_original_widget_until_replaced() -> Result<()> {
    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let original = app.chat_widget.event_sender().clone();
    original.send(row("before binding"));

    app.bind_thread_view(Some(ThreadId::new()));
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(rows(app.thread_views.current()), ["before binding"]);

    original.send(row("already in flight"));
    app.chat_widget = widget(&app, &mut tui);
    original.send(row("obsolete"));
    app.chat_widget.event_sender().send(row("replacement"));
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(
        rows(app.thread_views.current()),
        ["before binding", "replacement"]
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn parked_editors_apply_account_updates_only_to_compatible_providers() -> Result<()> {
    use codex_app_server_protocol::AccountUpdatedNotification;
    use codex_protocol::account::PlanType;

    let (mut app, mut tui, server, _events) = Box::pin(live_app()).await?;
    let compatible = server.backend_id().thread(ThreadId::new());
    let external = server.backend_id().thread(ThreadId::new());
    let provider = app.config.model_providers["openai"].clone();
    app.config.model_providers.insert("alias".into(), provider);
    for (key, provider, requires_openai_auth) in [
        (compatible, "alias", true),
        (external, "amazon-bedrock", false),
    ] {
        let mut widget = widget(&app, &mut tui);
        let mut session = test_thread_session(key.thread_id, app.config.cwd.to_path_buf());
        session.model_provider_id = provider.into();
        widget.handle_thread_session(session);
        widget.requires_openai_auth = requires_openai_auth;
        widget.update_account_state(
            /*status_account_display*/ None, /*plan_type*/ None,
            /*has_chatgpt_account*/ false, /*has_codex_backend_auth*/ false,
        );
        app.thread_views.insert(key, ThreadView::new(widget));
    }
    let generation = |app: &App| {
        app.thread_views
            .get(external)
            .unwrap()
            .chat_widget
            .connector_scope_generation()
    };
    let before = generation(&app);
    let notification = ServerNotification::AccountUpdated(AccountUpdatedNotification {
        reason: None,
        auth_mode: Some(codex_app_server_protocol::AuthMode::Chatgpt),
        plan_type: Some(PlanType::Plus),
    });
    app.handle_app_server_event(
        &server,
        AppServerEvent::ServerNotification(Box::new(notification)),
    )
    .await;
    assert_ne!(generation(&app), before);
    let account = |key| {
        let widget = &app.thread_views.get(key).unwrap().chat_widget;
        (
            widget.current_plan_type(),
            widget.has_chatgpt_account(),
            widget.has_codex_backend_auth(),
        )
    };
    assert_eq!(account(compatible), (Some(PlanType::Plus), true, true));
    assert_eq!(account(external), (None, false, false));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn parked_tool_preserves_native_output_order() -> Result<()> {
    use codex_app_server_protocol::DynamicToolCallOutputContentItem;
    use codex_app_server_protocol::DynamicToolCallStatus;

    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let (key, sender) = add_parked_widget(&mut app, &mut tui);

    let item = |status, result: Option<&str>| ThreadItemPayload::DynamicToolCall {
        id: "search".into(),
        namespace: None,
        tool: "search".into(),
        arguments: serde_json::json!({}),
        status,
        success: None,
        duration_ms: None,
        content_items: result
            .map(|text| vec![DynamicToolCallOutputContentItem::InputText { text: text.into() }]),
    };
    let tool = history_cell::DynamicToolCallCell::from_item(item(
        DynamicToolCallStatus::InProgress,
        /*result*/ None,
    ))
    .unwrap();
    sender.send(AppEvent::InsertHistoryCell(Box::new(tool.clone())));
    sender.send(row("after search"));
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert!(tui.pending_history_lines_for_test().is_empty());

    // Give the native flush the parked view's cells and journal to drain on return.
    let parked = app.thread_views.get_mut(key).expect("parked conversation");
    assert_eq!(parked.transcript_cells.len(), 2);
    let native_history = std::mem::take(&mut parked.native_history);
    let transcript_cells = std::mem::take(&mut parked.transcript_cells);
    let selected = app.thread_views.current_mut();
    selected.native_history = native_history;
    selected.transcript_cells = transcript_cells;
    app.flush_native_history(&mut tui);
    assert!(tui.pending_history_lines_for_test().is_empty());

    assert!(tool.update_from_item(item(
        DynamicToolCallStatus::Completed,
        Some("search result")
    )));
    app.flush_native_history(&mut tui);
    app.flush_native_history(&mut tui);
    let output = tui
        .pending_history_lines_for_test()
        .iter()
        .map(rendered_line_text)
        .filter_map(|line| {
            ["search result", "after search"]
                .into_iter()
                .find(|marker| line.contains(*marker))
        })
        .collect::<Vec<_>>();
    assert_eq!(output, ["search result", "after search"]);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn widget_callbacks_preserve_connection_and_view_addresses() -> Result<()> {
    let mut app = make_test_app().await;
    let mut tui = make_test_tui()?;
    let owner = crate::backend_id::BackendId::new();
    let generation = Uuid::new_v4();
    app.backend_event_generations.insert(owner, generation);
    let (tx, mut events) = mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::for_app(tx).for_connection(owner, generation);
    let (key, sender) = add_parked_widget(&mut app, &mut tui);
    let widget = &app.thread_views.get(key).unwrap().chat_widget;
    sender.send(AppEvent::FollowTranscript);
    assert_matches!(app.accept_backend_completion(events.try_recv()?), Some(AppEvent::ThreadViewEvent { view_id, .. }) if &view_id == widget.view_id());
    app.backend_event_generations.insert(owner, Uuid::new_v4());
    sender.send(AppEvent::FollowTranscript);
    assert!(app.accept_backend_completion(events.try_recv()?).is_none());
    Ok(())
}

#[tokio::test]
async fn parked_editors_invalidate_account_data_and_ignore_stale_connector_results() -> Result<()> {
    use crate::app_event::ConnectorsSnapshot;
    use codex_app_server_protocol::AccountUpdatedNotification;

    let (mut app, mut tui, mut server, _events) = Box::pin(live_app()).await?;
    let own = server.backend_id().thread(ThreadId::new());
    let other = crate::backend_id::BackendId::new().thread(own.thread_id);
    let event = |notification| AppServerEvent::ServerNotification(Box::new(notification));
    let account = ServerNotification::AccountUpdated(AccountUpdatedNotification {
        reason: None,
        auth_mode: Some(codex_app_server_protocol::AuthMode::Chatgpt),
        plan_type: Some(codex_protocol::account::PlanType::Plus),
    });
    app.handle_app_server_event(&server, event(account.clone()))
        .await;
    let docs = r#"{"id":"docs","name":"Docs","isAccessible":true}"#;
    let installed = ConnectorsSnapshot {
        connectors: vec![serde_json::from_str(docs)?],
    };
    let mut session = test_thread_session(own.thread_id, app.config.cwd.to_path_buf());
    for key in [own, other] {
        let mut widget = widget(&app, &mut tui);
        widget.handle_thread_session(session.clone());
        widget.on_connector_mentions_loaded(
            widget.connector_scope_generation(),
            Ok(installed.clone()),
        );
        widget.insert_str("$");
        assert!(render_bottom_popup(&widget, /*width*/ 80).contains("Docs"));
        app.thread_views.insert(key, ThreadView::new(widget));
    }
    fn parked(app: &App, key: ThreadKey) -> &ChatWidget {
        &app.thread_views.get(key).unwrap().chat_widget
    }
    let scope = |app: &App, key| {
        let widget = parked(app, key);
        (
            widget.security_setup_request_id,
            widget.connector_scope_generation(),
        )
    };
    let (old_request, old_generation) = scope(&app, own);
    let other_scope = scope(&app, other);
    // Another account can report the same display and plan.
    app.handle_app_server_event(&server, event(account)).await;
    assert_eq!(scope(&app, other), other_scope);
    let (request, generation) = scope(&app, own);
    assert_ne!(request, old_request);
    assert_ne!(generation, old_generation);

    let identity = AppEvent::AccountEmailLoaded {
        request_id: app.account_email_request_id.as_ref().unwrap().id,
        email: Some("account@example.test".into()),
        workspace: None,
        plan_type: codex_protocol::account::PlanType::Plus,
    };
    // The selected provider changes before the original account read completes.
    session.thread_id = ThreadId::new();
    session.model_provider_id = "custom".into();
    app.chat_widget.handle_thread_session(session);
    app.handle_event(&mut tui, &mut server, identity).await?;
    let display = |key| parked(&app, key).status_account_display();
    assert_eq!(display(other), app.chat_widget.status_account_display());
    assert_ne!(display(other), display(own));

    let widget = &mut app.thread_views.get_mut(own).unwrap().chat_widget;
    widget.on_connector_mentions_loaded(old_generation, Ok(installed));
    assert!(!render_bottom_popup(widget, /*width*/ 80).contains("Docs"));
    assert!(render_bottom_popup(parked(&app, other), /*width*/ 80).contains("Docs"));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn restoring_or_replacing_an_editor_recovers_undispatched_input_once() -> Result<()> {
    for (prompt, replace) in [("!local prompt", true), ("/status", true), ("steer", false)] {
        Box::pin(check_input_recovery(prompt, replace)).await?;
    }
    Ok(())
}

async fn check_input_recovery(prompt: &str, replace: bool) -> Result<()> {
    let mode = crate::chatwidget::ThreadInputStateRestoreMode {
        preserve_in_flight_turn: false,
    };
    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let source = server.start_thread(&app.config).await?;
    let id = source.session.thread_id;
    app.enqueue_primary_thread_session(source.session, source.turns)
        .await?;
    assert!(!app.threads.overview.blank_sessions.contains_key(&id));
    if !replace {
        app.handle_thread_event_now(ThreadBufferedEvent::Notification(Box::new(
            turn_started_notification(id, "turn"),
        )));
    }
    app.chat_widget
        .submit_user_message_as_plain_user_turn(prompt.into())
        .expect("queued input");
    assert!(app.chat_widget.has_undispatched_input());
    if replace {
        let mut replay = app.snapshot_for_replay(id).await.unwrap();
        replay
            .turns
            .push(test_turn("old", TurnStatus::Interrupted, Vec::new()));
        Box::pin(app.handle_event(&mut tui, &mut server, AppEvent::ClearUi { name: None })).await?;
        assert_ne!(app.current_displayed_thread_id().unwrap(), id);
        app.chat_widget = widget(&app, &mut tui);
        app.bind_thread_view(Some(id));
        replay.input_state = app.agents_overview.input_states.remove(&id);
        app.replay_thread_snapshot(replay, /*resume_restored_queue*/ true);
    } else {
        let saved = app.chat_widget.capture_thread_input_state();
        app.chat_widget.restore_thread_input_state(saved, mode);
    }
    assert_eq!(app.chat_widget.queued_user_message_texts(), [prompt]);
    assert!(!app.chat_widget.maybe_send_next_queued_input());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    assert_eq!(app.chat_widget.composer_text_with_pending(), prompt);
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Home));
    app.chat_widget.handle_paste("é ".into());
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        format!("é {prompt}")
    );
    let recalled = app.chat_widget.capture_thread_input_state();
    app.chat_widget.restore_thread_input_state(recalled, mode);
    for key in [KeyCode::Home, KeyCode::Delete, KeyCode::Delete] {
        app.chat_widget.handle_key_event(KeyEvent::from(key));
    }
    assert_eq!(app.chat_widget.composer_text_with_pending(), prompt);
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Enter));
    app.chat_widget.queue_user_message_with_options(
        "next".into(),
        QueuedInputAction::Plain,
        Vec::new(),
    );
    let mut snapshot = app.chat_widget.capture_thread_input_state().unwrap();
    let mut submitted = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Some(AppEvent::CodexOp(AppCommand::UserTurn {
            items,
            client_user_message_id,
            ..
        })) = app.route_thread_view_event(&tui, &server, event)
        {
            assert_matches!(items.as_slice(), [UserInput::Text { text, .. }] if text == prompt);
            submitted.push(client_user_message_id);
        }
    }
    assert_eq!(submitted.len(), 1);
    assert!(snapshot.has_unconfirmed_messages());
    app.chat_widget
        .restore_thread_input_state(Some(snapshot.clone()), mode);
    assert!(!app.chat_widget.maybe_send_next_queued_input());
    snapshot.reconcile_confirmed_messages(&submitted);
    app.chat_widget
        .restore_thread_input_state(Some(snapshot), mode);
    assert_eq!(app.chat_widget.queued_user_message_texts(), ["next"]);
    assert!(app.chat_widget.maybe_send_next_queued_input());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn switching_as_a_turn_finishes_keeps_its_queued_side_command() -> Result<()> {
    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let source = server.start_thread(&app.config).await?;
    let parent = source.session.thread_id;
    app.enqueue_primary_thread_session(source.session, source.turns)
        .await?;
    let session = server.start_thread(&app.config).await?.session;
    let destination = session.thread_id;
    let channel = app.ensure_thread_channel(destination);
    channel.store.lock().await.session = Some(session);

    app.handle_thread_event_now(ThreadBufferedEvent::Notification(Box::new(
        turn_started_notification(parent, "turn"),
    )));
    app.chat_widget.queue_user_message_with_options(
        "/side investigate this".into(),
        QueuedInputAction::ParseSlash,
        Vec::new(),
    );
    app.enqueue_thread_notification(
        parent,
        turn_completed_notification(parent, "turn", TurnStatus::Completed),
    )
    .await?;
    for id in [destination, parent] {
        // A StartSide issued by the previous view will expire while it lacks focus.
        while events.try_recv().is_ok() {}
        Box::pin(app.select_agent_thread(&mut tui, &mut server, id)).await?;
        assert_eq!(app.active_thread_id(), Some(id));
    }

    let mut side_prompts = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let AppEvent::ThreadViewEvent { view_id, event } = event
            && let AppEvent::StartSide {
                parent_thread_id,
                user_message: Some(message),
                ..
            } = *event
        {
            assert_eq!(&view_id, app.chat_widget.view_id());
            side_prompts.push((parent_thread_id, message.text));
        }
    }
    assert_eq!(side_prompts, [(parent, "investigate this".to_string())]);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cold_side_capture_includes_earlier_callbacks_and_pages_only_from_its_owner() -> Result<()>
{
    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let parent = ThreadId::new();
    let child = ThreadId::new();
    app.threads
        .side_threads
        .insert(child, SideThreadState::new(parent));
    app.bind_thread_view(Some(parent));
    let sender = app.chat_widget.event_sender().clone();
    let mut later =
        history_cell::AgentMarkdownCell::new("later reply".into(), app.config.cwd.as_path());
    later.completed_item_id = Some("later".into());
    app.transcript_cells.push(Arc::new(later));
    let mut recovered =
        history_cell::AgentMarkdownCell::new("recovered reply".into(), app.config.cwd.as_path());
    recovered.completed_item_id = Some("recovered".into());
    // A SavedChatPrepared completion can win before the ordinary app mailbox drains.
    // Recovery must splice into the outgoing view before its capture barrier.
    sender.send(AppEvent::InsertRecoveredHistoryCell {
        cell: Box::new(recovered),
        order: Arc::new(crate::thread_transcript::RecoveryOrder {
            replies: HashMap::from([("recovered".into(), 0), ("later".into(), 1)]),
            ..Default::default()
        }),
    });
    sender.send(row("earlier callback"));
    let mut command = crate::exec_cell::new_active_exec_command(
        "shell".into(),
        vec!["pwd".into()],
        Vec::new(),
        codex_app_server_protocol::CommandExecutionSource::UserShell,
        /*interaction_input*/ None,
        /*animations_enabled*/ false,
    );
    command.complete_call(
        "shell",
        crate::exec_cell::CommandOutput::new(/*exit_code*/ 0, "/project".into()),
        Duration::ZERO,
    );
    crate::chatwidget::tests::helpers::set_active_cell(&mut app.chat_widget, Box::new(command));
    app.queue_side_capture(child, parent);
    // Match the cold replacement path, which transfers terminal state between editors.
    app.thread_views.detach();
    let replacement = widget(&app, &mut tui);
    app.replace_chat_widget(replacement);
    app.bind_thread_view(Some(child));
    sender.send(row("late callback"));
    app.chat_widget.event_sender().send(row("child"));

    let Some((PassivePane::Resident(view), None)) = app.history_page_target(parent) else {
        panic!("the retiring parent still owns its history page");
    };
    view.transcript_cells
        .insert(0, plain_line_cell("older page"));
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let companion = &app.threads.side_companions[&parent];
    let [page, recovered, later, callback, command] = companion.cells.as_slice() else {
        panic!("expected the page, ordered recovery, callback and completed command");
    };
    assert!(command.as_any().is::<crate::exec_cell::ExecCell>());
    assert_eq!(page.raw_lines(), [Line::from("older page")]);
    assert_eq!(recovered.raw_lines(), [Line::from("recovered reply")]);
    assert_eq!(later.raw_lines(), [Line::from("later reply")]);
    assert_eq!(callback.raw_lines(), [Line::from("earlier callback")]);
    assert_eq!(rows(app.thread_views.current()), ["child"]);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn local_history_reads_keep_their_address_after_switching_backends() -> Result<()> {
    let (mut app, tui, server, mut events) = Box::pin(live_app()).await?;
    let origin = crate::backend_id::BackendId::new();
    let sender = app.app_event_tx.for_widget(Some(origin));
    while events.try_recv().is_ok() {}
    let mut route = |event| {
        sender.send(event);
        app.route_thread_view_event(&tui, &server, events.try_recv().unwrap())
    };
    let id = ThreadId::new();
    let entry = AppEvent::LookupMessageHistoryEntry {
        thread_id: id,
        offset: 3,
        log_id: 7,
    };
    let batch = AppEvent::LookupMessageHistoryBatch {
        thread_id: id,
        cursor: codex_message_history::HistoryBatchCursor::new(/*end_offset*/ 3),
        log_id: 7,
    };
    assert_matches!(route(entry), Some(AppEvent::LookupMessageHistoryEntry {thread_id, ..}) if thread_id == id);
    assert_matches!(route(batch), Some(AppEvent::LookupMessageHistoryBatch {thread_id, ..}) if thread_id == id);
    let interrupt = AppEvent::SubmitThreadOp {
        thread_id: id,
        op: AppCommand::Interrupt,
    };
    assert!(route(interrupt).is_none());
    server.shutdown().await?;
    Ok(())
}
