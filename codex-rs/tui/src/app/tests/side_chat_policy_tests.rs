//! Exercises real app-server side chats, including their policy, titles, and restored transcripts.

#![cfg(test)]

use super::*;
use crate::app::session_lifecycle::ThreadAttachPresentation;
use crate::app_event::AgentsOverviewAction;
use crate::app_server_session::AppServerSessionEvent;
use crate::app_server_session::SideChatStorage;
use crate::sidebar_chooser::side_chat_label;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::json;

/// Captures one real model request and waits until its turn can be inherited by a fork.
pub(super) async fn ask(
    server: &mut AppServerSession,
    model: &wiremock::MockServer,
    thread: ThreadId,
    text: &str,
) -> Result<responses::ResponsesRequest> {
    let mock = responses::mount_sse_once(
        model,
        responses::sse(vec![
            responses::ev_assistant_message("reply", "Answer"),
            responses::ev_completed("done"),
        ]),
    )
    .await;
    let request_id = server.next_request_id();
    let _: TurnStartResponse = server
        .request_handle()
        .request_typed(ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: thread.to_string(),
                input: vec![UserInput::Text {
                    text: text.to_owned(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;
    loop {
        let event = server.next_event().await.expect("connected app-server");
        if let AppServerEvent::ServerNotification(n) = event.event
            && matches!(n.as_ref(), ServerNotification::TurnCompleted(t) if t.thread_id == thread.to_string())
        {
            return Ok(mock.single_request());
        }
    }
}

#[tokio::test]
async fn temporary_side_chat_sends_policy_on_its_first_request() -> Result<()> {
    check_side_chat_first_request(SideChatStorage::Temporary).await
}

#[tokio::test]
async fn saved_side_chats_preserve_the_parent_prefix_and_retire_persistent_mode() -> Result<()> {
    check_side_chat_first_request(SideChatStorage::Attached).await
}

async fn check_side_chat_first_request(storage: SideChatStorage) -> Result<()> {
    let mut app = make_test_app().await;
    let model = responses::start_mock_server().await;
    let mut info = codex_models_manager::model_info::model_info_from_slug("mock-model");
    info.supports_reasoning_effort_updates = true;
    info.use_responses_lite = true;
    info.default_reasoning_level = Some(ReasoningEffortConfig::Low);
    let catalog = app.config.codex_home.as_path().join("catalog.json");
    std::fs::write(&catalog, serde_json::to_vec(&json!({"models": [info]}))?)?;
    app_test_support::MockResponsesConfig::new(&model.uri())
        .with_model("custom/mock-model")
        .with_provider_name("OpenAI")
        .with_provider_config("supports_websockets = false")
        .with_root_config(&format!("model_catalog_json = {catalog:?}"))
        .with_root_config("model_reasoning_effort = 'persistent'")
        .write(&app.config.codex_home)?;
    app.config = app
        .rebuild_config_for_cwd(app.config.cwd.to_path_buf())
        .await?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let started = server.start_thread(&app.config).await?;
    let parent = started.session.thread_id;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.replace_chat_widget_with_app_server_thread(
        &mut tui,
        started,
        ThreadAttachPresentation::SessionLineage,
        /*initial_user_message*/ None,
    )
    .await?;
    let parent_request = ask(&mut server, &model, parent, "Parent question").await?;
    assert!(
        parent_request
            .message_input_texts("developer")
            .iter()
            .any(|text| text.starts_with("<persistent_mode>"))
    );

    assert_eq!(
        parent_request.body_json()["reasoning"]["effort"],
        "disabled"
    );
    let fork = server
        .sidebar_fork(
            app.local_settings.clone(),
            app.side_fork_config(),
            /*parent_permissions*/ None,
            parent,
            /*profile*/ None,
            storage,
        )
        .await?;
    assert_eq!(fork.storage, storage);
    fork.boundary.expect("side-chat context injection");
    assert_eq!(fork.thread.session.reasoning_effort, None);
    let child = ask(
        &mut server,
        &model,
        fork.thread.session.thread_id,
        "Side question",
    )
    .await?;
    assert_eq!(child.body_json()["reasoning"]["effort"], "disabled");
    assert!(child.input().starts_with(&parent_request.input()));
    assert_eq!(
        child.inputs_of_type("configuration_update"),
        vec![json!({"type": "configuration_update", "reasoning": {"effort": "low"}})]
    );
    let instructions = child.message_input_texts("developer");
    assert!(instructions.iter().any(|text| {
        text.contains("The previously provided persistent-mode instructions no longer apply.")
    }));
    let policy = instructions
        .iter()
        .find(|text| text.contains("<side_conversation>"))
        .expect("first child request must contain the side-chat developer policy");
    if storage == SideChatStorage::Temporary {
        assert!(policy.contains("Scheduled updates"));
        assert!(policy.contains("main conversation without calling create_worktree"));
    }
    assert!(
        child
            .message_input_texts("user")
            .iter()
            .any(|text| text.starts_with("Side conversation boundary."))
    );

    // A resumed parent can have no saved effort even when config.toml selects Persistent.
    app.chat_widget.set_reasoning_effort(/*effort*/ None);
    let unset = server
        .sidebar_fork(
            app.local_settings.clone(),
            app.side_fork_config(),
            /*parent_permissions*/ None,
            parent,
            /*profile*/ None,
            storage,
        )
        .await?;
    assert_eq!(unset.thread.session.reasoning_effort, None);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn temporary_side_archive_warns_about_queued_input_and_keeps_chat_on_failure() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let primary = server.start_thread(&app.config).await?;
    let parent = primary.session.thread_id;
    app.enqueue_primary_thread_session(primary.session, primary.turns)
        .await?;
    // The client still has the tab, but the server cannot interrupt this thread.
    let child = ThreadId::new();
    let channel = ThreadEventChannel::new(/*capacity*/ 1);
    channel.store.lock().await.set_session(
        test_thread_session(child, app.config.cwd.to_path_buf()),
        Vec::new(),
    );
    app.threads.thread_event_channels.insert(child, channel);
    app.threads
        .side_threads
        .insert(child, SideThreadState::new(parent));
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.select_agent_thread(&mut tui, &mut server, child)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    app.chat_widget
        .set_queue_autosend_suppressed(/*suppressed*/ true);
    assert!(app.chat_widget.queue_user_message_with_options(
        "queued follow-up".into(),
        crate::bottom_pane::QueuedInputAction::Plain,
        Vec::new(),
    ));
    app.chat_widget.insert_str("/archive");
    boxed_future!(app.handle_tui_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyCode::Enter.into())
    ))
    .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    // Isolate the wrapped warning from the queued message behind the dialog.
    let dialog = app.chat_widget.centered_dialog().expect("archive dialog");
    let area = Rect::new(
        /*x*/ 0,
        /*y*/ 0,
        /*width*/ 80,
        dialog.desired_height(/*width*/ 80),
    );
    let mut buffer = Buffer::empty(area);
    dialog.render(area, &mut buffer);
    let warning = buffer_text(&buffer)
        .lines()
        .map(str::trim)
        .skip_while(|line| !line.starts_with("This will "))
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    insta::assert_snapshot!(warning, @"This will discard unsent input and lose this temporary chat’s history.");
    app.chat_widget.handle_key_event(KeyCode::Down.into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    loop {
        let event = time::timeout(Duration::from_secs(/*secs*/ 5), events.recv())
            .await?
            .expect("cleanup result");
        let finished =
            matches!(&event, AppEvent::SideChatRemovalFinished { target, .. } if *target == child);
        if let AppEvent::SideChatRemovalFinished { result, .. } = &event {
            assert!(result.as_ref().unwrap_err().contains("Failed to interrupt"));
        }
        boxed_future!(app.handle_event(&mut tui, &mut server, event)).await?;
        if finished {
            break;
        }
    }
    assert_eq!(app.current_displayed_thread_id(), Some(parent));
    assert!(app.threads.side_threads[&child].close_request.is_none());
    assert!(!app.threads.abandoned_side_threads.contains(&child));
    assert!(
        app.threads.thread_event_channels[&child]
            .store
            .lock()
            .await
            .input_state
            .as_ref()
            .unwrap()
            .has_unsent_input()
    );
    app.select_agent_thread(&mut tui, &mut server, child)
        .await?;
    assert_eq!(app.current_displayed_thread_id(), Some(child));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_side_chat_title_uses_only_its_first_direct_input() -> Result<()> {
    let question = "Why is CI failing on Windows?";
    let pixel = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
    let image = crate::chatwidget::UserMessage {
        remote_image_urls: vec![pixel.into()],
        .."".into()
    };
    let mut labels = Vec::new();
    for message in [question.into(), image] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let model = responses::start_mock_server().await;
        app_test_support::MockResponsesConfig::new(&model.uri())
            .enable_feature(Feature::TuiWorkspace)
            .write(&app.config.codex_home)?;
        app.config = app
            .rebuild_config_for_cwd(app.config.cwd.to_path_buf())
            .await?;
        let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
        let started = server.start_thread(&app.config).await?;
        let parent = started.session.thread_id;
        ask(&mut server, &model, parent, "Prepare a release").await?;
        server
            .thread_set_name(parent, "Release plan".into())
            .await?;
        app.enqueue_primary_thread_session(started.session, started.turns)
            .await?;
        enable_side_retention(&mut app)?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_owned_screen(/*owned*/ true)?;
        let title_prompt = crate::app::thread_title::thread_title_prompt(question);
        responses::mount_response_handler(&model, move |request| {
            let answer = if request.message_input_texts("user").contains(&title_prompt) {
                r#"{"title":"Windows CI failure"}"#
            } else {
                "Answer"
            };
            responses::sse_response(responses::sse(vec![
                responses::ev_assistant_message("reply", answer),
                responses::ev_completed("done"),
            ]))
        })
        .await;
        Box::pin(app.handle_start_side(
            &mut tui,
            &mut server,
            parent,
            Some(message),
            crate::app_event::SideStartMode::New,
        ))
        .await?;

        time::timeout(Duration::from_secs(15), async {
            let mut child_finished = false;
            while !child_finished || !app.threads.pending_thread_titles.is_empty() {
                tokio::select! {
                    Some(event) = events.recv() => {
                        boxed_future!(app.handle_event(&mut tui, &mut server, event)).await?;
                    }
                    Some(event) = server.next_event() => {
                        if let AppServerEvent::ServerNotification(n) = &event.event
                            && let ServerNotification::TurnCompleted(turn) = n.as_ref()
                            && app.side_thread_for_parent(parent)
                                .is_some_and(|id| id.to_string() == turn.thread_id)
                        {
                            child_finished = true;
                        }
                        app.handle_backend_event(&server, event).await;
                    }
                }
            }
            Ok::<_, color_eyre::Report>(())
        })
        .await??;
        let saved = server
            .list_saved_side_chats(parent, app.config.codex_home.as_path())
            .await?;
        let [child] = saved.as_slice() else {
            panic!("expected one saved side chat")
        };
        assert!(!server.side_chat_fork_names.contains_key(&child.id));
        labels.push(side_chat_label(child).unwrap().to_owned());
        let parent = server.thread_read(parent, /*include_turns*/ false).await?;
        assert_eq!(parent.name.as_deref(), Some("Release plan"));
        server.shutdown().await?;
    }
    insta::assert_snapshot!(labels.join("\n"), @r"
    Windows CI failure
    [Image]
    ");
    Ok(())
}

async fn saved_chat_parent(
    app: &mut App,
    tui: &crate::tui::Tui,
) -> Result<(AppServerSession, wiremock::MockServer, ThreadId)> {
    let model = responses::start_mock_server().await;
    app_test_support::MockResponsesConfig::new(&model.uri())
        .enable_feature(Feature::TuiWorkspace)
        .write(&app.config.codex_home)?;
    app.config = app
        .rebuild_config_for_cwd(app.config.cwd.to_path_buf())
        .await?;
    app.local_settings = app.local_settings.clone().for_tui(tui);
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    app.bind_test_backend(server.backend_id());
    let parent = server.start_thread(&app.config).await?.session.thread_id;
    ask(&mut server, &model, parent, "Main-only prompt").await?;
    server.thread_set_name(parent, "Main plan".into()).await?;
    Ok((server, model, parent))
}

async fn fork_saved_chat(
    app: &App,
    server: &mut AppServerSession,
    parent: ThreadId,
) -> Result<ThreadId> {
    let fork = server
        .sidebar_fork(
            app.local_settings.clone(),
            app.config.clone(),
            /*parent_permissions*/ None,
            parent,
            /*profile*/ None,
            SideChatStorage::Attached,
        )
        .await?;
    fork.boundary.expect("saved side chat");
    Ok(fork.thread.session.thread_id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parked_side_chat_finishes_on_its_original_backend() -> Result<()> {
    check_background_side_chat(SideDeparture::Parent).await?;
    check_background_side_chat(SideDeparture::ParkedFork).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lagged_side_chat_buffers_updates_without_changing_the_detached_editor() -> Result<()> {
    check_background_side_chat(SideDeparture::Lagged).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_side_history_page_survives_another_backends_reconnect() -> Result<()> {
    check_background_side_chat(SideDeparture::Reconnected).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_a_selected_side_for_another_root_preserves_its_editor() -> Result<()> {
    check_background_side_chat(SideDeparture::Child).await
}

enum SideDeparture {
    ParkedFork,
    Parent,
    Child,
    Lagged,
    Reconnected,
}

async fn check_background_side_chat(departure: SideDeparture) -> Result<()> {
    use crate::app::backend_sessions::BackendSessions;

    let parked = matches!(departure, SideDeparture::ParkedFork);
    let reconnected = matches!(departure, SideDeparture::Reconnected);
    let lagged = matches!(departure, SideDeparture::Lagged);
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let (other, model, destination) = Box::pin(saved_chat_parent(&mut app, &tui)).await?;
    let mut source = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let owner = source.backend_id();
    let other_owner = other.backend_id();
    app.bind_test_backend(owner);
    app.backend_registry.connect(&source);
    app.backend_registry.connect(&other);
    let started = source.start_thread(&app.config).await?;
    let parent = started.session.thread_id;
    ask(&mut source, &model, parent, "Parent").await?;
    app.claim_thread_owner(owner.thread(parent))?;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    enable_side_retention(&mut app)?;
    if reconnected {
        // Fork in inline mode for a temporary child with no persisted history.
        tui.set_owned_screen(/*owned*/ false)?;
    }
    Box::pin(app.handle_start_side(
        &mut tui,
        &mut source,
        parent,
        /*user_message*/ None,
        crate::app_event::SideStartMode::New,
    ))
    .await?;
    while app.side_thread_for_parent(parent).is_none() {
        let event = time::timeout(Duration::from_secs(5), events.recv())
            .await?
            .expect("side creation");
        if parked && matches!(event, AppEvent::SideCreated { .. }) {
            app.bind_test_backend(other_owner);
            let mut old = source.request_view();
            app.install_reconnected_session(&mut old, source, /*archived_thread*/ None)
                .await;
            source = old;
            app.bind_test_backend(owner);
            app.recover_parked_fork(parent).await;
            boxed_future!(app.handle_event(&mut tui, &mut source, event)).await?;
            let child = app.side_thread_for_parent(parent).expect("recovered side");
            assert_eq!(app.active_thread_id(), Some(parent));
            assert!(app.should_attach_live_thread_for_selection(child));
            app.step_sidebar_tab(&mut tui, &mut source, /*step*/ 1)
                .await?;
            assert!(!app.should_attach_live_thread_for_selection(child));
            break;
        }
        boxed_future!(app.handle_event(&mut tui, &mut source, event)).await?;
    }
    let child = app.side_thread_for_parent(parent).unwrap();
    drain_app_events(&mut app, &mut tui, &mut source, &mut events).await?;
    app.chat_widget.insert_str("side draft");
    let original = app.chat_widget.event_sender().clone();
    if reconnected {
        assert_eq!(
            app.threads.side_threads[&child].storage,
            SideChatStorage::Temporary
        );
        tui.set_owned_screen(/*owned*/ true)?;
    }
    // Give the short side transcript an older cursor and hold its reply across the switch.
    let history = codex_app_server_protocol::ThreadRevertResponse {
        thread: source.thread_read(child, /*include_turns*/ false).await?,
        turns_backwards_cursor: None,
        items_backwards_cursor: Some("older".to_string()),
    };
    source
        .refresh_reverted_history(child, &history, &mut [])
        .await?;
    let completed = {
        let mut store = app.threads.thread_event_channels[&child].store.lock().await;
        let older = test_turn("older-turn", TurnStatus::Completed, Vec::new());
        store.turns.insert(/*index*/ 0, older);
        store.recap_progress().completed_turns
    };
    let entry = serde_json::from_value(serde_json::json!({
        "turnId":"older-turn",
        "item":{"type":"agentMessage","id":"older-item","text":"Earlier side reply"}
    }))?;
    let page = AppEvent::OlderThreadHistoryLoaded {
        key: owner.thread(child),
        cursor: source.begin_older_history_page(child).unwrap(),
        result: Ok(codex_app_server_protocol::ThreadItemsListResponse {
            data: vec![entry],
            next_cursor: None,
            backwards_cursor: None,
        }),
    };
    if !matches!(departure, SideDeparture::Child) {
        app.select_agent_thread(&mut tui, &mut source, parent)
            .await?;
        drain_app_events(&mut app, &mut tui, &mut source, &mut events).await?;
    }
    app.enqueue_thread_notification(child, turn_started_notification(child, "side-turn"))
        .await?;
    app.drain_active_thread_events(&mut tui).await?;

    let target = |backend_id, thread_id| crate::resume_picker::SessionTarget {
        backend_id,
        thread_id,
        path: None,
        cwd: None,
        history_mode: None,
    };
    let mut backends = BackendSessions::from_initial(source, vec![other]);
    backends
        .settings
        .insert(other_owner, app.backend_settings());
    app.resume_backend_session(&mut tui, &mut backends, target(other_owner, destination))
        .await?;
    assert_eq!(app.current_displayed_thread_id(), Some(destination));
    let callback = |text: &str| {
        original.send(AppEvent::InsertHistoryCell(Box::new(
            crate::history_cell::PlainHistoryCell::new(vec![text.to_owned().into()]),
        )));
    };
    if reconnected {
        callback("Queued side callback");
        app.rotate_event_receiver(&mut events);
        let view = app.thread_views.get(owner.thread(child)).unwrap();
        assert!(view.chat_widget.is_agent_turn_running());
        app.threads.thread_event_channels[&child]
            .store
            .lock()
            .await
            .capacity = 1;
        callback("Late side callback");
    }
    let slot = backends.slot(owner).unwrap();
    let source = backends.session_at(slot);
    let gap = lagged.then_some(AppServerEvent::Lagged { skipped: 1 });
    let apps = matches!(departure, SideDeparture::Parent).then(|| {
        AppServerEvent::ServerNotification(Box::new(ServerNotification::AppListUpdated(
            codex_app_server_protocol::AppListUpdatedNotification { data: vec![] },
        )))
    });
    let notifications = [
        agent_message_delta_notification(child, "side-turn", "reply", "Side answer\n"),
        turn_completed_notification(child, "side-turn", TurnStatus::Completed),
    ]
    .map(|notification| AppServerEvent::ServerNotification(Box::new(notification)));
    for event in gap.into_iter().chain(apps).chain(notifications) {
        app.handle_polled_backend_event(
            source,
            AppServerSessionEvent {
                backend_id: owner,
                event,
            },
        )
        .await;
    }
    let source = backends.session_at_mut(slot);
    app.reconnect.offline = reconnected;
    Box::pin(app.handle_event(&mut tui, source, page)).await?;
    app.reconnect.offline = false;
    assert!(source.pending_older_history_cursor(child).is_none());
    if lagged {
        assert!(source.take_deferred_history_page(child).is_none());
    }
    let other = backends.session_at_mut(backends.registered_slot(app.selected_backend_id()));
    drain_app_events(&mut app, &mut tui, other, &mut events).await?;
    let answers = |view: &ThreadView, text: &str| {
        view.transcript_cells
            .iter()
            .flat_map(|cell| cell.raw_lines())
            .filter(|line| line.to_string().contains(text))
            .count()
    };
    assert_eq!(answers(&app, "Side answer"), 0);
    assert_eq!(answers(&app, "Earlier side reply"), 0);
    let channel = &app.threads.thread_event_channels[&child];
    {
        let store = channel.store.lock().await;
        assert_eq!(store.active_turn_id(), None);
        assert_eq!(store.recap_progress().completed_turns, completed + 1);
    }
    let view = app.thread_views.get(owner.thread(child)).unwrap();
    assert!(!view.chat_widget.is_agent_turn_running());
    if lagged {
        assert!(!view.receives_from(&channel.store));
        assert_eq!(answers(view, "Side answer"), 0);
        backends.shutdown().await?;
        return Ok(());
    }

    assert_eq!(answers(view, "Side answer"), 1);
    app.resume_backend_session(&mut tui, &mut backends, target(owner, parent))
        .await?;
    let source = backends.session_at_mut(slot);
    drain_app_events(&mut app, &mut tui, source, &mut events).await?;
    assert_eq!(app.current_displayed_thread_id(), Some(parent));
    assert_eq!(
        answers(app.view_for_thread(child).unwrap(), "Earlier side reply"),
        1
    );
    assert!(!source.has_older_history(child));
    app.select_agent_thread(&mut tui, source, child).await?;
    drain_app_events(&mut app, &mut tui, source, &mut events).await?;
    assert_eq!(app.current_displayed_thread_id(), Some(child));
    assert_eq!(answers(&app, "Side answer"), 1);
    assert_eq!(app.chat_widget.view_id(), original.view_id());
    if reconnected {
        let callbacks = app
            .transcript_cells
            .iter()
            .flat_map(|cell| cell.raw_lines())
            .map(|line| line.to_string())
            .filter(|line| line.contains("side callback"))
            .collect::<Vec<_>>();
        assert_eq!(callbacks, ["Queued side callback", "Late side callback"]);
    }
    assert_eq!(answers(&app, "Earlier side reply"), 1);
    assert!(!source.has_older_history(child));
    assert_eq!(app.chat_widget.composer_text_with_pending(), "side draft");
    assert!(!app.chat_widget.is_agent_turn_running());
    backends.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn reopening_a_saved_side_chat_restores_search_only_on_cold_resume() -> Result<()> {
    use super::session_lifecycle_requests::recorded_params;
    use super::session_lifecycle_requests::start_recording_app_server;
    use crate::app_server_session::ResumeModelSettings;

    let mut app = make_test_app().await;
    app.cli_kv_overrides
        .push(("web_search".into(), "live".into()));
    let tui = crate::tui::test_support::make_test_tui()?;
    let (mut original, model, parent) = Box::pin(saved_chat_parent(&mut app, &tui)).await?;
    let child = fork_saved_chat(&app, &mut original, parent).await?;
    ask(&mut original, &model, child, "Side question").await?;
    original.shutdown().await?;

    let (mut server, requests, proxy) = Box::pin(start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    ))
    .await?;
    // Reopen the saved side chat, then return to the offscreen main conversation.
    Box::pin(server.resume_thread(
        &app.local_settings,
        app.config.clone(),
        child,
        ResumeModelSettings::PreserveSideConversation,
    ))
    .await?;
    app.bind_task_root(parent);
    app.threads.side_threads.insert(
        child,
        SideThreadState {
            storage: SideChatStorage::Attached,
            ..SideThreadState::new(parent)
        },
    );
    for thread_id in [parent, child] {
        app.ensure_thread_channel(thread_id).mark_replay_only();
        assert!(Box::pin(app.attach_live_thread_for_selection(&mut server, thread_id)).await?);
    }
    let resumes = recorded_params(&requests, "thread/resume");
    let live = serde_json::json!({"web_search": "live"});
    assert_eq!(
        resumes
            .iter()
            .map(|params| params["config"].clone())
            .collect::<Vec<_>>(),
        vec![live.clone(), live, serde_json::Value::Null],
    );
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn pending_scrollback_switch_keeps_pasted_input_in_the_source_draft() -> Result<()> {
    let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (mut server, _model, parent) = Box::pin(saved_chat_parent(&mut app, &tui)).await?;
    let child = fork_saved_chat(&app, &mut server, parent).await?;
    app.bind_thread_view(Some(parent));
    app.configure_test_thread_quiet(parent);
    while ops.try_recv().is_ok() {}

    let draft = "Check the build";
    let cycle = TuiEvent::Key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL));
    let enter = TuiEvent::Key(KeyCode::Enter.into());
    for event in [cycle, TuiEvent::Paste(draft.into()), enter.clone()] {
        boxed_future!(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    let size = Size::new(/*width*/ 48, /*height*/ 12);
    let discovering = side_frame(&mut app, &mut tui, size)?;

    // Apply the list, but hold the attachment completion until after Esc.
    while app.sidebar().unwrap().discovery.request().is_some() {
        let event = events.recv().await.expect("saved chat list");
        boxed_future!(app.handle_event(&mut tui, &mut server, event)).await?;
    }
    assert_eq!(
        app.sidebar()
            .unwrap()
            .opening
            .as_ref()
            .unwrap()
            .target
            .child,
        child
    );
    for key in [KeyCode::Enter, KeyCode::Tab] {
        boxed_future!(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key.into())))
            .await?;
    }
    assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    assert!(
        !std::iter::from_fn(|| ops.try_recv().ok()).any(|op| matches!(op, Op::UserTurn { .. }))
    );
    let attaching = side_frame(&mut app, &mut tui, size)?;
    assert_eq!(discovering, attaching);
    insta::assert_snapshot!(normalize_snapshot_paths(attaching.trim()), @"
    › Check the build

      gpt-test default · /tmp/project
      Switching chats… · esc to cancel
    ");

    boxed_future!(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
        .await?;
    loop {
        let event = app
            .saved_openings
            .next_event(&mut events)
            .await
            .expect("prepared chat");
        let prepared = matches!(event, AppEvent::SavedChatPrepared { .. });
        boxed_future!(app.handle_event(&mut tui, &mut server, event)).await?;
        if prepared {
            break;
        }
    }
    assert_eq!(app.current_displayed_thread_id(), Some(parent));
    assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    boxed_future!(app.handle_tui_event(&mut tui, &mut server, enter)).await?;
    assert!(matches!(ops.try_recv()?, Op::UserTurn { .. }));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn scrollback_cycles_saved_side_chats_after_resume() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (mut server, model, parent) = Box::pin(saved_chat_parent(&mut app, &tui)).await?;
    let mut children = Vec::new();
    let chats = [
        ("Build checks", "First side prompt"),
        ("Release notes", "Second side prompt"),
    ];
    for (title, prompt) in chats {
        let child = fork_saved_chat(&app, &mut server, parent).await?;
        ask(&mut server, &model, child, prompt).await?;
        server.thread_set_name(child, title.into()).await?;
        children.push(child);
    }
    server.shutdown().await?;

    let cycle = TuiEvent::Key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL));
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    app.bind_test_backend(server.backend_id());
    let resumed = server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            parent,
            crate::app_server_session::ResumeModelSettings::PreserveExistingThread,
        )
        .await?;
    app.enqueue_primary_thread_session(resumed.session, resumed.turns)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;

    app.config.features.enable(Feature::TuiDots)?;
    app.threads.dots.memberships.insert(parent, "room".into());
    let unarchive = || {
        AppServerEvent::ServerNotification(Box::new(ServerNotification::ThreadUnarchived(
            codex_app_server_protocol::ThreadUnarchivedNotification {
                thread_id: children[0].to_string(),
            },
        )))
    };

    // Join the initial list. A change on a parked backend retires that request.
    app.refresh_saved_chats(&server, parent);
    let stale = app.sidebar().unwrap().discovery.request().unwrap();
    boxed_future!(app.handle_tui_event(&mut tui, &mut server, cycle.clone())).await?;
    assert!(app.chat_widget.opening_dot.is_none());
    assert_eq!(app.sidebar().unwrap().discovery.request(), Some(stale));
    assert_eq!(app.current_displayed_thread_id(), Some(parent));
    app.bind_test_backend(crate::backend_id::BackendId::new());
    app.handle_polled_backend_event(
        &server,
        AppServerSessionEvent {
            backend_id: server.backend_id(),
            event: unarchive(),
        },
    )
    .await;
    assert_eq!(app.sidebar().unwrap().discovery.request(), None);

    // On the displayed backend the same change retries the cycle. Esc cancels it.
    app.bind_test_backend(server.backend_id());
    boxed_future!(app.handle_tui_event(&mut tui, &mut server, cycle.clone())).await?;
    let stale = app.sidebar().unwrap().discovery.request().unwrap();
    app.handle_app_server_event(&server, unarchive()).await;
    assert_ne!(app.sidebar().unwrap().discovery.request(), Some(stale));
    assert!(matches!(
        app.sidebar().unwrap().discovery,
        crate::sidebar_chooser::Discovery::Loading { cycle: true, .. }
    ));
    boxed_future!(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
        .await?;
    while app.sidebar().unwrap().discovery.request().is_some() {
        let event = events
            .recv()
            .await
            .expect("replacement saved side chat list");
        boxed_future!(app.handle_event(&mut tui, &mut server, event)).await?;
    }
    assert_eq!(app.current_displayed_thread_id(), Some(parent));
    assert!(app.sidebar().unwrap().opening.is_none());

    // A new fork from another client must enter the next cycle without a notification.
    let mut other_client = server.request_view();
    let empty = fork_saved_chat(&app, &mut other_client, parent).await?;
    let mut footers = Vec::new();
    let draft = "Main draft";
    for (expected, details) in children
        .into_iter()
        .zip(chats.map(Some))
        .chain([(empty, None)])
    {
        let origin = app.current_displayed_thread_id();
        boxed_future!(app.handle_tui_event(&mut tui, &mut server, cycle.clone())).await?;
        assert_eq!(app.current_displayed_thread_id(), origin);
        if origin == Some(parent) {
            boxed_future!(app.handle_tui_event(
                &mut tui,
                &mut server,
                TuiEvent::Paste(draft.into())
            ))
            .await?;
        }
        while app.current_displayed_thread_id() != Some(expected) {
            let event = time::timeout(
                Duration::from_secs(15),
                app.saved_openings.next_event(&mut events),
            )
            .await?
            .expect("saved side chat response");
            boxed_future!(app.handle_event(&mut tui, &mut server, event)).await?;
        }
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        assert!(app.chat_widget.composer_text_with_pending().is_empty());
        if let Some((title, prompt)) = details {
            assert_eq!(app.chat_widget.thread_name().as_deref(), Some(title));
            let transcript = app
                .transcript_cells
                .iter()
                .flat_map(|cell| cell.display_lines(/*width*/ 100))
                .map(|row| row.to_string())
                .collect::<String>();
            assert!(transcript.contains(prompt) && !transcript.contains("Main-only prompt"));
            // The second chat has a draft, so Ctrl+C would clear it instead of leaving.
            if !footers.is_empty() {
                app.chat_widget.insert_str("draft");
            }
            let footer = render_bottom_popup(&app.chat_widget, /*width*/ 120);
            let (_, side_footer) = footer.split_once("Side ").expect("side chat footer");
            footers.push(side_footer.lines().next().unwrap().trim().to_string());
        }
    }
    // An explicit rename supersedes the inherited title even if the text matches.
    assert_eq!(
        server.side_chat_fork_names[&empty].as_deref(),
        Some("Main plan")
    );
    other_client
        .thread_set_name(empty, "Main plan".into())
        .await?;
    time::timeout(Duration::from_secs(15), async {
        while server.side_chat_fork_names.contains_key(&empty) {
            server.next_event().await.expect("rename notification");
        }
    })
    .await?;
    boxed_future!(app.handle_tui_event(&mut tui, &mut server, cycle.clone())).await?;
    let id = app
        .chat_widget
        .opening_dot
        .as_ref()
        .expect("cycle to Dot")
        .generation;
    boxed_future!(app.handle_dot(
        &mut tui,
        &mut server,
        crate::dot::Event::Loaded(id, Ok(None))
    ))
    .await?;
    assert_eq!(app.current_displayed_thread_id(), Some(parent));
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    assert!(!tui.is_alt_screen_active());
    insta::assert_snapshot!(footers.join("\n"), @"
    1/3 from main · ⌃/ to cycle · ⌃c to stop & leave
    2/3 from main · ⌃/ to cycle
    ");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn overview_delete_removes_only_verified_saved_side_chats() -> Result<()> {
    let mut app = make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.pause_events();
    let (mut server, _model, parent) = Box::pin(saved_chat_parent(&mut app, &tui)).await?;
    let saved = fork_saved_chat(&app, &mut server, parent).await?;
    let delete = || AppEvent::RunAgentsOverviewAction {
        thread_id: parent,
        action: AgentsOverviewAction::Delete,
    };
    for attach_to_source in [true, false] {
        let other: codex_app_server_protocol::ThreadForkResponse = server
            .request_handle()
            .request_typed(ClientRequest::ThreadFork {
                request_id: server.next_request_id(),
                params: codex_app_server_protocol::ThreadForkParams {
                    thread_id: parent.to_string(),
                    attach_to_source,
                    exclude_turns: true,
                    ..Default::default()
                },
            })
            .await?;
        let other = ThreadId::from_string(&other.thread.id)?;
        Box::pin(app.handle_event(&mut tui, &mut server, delete())).await?;
        for id in [parent, saved, other] {
            server.thread_read(id, /*include_turns*/ false).await?;
        }
        server.thread_delete(other).await?;
    }

    Box::pin(app.handle_event(&mut tui, &mut server, delete())).await?;
    for id in [parent, saved] {
        let error = server
            .thread_read(id, /*include_turns*/ false)
            .await
            .expect_err("deleted thread");
        assert!(format!("{error:#}").contains(&format!("thread not loaded: {id}")));
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reselecting_a_rebound_side_chat_restores_evicted_history() -> Result<()> {
    use crate::app_server_session::ResumeModelSettings;

    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let (mut server, model, parent) = Box::pin(saved_chat_parent(&mut app, &tui)).await?;
    app.bind_test_backend(server.backend_id());
    let started = server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            parent,
            ResumeModelSettings::PreserveExistingThread,
        )
        .await?;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    enable_side_retention(&mut app)?;
    let child = fork_saved_chat(&app, &mut server, parent).await?;
    app.threads.side_threads.insert(
        child,
        SideThreadState {
            storage: SideChatStorage::Attached,
            ..SideThreadState::new(parent)
        },
    );
    app.ensure_thread_channel(child).mark_replay_only();
    app.select_agent_thread(&mut tui, &mut server, child)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    app.chat_widget.insert_str("side draft");
    app.select_agent_thread(&mut tui, &mut server, parent)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;

    // The server retains the completed answer after the final event evicts its delta.
    ask(&mut server, &model, child, "Saved side question").await?;
    app.threads.thread_event_channels[&child]
        .store
        .lock()
        .await
        .capacity = 1;
    for notification in [
        turn_started_notification(child, "turn"),
        agent_message_delta_notification(child, "turn", "reply", "Answer\n"),
        turn_completed_notification(child, "turn", TurnStatus::Completed),
    ] {
        app.enqueue_thread_notification(child, notification).await?;
    }
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let transcript = |view: &ThreadView| {
        view.transcript_cells
            .iter()
            .flat_map(|cell| cell.raw_lines())
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(
        app.threads.thread_event_channels[&child]
            .store
            .lock()
            .await
            .buffer_truncated
    );
    assert!(transcript(app.view_for_thread(child).unwrap()).contains("Answer"));
    app.rotate_event_receiver(&mut events);
    assert!(!app.should_attach_live_thread_for_selection(child));
    assert!(!app.can_select_resident_view(child));

    app.select_agent_thread(&mut tui, &mut server, child)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let text = transcript(&app);
    assert_eq!(app.current_displayed_thread_id(), Some(child));
    assert_eq!(app.chat_widget.composer_text_with_pending(), "side draft");
    assert_eq!(text.matches("Answer").count(), 1, "{text}");
    assert!(text.contains("Saved side question"), "{text}");
    assert!(!text.contains("Main-only prompt"), "{text}");
    server.shutdown().await?;
    Ok(())
}
