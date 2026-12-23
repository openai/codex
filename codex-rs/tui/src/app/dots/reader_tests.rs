#![cfg(test)]

use super::directory_tests::next_directory_event;
use super::*;
use crate::app::test_support::make_test_app;
use crate::chatwidget::tests::helpers::render_bottom_popup;
use crate::dot::live::AddedMessage;
use crate::dot::live::Batch;
use crate::dot::live::Update;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::AccountUpdateReason;
use codex_app_server_protocol::AccountUpdatedNotification;
use codex_app_server_protocol::AuthMode;
use codex_app_server_protocol::ServerNotification;
use pretty_assertions::assert_eq;

/// Prefer the panel row when a message is visible in both the room and Replies.
pub(super) fn locate(view: &str, label: &str) -> (u16, u16) {
    view.lines()
        .enumerate()
        .filter_map(|(row, line)| {
            let (prefix, _) = line.split_once(label)?;
            Some((prefix.chars().count() as u16, row as u16))
        })
        .last()
        .expect("frame contains fixture text")
}

#[tokio::test]
async fn looking_up_new_dot_tasks_does_not_postpone_refreshing_known_tasks() -> Result<()> {
    let mut app = make_test_app().await;
    let (mut server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    install_fixture_dot(&mut app, &mut tui, client);

    let known = ThreadId::new();
    let new = ThreadId::new();
    let room = app.threads.dots.room.as_mut().unwrap();
    room.links.resolved.insert(
        known,
        crate::dot::session::Link {
            id: known,
            title: "Existing task".into(),
            state: "Running",
        },
    );
    for id in [known, new] {
        room.messages
            .push(Arc::new(serde_json::from_value(serde_json::json!({
                "id": id.to_string(),
                "created_at": chrono::Utc::now(),
                "role": "user",
                "account_user_id": "dot-member",
                "content": { "attachments": [{"type": "thread", "thread_id": id.to_string()}] },
            }))?));
    }
    let last_refresh = Instant::now();
    room.links.last_refresh = Some(last_refresh);
    app.resolve_dot_links(&server);
    loop {
        if let AppEvent::Dot(event @ Event::Links(..)) =
            tokio::time::timeout(Duration::from_secs(10), events.recv())
                .await?
                .expect("task lookup result")
        {
            Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
            break;
        }
    }
    let room = app.threads.dots.room.as_mut().unwrap();
    assert!(room.links.resolved.contains_key(&new));
    assert_eq!(room.links.resolved[&known].state, "Running");
    assert_eq!(room.links.last_refresh, Some(last_refresh));

    room.links.last_refresh = Some(last_refresh - Duration::from_secs(30));
    app.resolve_dot_links(&server);
    loop {
        if let AppEvent::Dot(Event::Links(_, _, links)) =
            tokio::time::timeout(Duration::from_secs(10), events.recv())
                .await?
                .expect("full task refresh result")
        {
            assert_eq!(
                links
                    .into_iter()
                    .map(|link| link.id)
                    .collect::<HashSet<_>>(),
                HashSet::from([known, new]),
            );
            break;
        }
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn closing_dot_cancels_task_status_lookups() -> Result<()> {
    let mut app = make_test_app().await;
    let (mut server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    install_fixture_dot(&mut app, &mut tui, client);
    let (mut cancelled, hold) = tokio::sync::oneshot::channel::<()>();
    let job = AbortOnDropHandle::new(tokio::spawn(async move {
        let _ = hold.await;
    }));
    let room = app.threads.dots.room.as_mut().unwrap();
    let generation = room.generation;
    let lookup = Uuid::new_v4();
    room.links.job = Some((lookup, job));
    app.leave_dot(&mut tui, &mut server, /*close*/ true).await?;
    cancelled.closed().await;

    // A result already queued at close cannot repopulate the cache.
    Box::pin(app.handle_dot(
        &mut tui,
        &mut server,
        Event::Links(
            generation,
            lookup,
            vec![crate::dot::session::Link {
                id: ThreadId::new(),
                title: "Closed task".into(),
                state: "Done",
            }],
        ),
    ))
    .await?;
    let room = app.threads.dots.room_by_id("dot").unwrap();
    assert!(room.links.job.is_none());
    assert!(room.links.resolved.is_empty());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn dot_reader_searches_and_jumps_to_a_reply_outside_room_history() -> Result<()> {
    use crate::dot::MessageAction;
    use crate::pager_overlay::TranscriptHistoryState;
    use serde_json::json;

    let mut app = make_test_app().await;
    let (mut server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    install_fixture_dot(&mut app, &mut tui, client);
    app.chat_widget.apply_external_edit("unfinished".into());
    let task = ThreadId::new();
    let mut older = json!({
        "id":"older", "role":"user", "account_user_id":"dot-member",
        "reply_root_message_id":"root", "created_at":"2026-10-24T00:01:00Z",
        "content":{"text":"Here is the task.","attachments":[{"type":"thread","thread_id":task}]}
    });
    let recent = json!({
        "id":"recent", "role":"user", "account_user_id":"viewer",
        "reply_root_message_id":"root", "created_at":"2026-10-24T00:02:00Z",
        "content":{"text":"Where is the task?"}
    });
    let room = app.threads.dots.room.as_mut().unwrap();
    let generation = room.generation;
    room.append_new_messages([serde_json::from_value(recent.clone())?]);
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    app.overlay = Some(app.new_transcript_reader(&tui, app.transcript_cells.clone()));
    let Some(Overlay::Transcript(reader)) = &mut app.overlay else {
        panic!("expected room reader");
    };
    reader.dot_view().focus_dot_entry(
        &app.thread_views.current().transcript_cells,
        /*index*/ 0,
    );
    app.handle_backtrack_overlay_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyCode::Enter.into()),
    )?;
    let id = app.threads.dots.room.as_ref().unwrap().reply_histories[0].generation;
    let page = |items: &serde_json::Value, before: Option<&str>| {
        Event::Replies(
            id,
            Ok(serde_json::from_value(json!({"items":[items], "prev_cursor":before})).unwrap()),
        )
    };
    let state = |app: &App| match &app.overlay {
        Some(Overlay::Transcript(reader)) => reader.history_state(),
        _ => panic!("expected Replies reader"),
    };
    app.handle_dot(&mut tui, &mut server, page(&recent, Some("recent")))
        .await?;
    let Some(Overlay::Transcript(reader)) = app.overlay.as_mut() else {
        panic!("expected Replies reader");
    };
    reader.begin_search();
    reader.handle_event(&mut tui, TuiEvent::Paste("not-loaded".into()))?;
    for _ in 0..5 {
        app.handle_backtrack_overlay_event(&mut tui, &mut server, TuiEvent::Draw)?;
        if state(&app) == TranscriptHistoryState::LoadingOlder {
            break;
        }
    }
    assert_eq!(state(&app), TranscriptHistoryState::LoadingOlder);
    app.handle_dot(&mut tui, &mut server, page(&recent, Some("next-page")))
        .await?;
    app.close_transcript_overlay(&mut tui);
    assert!(matches!(&app.overlay, Some(Overlay::Transcript(o)) if !o.is_dot_exchange()));

    // Jump while the first page refreshes. A room history response must not complete the jump.
    app.handle_backtrack_overlay_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyCode::Enter.into()),
    )?;
    let key = |c| TuiEvent::Key(KeyCode::Char(c).into());
    app.handle_backtrack_overlay_event(&mut tui, &mut server, key('g'))?;
    let history = serde_json::from_value(json!({"items":[{
        "id":"other","role":"user","account_user_id":"viewer","created_at":"2026-10-23T00:00:00Z",
        "content":{"text":"Another exchange"}
    }]}))?;
    for event in [
        Event::Older(generation, Ok(history)),
        page(&recent, Some("recent")),
        page(&older, /*before*/ None),
    ] {
        assert_eq!(state(&app), TranscriptHistoryState::LoadingBeginning);
        app.handle_dot(&mut tui, &mut server, event).await?;
    }
    assert_eq!(state(&app), TranscriptHistoryState::Complete);
    let room = app.threads.dots.room.as_ref().unwrap();
    let tasks = room.linked_messages().flat_map(|m| m.content.thread_ids());
    assert_eq!(tasks.collect::<Vec<_>>(), [task]);
    app.handle_backtrack_overlay_event(&mut tui, &mut server, key('r'))?;
    assert_eq!(
        app.chat_widget.dot_reply.as_ref().unwrap().message_id,
        "older"
    );
    assert_eq!(app.chat_widget.composer_text_with_pending(), "unfinished");
    assert!(app.dot_composer_focused());
    app.close_transcript_overlay(&mut tui);

    // Browse another exchange while keeping the draft addressed to the first one.
    app.dot_message_action(&mut tui, MessageAction::Exchange("other".into()));
    assert_eq!(state(&app), TranscriptHistoryState::LoadingOlder);
    // The first refresh races an edit after the reader closes. The target must
    // be unavailable to send until the subsequent read sees the edit.
    let changed = || {
        Event::Live(
            generation,
            crate::dot::live::Batch {
                updates: vec![crate::dot::live::Update::Changed("older".into())],
                offsets: Default::default(),
            },
        )
    };
    for event in [changed(), changed(), page(&older, /*before*/ None)] {
        app.handle_dot(&mut tui, &mut server, event).await?;
        let room = app.threads.dots.room.as_ref().unwrap();
        assert!(room.reply_parent("older").is_none());
    }
    app.close_transcript_overlay(&mut tui);
    app.handle_dot(
        &mut tui,
        &mut server,
        Event::Replies(id, Err(anyhow::anyhow!("Lost connection"))),
    )
    .await?;
    app.handle_dot(&mut tui, &mut server, Event::Retry(generation))
        .await?;
    let history = &app.threads.dots.room.as_ref().unwrap().reply_histories[1];
    assert_eq!(
        (history.generation, history.state()),
        (id, TranscriptHistoryState::LoadingOlder)
    );
    older["content"]["text"] = "Updated task".into();
    app.handle_dot(&mut tui, &mut server, page(&older, /*before*/ None))
        .await?;
    assert_eq!(
        app.chat_widget.dot_reply.as_ref().unwrap().preview_text(),
        "Updated task"
    );
    assert_eq!(app.chat_widget.composer_text_with_pending(), "unfinished");

    // A live room edit takes precedence over a link from a cached page.
    let room = app.threads.dots.room.as_mut().unwrap();
    older["content"]["attachments"] = json!([]);
    room.append_new_messages([serde_json::from_value(older)?]);
    assert!(
        room.linked_messages()
            .all(|m| m.content.thread_ids().next().is_none())
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn dot_reply_read_login_change_forgets_visible_and_parked_rooms() -> Result<()> {
    use serde_json::json;

    for parked in [false, true] {
        let mut app = make_test_app().await;
        let (mut server, client) = connect_fixture_dot(&mut app).await?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(tx);
        install_fixture_dot(&mut app, &mut tui, client.clone());
        let task = ThreadId::new();
        let room = app.threads.dots.room.as_mut().unwrap();
        room.messages.push(Arc::new(serde_json::from_value(json!({
            "id":"reply", "role":"user", "account_user_id":"dot-member",
            "reply_root_message_id":"root", "created_at":"2026-10-24T00:01:00Z",
            "content":{"text":"Old account message", "attachments":[{"type":"thread","thread_id":task}]}
        }))?));
        room.links.resolved.insert(
            task,
            crate::dot::session::Link {
                id: task,
                title: "Old account task".into(),
                state: "Running",
            },
        );
        app.threads.dots.memberships.insert(task, "room".into());
        app.paint_dot_messages(&mut tui, /*history_page*/ false);
        app.overlay = Some(app.new_transcript_reader(&tui, app.transcript_cells.clone()));
        let Some(Overlay::Transcript(reader)) = &mut app.overlay else {
            unreachable!()
        };
        reader.dot_view().focus_dot_entry(
            &app.thread_views.current().transcript_cells,
            /*index*/ 0,
        );
        seed_dot_login_with_account(&app, "new-account");
        app.handle_backtrack_overlay_event(
            &mut tui,
            &mut server,
            TuiEvent::Key(KeyCode::Enter.into()),
        )?;
        let generation = app.threads.dots.room.as_ref().unwrap().reply_histories[0].generation;
        let event = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(AppEvent::Dot(event @ Event::Replies(..))) = events.recv().await {
                    break event;
                }
            }
        })
        .await?;
        assert!(
            matches!(&event, Event::Replies(id, Err(error)) if *id == generation && error.is::<LoginChanged>())
        );
        if parked {
            app.park_dot();
            app.threads
                .dots
                .parked
                .insert("dot".into(), app.threads.dots.room.take().unwrap());
            app.reset_for_thread_switch(&mut tui)?;
            install_fixture_dot(&mut app, &mut tui, client.clone());
            app.threads.dots.room.as_mut().unwrap().profile.id = "other".into();
        }
        app.handle_dot(&mut tui, &mut server, event).await?;
        assert!(app.threads.dots.room.is_none());
        assert!(app.threads.dots.parked.is_empty());
        assert!(app.threads.dots.memberships.is_empty());
        assert!(app.threads.dots.exchange_opener.is_none());
        assert!(app.chat_widget.dot_room.is_none());
        assert!(app.overlay.is_none());
        assert!(
            app.transcript_cells
                .iter()
                .all(|cell| DotMessageCell::from_cell(cell.as_ref()).is_none())
        );

        // A queued result from that exchange cannot close a subsequently opened room.
        install_fixture_dot(&mut app, &mut tui, client);
        let current = app.threads.dots.room.as_ref().unwrap().generation;
        app.handle_dot(
            &mut tui,
            &mut server,
            Event::Replies(generation, Err(LoginChanged.into())),
        )
        .await?;
        assert_eq!(app.threads.dots.room.as_ref().unwrap().generation, current);
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn dot_reply_history_404_rechecks_room_access_before_revoking() -> Result<()> {
    use serde_json::json;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;
    use wiremock::matchers::path;
    use wiremock::matchers::query_param;
    use wiremock::matchers::query_param_is_missing;

    for (status, parked) in [(200, false), (404, false), (404, true), (500, false)] {
        let http = MockServer::start().await;
        mock_dot_account(&http).await;
        let mut app = make_test_app().await;
        app.config.chatgpt_base_url = http.uri();
        let token = seed_dot_login(&app);
        let (mut server, rpc) = connect_with_stable_fixture_login(
            token,
            crate::app_server_session::ThreadParamsMode::Remote,
        )
        .await?;
        let client = Client::connect(&app.config, &server.request_handle())
            .await
            .expect("connect with fixture login");
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(tx);
        install_fixture_dot(&mut app, &mut tui, client.clone());
        let key = Uuid::new_v4().to_string();
        app.chat_widget.dot_room = Some(key.clone());
        let message = json!({
            "id":"reply", "role":"user", "account_user_id":"dot-member",
            "reply_root_message_id":"root", "created_at":"2026-10-24T00:01:00Z",
            "content":{"text":"Still accessible"}
        });
        let room = app.threads.dots.room.as_mut().unwrap();
        room.profile.messaging_room_id = key.clone();
        let generation = room.generation;
        room.append_new_messages([serde_json::from_value(message.clone())?]);
        Mock::given(method("GET"))
            .and(path(format!("/messaging/rooms/{key}/messages")))
            .and(query_param("reply_root_message_id", "root"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&http)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/messaging/rooms/{key}/messages")))
            .and(query_param_is_missing("reply_root_message_id"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items":[message]})))
            .mount(&http)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/messaging/rooms/{key}")))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "id":key, "aeon_id":"dot", "membership_status":"active", "members":[
                    {"account_user_id":"viewer"}, {"account_user_id":"dot-member", "aeon_id":"dot"}
                ]
            })))
            .expect(1)
            .mount(&http)
            .await;
        app.paint_dot_messages(&mut tui, /*history_page*/ false);
        app.overlay = Some(app.new_transcript_reader(&tui, app.transcript_cells.clone()));
        let Some(Overlay::Transcript(reader)) = &mut app.overlay else {
            unreachable!()
        };
        reader.dot_view().focus_dot_entry(
            &app.thread_views.current().transcript_cells,
            /*index*/ 0,
        );
        app.handle_backtrack_overlay_event(
            &mut tui,
            &mut server,
            TuiEvent::Key(KeyCode::Enter.into()),
        )?;
        let mut rechecked = false;
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = events.recv().await {
                match event {
                    AppEvent::Dot(event @ Event::Replies(..)) => {
                        assert!(matches!(&event, Event::Replies(_, Err(error)) if error.is::<RoomUnavailable>()));
                        if parked {
                            app.close_transcript_overlay(&mut tui);
                            app.park_dot();
                            app.threads.dots.parked.insert("dot".into(), app.threads.dots.room.take().unwrap());
                            app.reset_for_thread_switch(&mut tui)?;
                            install_fixture_dot(&mut app, &mut tui, client.clone());
                            app.threads.dots.room.as_mut().unwrap().profile.id = "other".into();
                        }
                        app.handle_dot(&mut tui, &mut server, event).await?;
                        assert!(app.threads.dots.room_for_generation(generation).is_some());
                    }
                    AppEvent::Dot(event @ Event::Refreshed(..)) => {
                        app.handle_dot(&mut tui, &mut server, event).await?;
                        rechecked = true;
                        break;
                    }
                    _ => {}
                }
            }
            Ok::<(), color_eyre::eyre::Report>(())
        }).await??;
        assert!(rechecked);
        assert_eq!(
            app.threads.dots.room_for_generation(generation).is_none(),
            status == 404
        );
        if status != 404 {
            assert_eq!(
                app.threads.dots.room.as_ref().unwrap().messages[0]
                    .content
                    .text
                    .as_deref(),
                Some("Still accessible")
            );
            assert!(
                matches!(&app.overlay, Some(Overlay::Transcript(reader)) if reader.history_state() == crate::pager_overlay::TranscriptHistoryState::Failed)
            );
        } else if parked {
            assert!(app.threads.dots.parked["dot"].messages.is_empty());
            assert!(app.threads.dots.parked["dot"].reply_histories.is_empty());
            assert_eq!(app.chat_widget.dot_room.as_deref(), Some("room"));
        } else {
            assert!(app.chat_widget.dot_room.is_none());
            assert!(app.overlay.is_none());
        }
        http.verify().await;
        server.shutdown().await?;
        drop(rpc);
    }
    Ok(())
}

#[tokio::test]
async fn dot_reply_panel_keeps_room_and_draft_through_repeated_visits() -> Result<()> {
    use crate::app::owned_transcript::tests::buffer_text;
    use crate::app::owned_transcript::tests::mouse;
    use crossterm::event::MouseButton::Left;
    use crossterm::event::MouseEventKind::Down;
    use crossterm::event::MouseEventKind::Moved;
    use crossterm::event::MouseEventKind::Up;
    use serde_json::json;

    let mut app = make_test_app().await;
    let (mut server, client) = connect_fixture_dot(&mut app).await?;
    // The room fits before opening replies and overflows the remaining space afterward.
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(ratatui::layout::Size::new(
        /*width*/ 80, /*height*/ 18,
    ))?;
    tui.set_owned_screen(/*owned*/ true)?;
    install_fixture_dot(&mut app, &mut tui, client);
    app.chat_widget
        .apply_external_edit("Please include the setup steps".into());
    let room = app.threads.dots.room.as_mut().unwrap();
    for (minute, author, text, parent) in [
        (0, "viewer", "Did the tests pass?", None),
        (
            1,
            "dot-member",
            "Linux passed. Still waiting on macOS.",
            Some("0"),
        ),
        (2, "viewer", "Can you update the README?", None),
        (3, "dot-member", "macOS passed too.", Some("0")),
    ] {
        room.append_new_messages([serde_json::from_value(json!({
            "id": minute.to_string(), "role": "user", "account_user_id": author,
            "reply_root_message_id": parent, "created_at": format!("2026-10-24T00:0{minute}:00Z"),
            "content": { "text": text }
        }))?]);
    }
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    let frame = |tui: &tui::Tui| {
        buffer_text(tui.terminal.previous_buffer())
            .trim_end()
            .to_owned()
    };
    let click = |column, row| [Down(Left), Up(Left)].map(|kind| mouse(kind, column, row));
    let esc = || TuiEvent::Key(KeyCode::Esc.into());
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
    let before = frame(&tui);
    let (column, row) = locate(&before, "2 replies");
    app.observe_pointer(&mut tui, &mouse(Moved, column, row));
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
    let label = &tui.terminal.previous_buffer()[(column, row)];
    assert!(label.modifier.contains(ratatui::style::Modifier::REVERSED));
    let page = |app: &App| {
        let exchange = &app.threads.dots.room.as_ref().unwrap().reply_histories[0];
        Event::Replies(
            exchange.generation,
            Ok(serde_json::from_value(json!({"items": []})).unwrap()),
        )
    };
    let body = locate(&before, "Did the tests pass?");
    let dim = ratatui::style::Modifier::DIM;
    for event in click(column, row) {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
    assert!(tui.terminal.previous_buffer()[body].modifier.contains(dim));

    // Place the cursor inside the draft, edit it, then click back into the exchange.
    let (x, y) = locate(&frame(&tui), "setup");
    for event in click(x, y) {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
    assert!(frame(&tui).contains("Esc to navigate"));
    // An incoming page must preserve typing focus and the position chosen by the mouse.
    app.handle_dot(&mut tui, &mut server, page(&app)).await?;
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Paste("X".into()))).await?;
    assert!(app.dot_composer_focused());
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "Please include the Xsetup steps"
    );
    for event in [
        TuiEvent::Key(KeyCode::Backspace.into()),
        TuiEvent::Key(KeyCode::End.into()),
        TuiEvent::Draw,
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    let (x, y) = locate(&frame(&tui), "macOS passed too.");
    for event in click(x, y) {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    assert!(app.overlay.is_some());
    assert!(!app.dot_composer_focused());

    // Dismiss over the link that opened the panel and check its release was consumed.
    for event in click(column, row) {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    assert!(app.overlay.is_none());
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
    assert_eq!(frame(&tui), before);
    assert!(!tui.terminal.previous_buffer()[body].modifier.contains(dim));

    let thread_view = app.thread_views.current_mut();
    thread_view
        .transcript_view
        .focus_dot_entry(&thread_view.transcript_cells, /*index*/ 0);
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Enter.into())))
        .await?;
    app.handle_dot(&mut tui, &mut server, page(&app)).await?;
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
    let Some(Overlay::Transcript(reader)) = &app.overlay else {
        panic!("expected replies panel");
    };
    assert!(!reader.dot_panel.room.is_empty());
    app.threads.dots.room.as_mut().unwrap().before = Some("older".into());
    let replies = frame(&tui);
    let mut screens = vec![format!("room\n{before}"), format!("replies\n{replies}")];
    let mut short = crate::tui::test_support::make_test_tui_with_size(ratatui::layout::Size::new(
        /*width*/ 46, /*height*/ 9,
    ))?;
    short.set_owned_screen(/*owned*/ true)?;
    Box::pin(app.handle_tui_event(&mut short, &mut server, TuiEvent::Draw)).await?;
    screens.push(format!("short terminal\n{}", frame(&short)));
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
    assert_eq!(frame(&tui), replies);
    assert!(app.threads.dots.room.as_ref().unwrap().paging.is_none());
    app.threads.dots.room.as_mut().unwrap().before = None;
    Box::pin(app.handle_tui_event(&mut tui, &mut server, esc())).await?;
    assert!(app.overlay.is_none());
    assert!(app.transcript_view.has_dot_focus());
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Enter.into())))
        .await?;
    app.handle_dot(&mut tui, &mut server, page(&app)).await?;
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
    assert_eq!(frame(&tui), replies);
    let key = |code: KeyCode| TuiEvent::Key(code.into());
    for event in [
        key(KeyCode::Tab),
        key(KeyCode::Tab), // Held Tab on a press-only terminal.
        TuiEvent::Paste(" for maOS.\r\n".into()),
        key(KeyCode::Backspace),
        key(KeyCode::Left),
        key(KeyCode::Left),
        key(KeyCode::Left),
        key(KeyCode::Char('c')),
        key(KeyCode::End),
        TuiEvent::Draw,
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    assert!(app.chat_widget.dot_reply.is_none());
    assert!(!tui.terminal.hidden_cursor);
    screens.push(format!("editing the draft\n{}", frame(&tui)));
    let draft = "Please include the setup steps for macOS.";
    assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    let (x, y) = locate(&frame(&tui), "Linux passed.");
    let [press, release] = click(x, y);
    for event in [
        press,
        TuiEvent::Draw,
        release,
        key(KeyCode::Char('r')),
        TuiEvent::Draw,
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    assert!(app.dot_composer_focused());
    assert_eq!(app.chat_widget.dot_reply.as_ref().unwrap().message_id, "1");
    assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    screens.push(format!("replying to Linux\n{}", frame(&tui)));
    let extra = "\nPlease include the commands.\nI can try them here.";
    Box::pin(app.handle_tui_event(&mut short, &mut server, TuiEvent::Paste(extra.into()))).await?;
    let draft = format!("{draft}{extra}");
    Box::pin(app.handle_tui_event(&mut short, &mut server, TuiEvent::Draw)).await?;
    assert!(!short.terminal.hidden_cursor);
    screens.push(format!("short terminal with draft\n{}", frame(&short)));
    Box::pin(app.handle_tui_event(&mut tui, &mut server, esc())).await?;
    Box::pin(app.handle_tui_event(&mut tui, &mut server, esc())).await?;
    assert!(app.overlay.is_none());
    assert!(app.transcript_view.has_dot_focus());
    assert_eq!(app.chat_widget.dot_reply.as_ref().unwrap().message_id, "1");
    assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    Box::pin(app.handle_tui_event(&mut tui, &mut server, esc())).await?;
    assert!(!app.transcript_view.has_dot_focus());
    let thread_view = app.thread_views.current_mut();
    thread_view
        .transcript_view
        .focus_dot_entry(&thread_view.transcript_cells, /*index*/ 0);
    for event in [key(KeyCode::Enter), key(KeyCode::Tab), key(KeyCode::Enter)] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    assert!(app.overlay.is_none());
    assert!(!app.transcript_view.has_dot_focus());
    loop {
        if let AppEvent::Dot(Event::Send {
            draft: sent,
            reply_to,
            ..
        }) = events.try_recv()?
        {
            assert_eq!(
                (reply_to.unwrap().message_id, sent.text),
                ("1".into(), draft)
            );
            break;
        }
    }
    let timestamps = regex_lite::Regex::new(r"\b\d{2}:\d{2}\b")?;
    insta::assert_snapshot!(timestamps.replace_all(&screens.join("\n---\n"), "[time]"));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn dot_replies_reader_renders_history_and_original_message_states() -> Result<()> {
    use crate::dot::MessageAction;
    use ratatui::buffer::Buffer;
    use serde_json::json;

    let mut app = make_test_app().await;
    let (server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    install_fixture_dot(&mut app, &mut tui, client);
    let root: Message = serde_json::from_value(json!({
        "id":"root", "role":"user", "account_user_id":"viewer",
        "created_at":"2026-10-24T00:00:00Z", "content":{"text":"Original question"}
    }))?;
    let room = app.threads.dots.room.as_mut().unwrap();
    room.append_new_messages([root.clone()]);
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    let area = Rect::new(0, 0, 64, 10);
    let mut screens = Vec::new();
    let Overlay::Transcript(mut room_reader) =
        app.new_transcript_reader(&tui, app.transcript_cells.clone())
    else {
        unreachable!()
    };
    room_reader
        .dot_view()
        .focus_dot_entry(&app.transcript_cells, /*index*/ 0);
    let mut buffer = Buffer::empty(area);
    room_reader.render(area, &mut buffer);
    screens.push(format!(
        "room\n{}",
        crate::app::owned_transcript::tests::buffer_text(&buffer).trim_end()
    ));
    app.dot_message_action(&mut tui, MessageAction::Exchange("root".into()));
    for state in [
        "loading",
        "loaded",
        "missing original",
        "deleted original",
        "failed",
    ] {
        let room = app.threads.dots.room.as_mut().unwrap();
        let exchange = room.reply_histories.first_mut().unwrap();
        if state == "loaded" {
            exchange.receive(Ok(serde_json::from_value(json!({"items":[]}))?));
        }
        match state {
            "loaded" => room.append_new_messages([serde_json::from_value(json!({
                "id":"reply", "role":"user", "account_user_id":"dot-member",
                "reply_root_message_id":"root", "created_at":"2026-10-24T00:01:00Z",
                "content":{"text":"A reply"}
            }))?]),
            "missing original" => room.messages.retain(|m| m.id != "root"),
            "deleted original" => {
                let mut deleted = root.clone();
                deleted.deleted_at = Some(root.created_at);
                room.messages.push(Arc::new(deleted));
            }
            "failed" => {
                exchange.receive(Err(anyhow::anyhow!("read failed")));
            }
            _ => {}
        }
        app.update_exchange();
        let Some(Overlay::Transcript(reader)) = app.overlay.as_mut() else {
            panic!("expected Replies reader");
        };
        let mut buffer = Buffer::empty(area);
        reader.render(area, &mut buffer);
        screens.push(format!(
            "{state}\n{}",
            crate::app::owned_transcript::tests::buffer_text(&buffer).trim_end()
        ));
        if state == "missing original" {
            let narrow = Rect::new(0, 0, 48, 10);
            let mut buffer = Buffer::empty(narrow);
            reader.render(narrow, &mut buffer);
            screens.push(format!(
                "narrow replies\n{}",
                crate::app::owned_transcript::tests::buffer_text(&buffer).trim_end()
            ));
            reader.handle_event(&mut tui, TuiEvent::Key(KeyCode::Char('?').into()))?;
            let mut buffer = Buffer::empty(area);
            reader.render(area, &mut buffer);
            screens.push(format!(
                "replies help\n{}",
                crate::app::owned_transcript::tests::buffer_text(&buffer).trim_end()
            ));
            reader.handle_event(&mut tui, TuiEvent::Key(KeyCode::Char('?').into()))?;
        }
    }
    let timestamps = regex_lite::Regex::new(r"\b\d{2}:\d{2}\b")?;
    insta::assert_snapshot!(timestamps.replace_all(&screens.join("\n---\n"), "[time]"));
    app.request_older_dot_messages();
    let Some(Overlay::Transcript(reader)) = &app.overlay else {
        panic!("expected Replies reader");
    };
    assert_eq!(
        reader.history_state(),
        crate::pager_overlay::TranscriptHistoryState::LoadingOlder
    );
    app.close_transcript_overlay(&mut tui);
    assert!(app.overlay.is_none());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn pending_dot_open_respects_escape_and_account_changes() -> Result<()> {
    let mut app = make_test_app().await;
    app.bind_thread_view(Some(ThreadId::new()));
    app.chat_widget.local_settings.tui.animations = false;
    app.chat_widget
        .apply_external_edit("unfinished draft".into());
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;

    app.request_dot(&server, /*target*/ None, OpenOrigin::Conversation);
    assert!(app.chat_widget.opening_dot.is_none());
    app.config.features.enable(Feature::TuiDots)?;
    app.request_dot(&server, /*target*/ None, OpenOrigin::Conversation);
    let generation = |app: &App| app.chat_widget.opening_dot.as_ref().unwrap().generation;
    let first = generation(&app);
    app.request_dot(&server, /*target*/ None, OpenOrigin::Conversation);
    assert_eq!(generation(&app), first);
    let screen = render_bottom_popup(&app.chat_widget, /*width*/ 64);
    let composer = screen
        .lines()
        .filter(|line| line.contains("Summoning your Dot") || line.contains("unfinished draft"))
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(composer, @"
    ◌ Summoning your Dot…  Esc to cancel
    › unfinished draft
    ");
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
        .await?;
    assert!(app.chat_widget.opening_dot.is_none());
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "unfinished draft"
    );
    app.request_dot(&server, /*target*/ None, OpenOrigin::Conversation);
    let second = generation(&app);
    Box::pin(app.handle_dot(&mut tui, &mut server, Event::Loaded(first, Ok(None)))).await?;
    assert_eq!(generation(&app), second);
    for (reason, stays_open) in [
        (Some(AccountUpdateReason::WorkspaceRoutingReady), true),
        (None, false),
    ] {
        app.handle_app_server_event(
            &server,
            AppServerEvent::ServerNotification(Box::new(ServerNotification::AccountUpdated(
                AccountUpdatedNotification {
                    auth_mode: Some(AuthMode::Chatgpt),
                    plan_type: None,
                    reason,
                },
            ))),
        )
        .await;
        assert_eq!(app.chat_widget.opening_dot.is_some(), stays_open);
    }
    server.shutdown().await?;
    Ok(())
}

#[test]
fn dot_header_sanitizes_display_and_copy_text() {
    let header =
        crate::dot::cell::Header::new("\x1b[31mJuniper\x1b[0m\nroom", /*activity*/ None);
    assert_eq!(
        header.raw_lines(),
        vec![ratatui::text::Line::from("Juniper room")]
    );
    assert_eq!(
        header.display_lines(/*width*/ 64)[0].to_string(),
        "● Juniper room"
    );
}
#[tokio::test]
async fn dot_reconnect_targets_parked_coding_thread() -> Result<()> {
    let (mut app, mut events, _) = crate::app::tests::make_test_app_with_channels().await;
    let coding_thread = ThreadId::new();
    app.chat_widget.dot_room = Some("room".into());
    assert_eq!(app.reconnect_thread_id(), None);
    app.app_server_target = AppServerTarget::LocalDaemon {
        allow_embedded_fallback: true,
        endpoint: crate::resolve_remote_addr("ws://127.0.0.1:4500")?,
    };
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    app.begin_reconnect();
    app.reconnect_failed();
    app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Enter.into()))
        .await?;
    while let Ok(event) = events.try_recv() {
        app.handle_event(&mut tui, &mut server, event).await?;
    }
    assert!(app.is_offline() && !app.reconnect.failed);

    app.threads.dots.origin = Some(coding_thread);
    assert_eq!(app.reconnect_thread_id(), Some(coding_thread));
    assert_eq!(app.current_displayed_thread_id(), None);
    Ok(())
}

#[tokio::test]
async fn ctrl_slash_cycles_through_docked_agents_and_recovers_from_dot_open_failure() -> Result<()>
{
    use crate::app::sidebar::PaneFocus;
    use crate::app::sidebar::SidebarContent;
    use crate::app::test_support::enable_side_retention;

    let mut app = make_test_app().await;
    enable_side_retention(&mut app)?;
    app.config.features.enable(Feature::TuiDots)?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let started = server.start_thread(&app.config).await?;
    let parent = started.session.thread_id;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    let agent = server.start_thread(&app.config).await?;
    let child = agent.session.thread_id;
    app.ensure_thread_channel(child)
        .store
        .lock()
        .await
        .set_session(agent.session, agent.turns);
    let sidebar = app.threads.sidebars.entry(Some(parent)).or_default();
    sidebar.agents.detail = Some(child);
    sidebar.show(SidebarContent::Subagents, PaneFocus::Main);
    app.threads.dots.memberships.insert(parent, "room".into());

    let key = crossterm::event::KeyEvent::new(
        KeyCode::Char('/'),
        crossterm::event::KeyModifiers::CONTROL,
    );
    for (result, remains_available) in [
        (Err(anyhow::anyhow!("Dot network unavailable")), true),
        (Ok(None), false),
    ] {
        assert!(
            app.handle_shared_app_keymap_action(&mut tui, &mut server, key)
                .await
        );
        assert_eq!(app.current_displayed_thread_id(), Some(child));
        assert!(app.chat_widget.opening_dot.is_none());
        assert!(
            app.handle_shared_app_keymap_action(&mut tui, &mut server, key)
                .await
        );
        let id = app.chat_widget.opening_dot.as_ref().unwrap().generation;
        Box::pin(app.handle_dot(&mut tui, &mut server, Event::Loaded(id, result))).await?;
        assert_eq!(app.current_displayed_thread_id(), Some(parent));
        assert_eq!(
            app.threads.dots.memberships.contains_key(&parent),
            remains_available
        );
    }

    server.shutdown().await?;
    Ok(())
}

pub(super) async fn mock_dot_account(http: &wiremock::MockServer) {
    wiremock::Mock::given(wiremock::matchers::path("/wham/accounts/check"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "accounts": [{"id":"account", "structure":"personal"}]
            })),
        )
        .mount(http)
        .await;
}

pub(super) fn seed_dot_login(app: &App) -> String {
    seed_dot_login_with_account(app, "account")
}

pub(super) fn seed_dot_login_with_account(app: &App, account: &str) -> String {
    seed_dot_membership(app, account, Some("membership"))
}

pub(super) fn seed_dot_membership(app: &App, account: &str, membership: Option<&str>) -> String {
    use app_test_support::ChatGptAuthFixture;
    use app_test_support::write_chatgpt_auth;
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::json;

    let claims = json!({"https://api.openai.com/auth": {
        "chatgpt_account_id": account,
        "chatgpt_user_id": "viewer",
        "chatgpt_account_user_id": membership
    }});
    let token = URL_SAFE_NO_PAD.encode(claims.to_string());
    let token = format!("e30.{token}.signature");
    write_chatgpt_auth(
        app.config.codex_home.as_path(),
        ChatGptAuthFixture::new(token.clone())
            .account_id(account)
            .chatgpt_account_id(account)
            .chatgpt_user_id("viewer"),
        app.config.cli_auth_credentials_store_mode,
    )
    .expect("write fixture login");
    token
}

pub(super) async fn finish_dot_open(
    app: &mut App,
    tui: &mut tui::Tui,
    server: &mut AppServerSession,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = events.recv().await {
            match event {
                AppEvent::Dot(Event::Loaded(_, Err(error))) => {
                    return Err(color_eyre::eyre::eyre!("{error:#}"));
                }
                AppEvent::Dot(Event::Loaded(_, Ok(None))) => {
                    color_eyre::eyre::bail!("No Dot room loaded");
                }
                event @ AppEvent::Dot(Event::Loaded(..)) => {
                    Box::pin(app.handle_event(tui, server, event)).await?;
                }
                event @ AppEvent::Dot(Event::PresentHistory(..)) => {
                    Box::pin(app.handle_event(tui, server, event)).await?;
                    return Ok(());
                }
                // This test injects live frames explicitly. The subscription's retry timer
                // would start its own snapshot and race the expected history requests.
                _ => {}
            }
        }
        color_eyre::eyre::bail!("Dot history events ended before the room opened");
    })
    .await?
}

pub(crate) async fn connect_with_stable_fixture_login(
    token: String,
    mode: crate::app_server_session::ThreadParamsMode,
) -> Result<(AppServerSession, AbortOnDropHandle<Result<()>>)> {
    use codex_app_server_protocol::GetAuthStatusResponse;
    use codex_app_server_protocol::JSONRPCMessage;
    use futures::SinkExt as _;
    use futures::StreamExt as _;
    use serde_json::json;
    use tokio_tungstenite::tungstenite::Message as Frame;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = crate::RemoteAppServerEndpoint::WebSocket {
        websocket_url: format!("ws://{}", listener.local_addr()?),
        auth_token: None,
    };
    // Tests of room interactions need a stable login. Auth transitions are covered separately.
    let rpc = AbortOnDropHandle::new(tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut socket = tokio_tungstenite::accept_async(stream).await?;
        while let Some(frame) = socket.next().await.transpose()? {
            let Frame::Text(text) = frame else { continue };
            let JSONRPCMessage::Request(request) = serde_json::from_str(&text)? else {
                continue;
            };
            let result = match request.method.as_str() {
                "initialize" => json!({"userAgent": "dot-history-test"}),
                "getAuthStatus" => serde_json::to_value(GetAuthStatusResponse {
                    auth_method: Some(AuthMode::Chatgpt),
                    auth_token: Some(token.clone()),
                    requires_openai_auth: Some(true),
                })?,
                method => {
                    color_eyre::eyre::bail!("Unexpected Dot fixture RPC {method}");
                }
            };
            socket
                .send(Frame::Text(
                    json!({"jsonrpc": "2.0", "id": request.id, "result": result})
                        .to_string()
                        .into(),
                ))
                .await?;
        }
        Ok::<(), color_eyre::eyre::Report>(())
    }));
    let server = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        crate::connect_remote_app_server(endpoint).await?,
        mode,
    );
    Ok((server, rpc))
}

fn message_batch(message: &serde_json::Value) -> Batch {
    let payload = serde_json::json!({"message": message});
    Batch {
        updates: vec![Update::Added(AddedMessage::from_payload(&payload))],
        offsets: Default::default(),
    }
}

async fn finish_dot_refresh(
    app: &mut App,
    tui: &mut tui::Tui,
    server: &mut AppServerSession,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) -> Result<()> {
    loop {
        let event = next_directory_event(events, |e| {
            matches!(e, Event::PageUpdated(..) | Event::Refreshed(..))
        })
        .await;
        if let Event::PageUpdated(_, Err(error)) | Event::Refreshed(_, Err(error)) = &event {
            color_eyre::eyre::bail!("{error:#}");
        }
        let refreshed = matches!(event, Event::Refreshed(..));
        Box::pin(app.handle_dot(tui, server, event)).await?;
        if refreshed {
            return Ok(());
        }
    }
}

#[tokio::test]
async fn deleted_dot_message_on_an_older_page_does_not_survive_reopening() -> Result<()> {
    use chrono::TimeZone as _;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use serde_json::json;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;
    use wiremock::matchers::path;
    use wiremock::matchers::query_param;
    use wiremock::matchers::query_param_is_missing;

    let http = MockServer::start().await;
    mock_dot_account(&http).await;
    let mut app = make_test_app().await;
    app.config.chatgpt_base_url = http.uri();
    app.config.features.enable(Feature::TuiDots)?;
    let token = seed_dot_login(&app);
    let (mut server, rpc) = connect_with_stable_fixture_login(
        token,
        crate::app_server_session::ThreadParamsMode::Remote,
    )
    .await?;
    let client = Client::connect(&app.config, &server.request_handle())
        .await
        .expect("connect with fixture login");
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = crate::app_event_sender::AppEventSender::new(tx);
    app.bind_thread_view(Some(ThreadId::new()));
    let room = Uuid::new_v4().to_string();
    let profile = Profile {
        id: "dot".into(),
        display_name: "Juniper".into(),
        messaging_room_id: room.clone(),
    };
    let message = |id, second: u8, text| {
        json!({
            "id": id, "role": "user", "created_at": chrono::Local.with_ymd_and_hms(2026, 1, 1, 12, 0, u32::from(second)).unwrap(),
            "account_user_id": "dot-member", "content": {"text": text}
        })
    };
    let older = message("keep", 1, "Still visible");
    let deleted = message("deleted", 2, "Deleted message");
    let newest = message("newest", 3, "Recent message");
    let cached: Vec<Arc<Message>> = [older.clone(), deleted, newest.clone()]
        .into_iter()
        .map(|value| serde_json::from_value(value).map(Arc::new))
        .collect::<serde_json::Result<_>>()?;
    let cells = cached
        .iter()
        .map(|message| {
            Arc::new(DotMessageCell {
                quote: Some(QuoteStyle::Link),
                reply_label: None,
                reaction_status: None,
                message: Arc::clone(message),
                viewer: "viewer".into(),
                show_time: false,
                receipt: None,
                links: Vec::new(),
            }) as Arc<dyn HistoryCell>
        })
        .collect::<Vec<_>>();
    app.transcript_view.jump_to_entry(&cells, /*index*/ 1);
    app.threads.dots.primary_id = Some(profile.id.clone());
    app.threads.dots.room = Some(Room {
        history: HistoryState::Presented,
        previews: Default::default(),
        reactions: HashMap::new(),
        profile,
        client,
        input: None,
        retry_draft: None,
        reply_histories: Vec::new(),
        reply_target: None,
        reply_draft_source: None,
        bookmark: Some(app.transcript_view.bookmark(&cells)),
        generation: Uuid::new_v4(),
        links: Default::default(),
        messages: cached,
        pending_sends: Vec::new(),
        sends: sending::SendQueue::default(),
        sync: Default::default(),
        viewer: "viewer".into(),
        before: None,
        paging: None,
        member: "dot-member".into(),
        retries: VecDeque::new(),
    });

    let room_path = format!("/messaging/rooms/{room}");
    let messages_path = format!("{room_path}/messages");
    Mock::given(method("GET"))
        .and(path("/tbo/primary"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"profile": {
            "id": "dot", "display_name": "Juniper", "messaging_room_id": room
        }})))
        .up_to_n_times(1)
        .expect(1)
        .mount(&http)
        .await;
    Mock::given(method("GET"))
        .and(path(room_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": room, "aeon_id": "dot", "read_receipts": [], "membership_status":"active", "members": [
                {"account_user_id": "viewer"},
                {"aeon_id": "dot", "account_user_id": "dot-member"}
            ]
        })))
        .expect(1..)
        .mount(&http)
        .await;
    let latest = || {
        Mock::given(method("GET"))
            .and(path(&messages_path))
            .and(query_param_is_missing("before"))
            .and(query_param_is_missing("after"))
    };
    latest()
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [newest], "prev_cursor": "older"
        })))
        .up_to_n_times(1)
        .expect(1)
        .mount(&http)
        .await;
    Mock::given(method("GET"))
        .and(path(&messages_path))
        .and(query_param("before", "older"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [older], "prev_cursor": null
        })))
        .expect(1)
        .mount(&http)
        .await;

    app.request_dot(&server, /*target*/ None, OpenOrigin::Conversation);
    finish_dot_open(&mut app, &mut tui, &mut server, &mut events).await?;

    let cached_ids: Vec<_> = app
        .threads
        .dots
        .room
        .as_ref()
        .unwrap()
        .messages
        .iter()
        .map(|m| m.id.as_str())
        .collect();
    assert_eq!(cached_ids, ["keep", "newest"]);
    let area = Rect::new(0, 0, 64, 8);
    let mut buffer = Buffer::empty(area);
    app.render_transcript(area, &mut buffer);
    let text = crate::app::owned_transcript::tests::buffer_text(&buffer);
    assert!(text.contains("Still visible"), "{text}");
    assert!(!text.contains("Deleted message"), "{text}");

    latest()
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": [newest]})))
        .up_to_n_times(3)
        .expect(3)
        .mount(&http)
        .await;

    // A live edit to the older page must refresh that message in place.
    use crate::dot::live::Batch;
    use crate::dot::live::Update;
    app.chat_widget.apply_external_edit("Dot draft".into());
    // Selecting a reply jumps to the tail. Return to the older page under test.
    let bookmark = app.transcript_bookmark();
    app.dot_message_action(&mut tui, crate::dot::MessageAction::Reply("keep".into()));
    app.transcript_view.restore_bookmark(bookmark);
    let mut frames = Vec::new();
    for items in [vec![message("keep", 1, "Edited message")], vec![]] {
        let parked = items.is_empty();
        Mock::given(method("GET"))
            .and(path(&messages_path))
            .and(query_param("before", "newest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "items": items
            })))
            .up_to_n_times(1)
            .expect(1)
            .mount(&http)
            .await;
        let generation = app.threads.dots.room.as_ref().unwrap().generation;
        if parked {
            app.park_dot();
            let init = app.chatwidget_init_for_forked_or_resumed_thread(
                &mut tui,
                app.config.clone(),
                /*initial_user_message*/ None,
            );
            app.replace_chat_widget(ChatWidget::new_with_app_event(init));
            app.bind_thread_view(Some(ThreadId::new()));
            app.chat_widget.apply_external_edit("Coding draft".into());
            app.transcript_cells.clear();
        }
        let batch = Batch {
            updates: vec![Update::Changed("keep".into())],
            offsets: Default::default(),
        };
        Box::pin(app.handle_dot(&mut tui, &mut server, Event::Live(generation, batch))).await?;
        let page = next_directory_event(&mut events, |e| matches!(e, Event::PageUpdated(..))).await;
        Box::pin(app.handle_dot(&mut tui, &mut server, page)).await?;
        if parked {
            assert_eq!(app.chat_widget.composer_text_with_pending(), "Coding draft");
            assert!(app.transcript_cells.is_empty());
            assert!(
                app.threads
                    .dots
                    .room
                    .as_ref()
                    .unwrap()
                    .sync
                    .observed
                    .is_none()
            );
            app.request_dot(&server, /*target*/ None, OpenOrigin::Conversation);
            finish_dot_open(&mut app, &mut tui, &mut server, &mut events).await?;
            finish_dot_refresh(&mut app, &mut tui, &mut server, &mut events).await?;
            assert_eq!(
                app.threads.dots.room.as_ref().unwrap().generation,
                generation
            );
        }
        assert_eq!(app.chat_widget.composer_text_with_pending(), "Dot draft");
        assert_eq!(
            app.chat_widget.dot_reply.as_ref().unwrap().preview_text(),
            if parked {
                "Original message unavailable"
            } else {
                "Edited message"
            }
        );
        let mut buffer = Buffer::empty(area);
        app.render_transcript(area, &mut buffer);
        frames.push(
            crate::app::owned_transcript::tests::buffer_text(&buffer)
                .trim_end()
                .to_owned(),
        );
    }
    insta::assert_snapshot!(frames.join("\n---\n"), @r"
    12:00 dot │ Edited message

    12:00 dot │ Recent message
    ---
    12:00 dot │ Recent message
    ");

    // A same-timestamp message can sort behind the cursor.
    let tied = message("tied", 3, "Late-visible message");
    let generation = app.threads.dots.room.as_ref().unwrap().generation;
    Mock::given(method("GET"))
        .and(path(&messages_path))
        .and(query_param("after", "newest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": []})))
        .expect(1)
        .mount(&http)
        .await;
    // Even a connected room can receive both a stale delta and a stale snapshot.
    let subscription = Batch {
        updates: vec![Update::Subscribed { gap: false }],
        offsets: Default::default(),
    };
    Box::pin(app.handle_dot(&mut tui, &mut server, Event::Live(generation, subscription))).await?;
    finish_dot_refresh(&mut app, &mut tui, &mut server, &mut events).await?;
    let batch = message_batch(&tied);
    Box::pin(app.handle_dot(&mut tui, &mut server, Event::Live(generation, batch))).await?;
    finish_dot_refresh(&mut app, &mut tui, &mut server, &mut events).await?;
    let room_state = app.threads.dots.room.as_ref().unwrap();
    assert!(!room_state.messages.iter().any(|m| m.id == "tied"));
    latest()
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": [tied, newest]})))
        .up_to_n_times(1)
        .expect(1)
        .mount(&http)
        .await;
    Box::pin(app.handle_dot(&mut tui, &mut server, Event::Retry(generation))).await?;
    finish_dot_refresh(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(
        app.threads
            .dots
            .room
            .as_ref()
            .unwrap()
            .messages
            .iter()
            .filter(|m| m.id == "tied")
            .count(),
        1
    );

    // A missed push while unfocused has no announcement to retry.
    let missed = message("missed", 4, "Stored while away");
    latest()
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": [newest, missed]})))
        .expect(1..)
        .mount(&http)
        .await;
    app.observe_dot_input(&tui, &TuiEvent::FocusGained);
    finish_dot_refresh(&mut app, &mut tui, &mut server, &mut events).await?;
    let room_state = app.threads.dots.room.as_ref().unwrap();
    assert_eq!(room_state.messages.last().unwrap().id, "missed");
    assert_ne!(room_state.sync.observed.as_deref(), Some("missed"));

    // Even an equal-version echo after a send acknowledgement must repair an earlier gap.
    let mut live = message("live", 6, "Already acknowledged");
    live["account_user_id"] = json!("viewer");
    live["updated_at"] = live["created_at"].clone();
    let acknowledged = serde_json::from_value(live.clone())?;
    app.merge_dot_messages(&mut tui, generation, vec![acknowledged]);
    let gap = message("gap", 5, "Missed before the burst");
    Mock::given(method("GET"))
        .and(path(&messages_path))
        .and(query_param("after", "missed"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items":[gap, live]})))
        .expect(1)
        .mount(&http)
        .await;
    let batch = message_batch(&live);
    Box::pin(app.handle_dot(&mut tui, &mut server, Event::Live(generation, batch))).await?;
    let room_state = app.threads.dots.room.as_ref().unwrap();
    assert_eq!(room_state.messages.last().unwrap().id, "live");
    assert_eq!(room_state.sync.after.as_deref(), Some("missed"));
    Box::pin(app.handle_dot(&mut tui, &mut server, Event::Retry(generation))).await?;
    let page = next_directory_event(&mut events, |e| matches!(e, Event::PageUpdated(..))).await;
    Box::pin(app.handle_dot(&mut tui, &mut server, page)).await?;
    let room_state = app.threads.dots.room.as_ref().unwrap();
    let tail = room_state
        .messages
        .iter()
        .rev()
        .take(3)
        .map(|m| m.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(tail, ["live", "gap", "missed"]);

    // An add and a removal can share a reconnect batch. The new row needs a targeted read.
    let mut removed = message("removed", 7, "Removed during reconnect");
    removed["updated_at"] = removed["created_at"].clone();
    let mut batch = message_batch(&removed);
    batch.updates.push(Update::Changed("removed".into()));
    Box::pin(app.handle_dot(&mut tui, &mut server, Event::Live(generation, batch))).await?;
    let event = next_directory_event(&mut events, |e| {
        matches!(e, Event::PageUpdated(..) | Event::Refreshed(..))
    })
    .await;
    Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
    let room_state = app.threads.dots.room.as_ref().unwrap();
    assert!(!room_state.messages.iter().any(|m| m.id == "removed"));

    let primary_generation = app.threads.dots.room.as_ref().unwrap().generation;
    let shared_room = Uuid::new_v4();
    Mock::given(method("GET"))
        .and(path("/tbo/shared"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "shared", "display_name": "Shared Dot", "scope": "shared"
        })))
        .mount(&http)
        .await;
    Mock::given(method("POST"))
        .and(path("/messaging/dots/shared/dm"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": shared_room})))
        .expect(1)
        .mount(&http)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/messaging/rooms/{shared_room}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": shared_room, "aeon_id": "shared", "membership_status":"active", "members": [
                {"account_user_id": "viewer"},
                {"account_user_id": "dot-member", "aeon_id": "shared"}
            ]
        })))
        .expect(1..)
        .mount(&http)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/messaging/rooms/{shared_room}/messages")))
        .and(query_param_is_missing("after"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [message("shared-1", 4, "Shared room message")]
        })))
        .expect(1..)
        .mount(&http)
        .await;

    for (target, header, draft) in [
        (Some("shared".into()), "Shared Dot", ""),
        (None, "Juniper", "Dot draft"),
    ] {
        if target.is_none() {
            app.chat_widget.apply_external_edit("Shared draft".into());
            app.merge_dot_messages(
                &mut tui,
                primary_generation,
                vec![serde_json::from_value(message(
                    "parked-1",
                    7,
                    "Message received while in Shared Dot",
                ))?],
            );
            assert_eq!(app.chat_widget.composer_text_with_pending(), "Shared draft");
        }
        app.request_dot(&server, target, OpenOrigin::Conversation);
        finish_dot_open(&mut app, &mut tui, &mut server, &mut events).await?;
        let room = app.threads.dots.room.as_ref().unwrap();
        assert_eq!(room.profile.display_name, header);
        if header == "Juniper" {
            assert_eq!(
                room.messages.last().map(|message| message.id.as_str()),
                Some("parked-1")
            );
            // The restored bookmark may predate the new reply.
            app.transcript_view.jump_to_latest();
        }
        let mut buffer = Buffer::empty(Rect::new(0, 0, 64, 8));
        let area = *buffer.area();
        app.render_transcript(area, &mut buffer);
        let screen = crate::app::owned_transcript::tests::buffer_text(&buffer);
        assert_eq!(
            screen.contains("Shared room message"),
            header == "Shared Dot"
        );
        assert_eq!(
            screen.contains("Message received while in Shared Dot"),
            header == "Juniper"
        );
        assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    }
    assert_eq!(
        app.threads.dots.room.as_ref().unwrap().generation,
        primary_generation
    );
    assert_eq!(app.threads.dots.parked["shared"].messages[0].id, "shared-1");
    // The shared room has disappeared (the next history request returns 404).
    let shared = &app.threads.dots.parked["shared"];
    let generation = shared.generation;
    let result = shared
        .client
        .after(&shared_room.to_string(), "shared-1")
        .await;
    Box::pin(app.handle_dot(
        &mut tui,
        &mut server,
        Event::PageUpdated(generation, result),
    ))
    .await?;
    assert!(app.threads.dots.room_for_generation(generation).is_none());
    let shared = &app.threads.dots.parked["shared"];
    assert!(shared.sync.poll.is_none() && shared.messages.is_empty());
    assert_eq!(app.chat_widget.dot_room.as_ref(), Some(&room));
    let newest = app
        .threads
        .dots
        .room
        .as_ref()
        .unwrap()
        .messages
        .last()
        .unwrap();
    assert_eq!(newest.id, "parked-1");
    insta::assert_snapshot!(render_bottom_popup(&app.chat_widget, /*width*/ 64), @"
    ↪ Replying to Juniper  Esc cancel
    Original message unavailable

    › Dot draft

      Juniper
      ⌃/ to switch · ⌃c to close
    ");
    server.shutdown().await?;
    tokio::time::timeout(Duration::from_secs(10), rpc).await???;
    Ok(())
}

#[tokio::test]
async fn dot_open_drains_coding_output_and_pages_into_pager_selection() -> Result<()> {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use serde_json::json;

    use crate::pager_overlay::TranscriptHistoryState;
    use crate::pager_overlay::TranscriptOverlay;

    let mut app = make_test_app().await;
    let (mut server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = crate::app_event_sender::AppEventSender::new(tx);
    app.bind_thread_view(Some(ThreadId::new()));
    app.config.features.enable(Feature::TuiDots)?;
    let id = Uuid::new_v4();
    app.chat_widget.opening_dot = Some(crate::dot::Opening {
        generation: id,
        target: None,
        source: app.active_thread_id(),
        displayed: None,
        display_name: None,
        origin: OpenOrigin::Conversation,
        started_at: Instant::now(),
        _task: AbortOnDropHandle::new(tokio::spawn(std::future::pending())),
    });
    let message = |id, second, text| {
        serde_json::from_value(json!({
            "id": id, "role": "user", "created_at": format!("2026-01-01T00:00:{second:02}Z"),
            "account_user_id": "dot-member", "content": {"text": text}
        }))
        .unwrap()
    };
    app.app_event_tx.send(AppEvent::InsertHistoryCell(Box::new(
        crate::history_cell::PlainHistoryCell::new(vec!["Coding output".into()]),
    )));
    let room_id = Uuid::new_v4().to_string();
    let subscription =
        crate::dot::live::Subscription::start(client.clone(), room_id.clone(), Default::default());
    let loaded = LoadedRoom {
        client,
        profile: Profile {
            id: "dot".into(),
            display_name: "Juniper".into(),
            messaging_room_id: room_id,
        },
        initial: Some((
            Snapshot {
                viewer: "viewer".into(),
                dot_member: "dot-member".into(),
                receipt: None,
                viewer_read: None,
                page: crate::dot::transport::Page {
                    items: vec![message("recent", 2, "Recent Dot message")],
                    prev_cursor: Some("cursor".into()),
                    next_cursor: None,
                },
            },
            subscription,
        )),
    };
    app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::Dot(Event::Loaded(id, Ok(Some(Box::new(loaded))))),
    )
    .await?;
    while app.pending_thread_switch_resets != 0 {
        let event = events.recv().await.expect("queued transcript event");
        app.handle_event(&mut tui, &mut server, event).await?;
    }
    let text: Vec<_> = app
        .transcript_cells
        .iter()
        .flat_map(|cell| cell.raw_lines())
        .map(|line| line.to_string())
        .collect();
    assert_eq!(text, ["Juniper", "Recent Dot message"]);

    let area = Rect::new(0, 0, 64, 16);
    let mut buffer = Buffer::empty(area);
    let mut overlay =
        TranscriptOverlay::new(app.transcript_cells.clone(), app.keymap.pager.clone());
    overlay.begin_select_mode();
    overlay.render(area, &mut buffer);
    assert!(overlay.is_select_mode());
    overlay.set_history_state(TranscriptHistoryState::Partial);
    overlay.handle_event(
        &mut tui,
        crate::tui::TuiEvent::Key(crossterm::event::KeyCode::Home.into()),
    )?;
    assert_eq!(
        overlay.history_state(),
        TranscriptHistoryState::LoadingBeginning
    );
    app.overlay = Some(Overlay::Transcript(overlay));
    let page = crate::dot::transport::Page {
        items: vec![message("older", 1, "Earlier Dot message")],
        prev_cursor: None,
        next_cursor: None,
    };
    app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::Dot(Event::Older(id, Ok(page))),
    )
    .await?;
    let Some(Overlay::Transcript(overlay)) = app.overlay.as_mut() else {
        panic!("expected the inline transcript pager");
    };
    overlay.render(area, &mut buffer);
    assert_eq!(overlay.history_state(), TranscriptHistoryState::Complete);
    let text = crate::app::owned_transcript::tests::buffer_text(&buffer);
    assert!(text.contains("› Earlier Dot message"), "{text}");

    app.chat_widget.apply_external_edit("unfinished".into());
    app.dot_message_action(&mut tui, crate::dot::MessageAction::Reply("older".into()));
    assert!(app.overlay.is_none());
    assert_eq!(
        app.chat_widget
            .dot_reply
            .as_ref()
            .map(|r| r.message_id.as_str()),
        Some("older")
    );
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
        .await?;
    assert!(app.chat_widget.dot_reply.is_none());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "unfinished");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn dot_reply_quotes_follow_parent_visibility_and_confirmed_removal() -> Result<()> {
    use crate::dot::MessageAction;
    use crate::dot::live::Batch;
    use crate::dot::live::Update;
    use crate::dot::transport::Page;
    use serde_json::json;

    let mut app = make_test_app().await;
    let (server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    install_fixture_dot(&mut app, &mut tui, client);
    let generation = app.threads.dots.room.as_ref().unwrap().generation;
    let mut parent: Message = serde_json::from_value(json!({
        "id": "parent", "created_at": "2026-01-01T00:00:00Z", "role": "user",
        "account_user_id": "dot-member", "content": {"text": "Original question"}
    }))?;
    let child: Message = serde_json::from_value(json!({
        "id": "child", "created_at": "2026-01-01T00:00:01Z", "role": "user",
        "account_user_id": "dot-member", "content": {"text": "Visible reply"},
        "reply_to": {"message_id": "parent", "message": {"content": {"text": "Stale quote"}}}
    }))?;
    app.merge_dot_messages(&mut tui, generation, vec![parent.clone(), child]);
    app.dot_message_action(&mut tui, MessageAction::Reply("parent".into()));
    app.chat_widget.apply_external_edit("My draft".into());
    let mut frames = Vec::new();
    for (author, deleted) in [("other", false), ("dot-member", true)] {
        parent.account_user_id = Some(author.into());
        parent.deleted_at = deleted.then_some(parent.created_at);
        app.merge_dot_messages(&mut tui, generation, vec![parent.clone()]);
        let quote = app
            .transcript_cells
            .iter()
            .filter_map(|cell| DotMessageCell::from_cell(cell.as_ref()))
            .find(|cell| cell.message.id == "child")
            .unwrap()
            .display_lines(/*width*/ 80)
            .into_iter()
            .map(|line| line.to_string())
            .find(|line| line.contains("↪"))
            .unwrap();
        let composer = render_bottom_popup(&app.chat_widget, /*width*/ 76);
        frames.push(format!(
            "{}\n{}",
            quote.split_once("↪").unwrap().1.trim(),
            composer
                .lines()
                .find(|line| line.contains("Original message"))
                .unwrap()
                .trim()
        ));
        assert_eq!(app.chat_widget.composer_text_with_pending(), "My draft");
    }
    insta::assert_snapshot!(frames.join("\n---\n"), @r"
    In reply to · Original message unavailable
    Original message unavailable
    ---
    In reply to · Original message deleted
    Original message deleted
    ");

    // Select the visible row again between the change hint and its completed read.
    parent.deleted_at = None;
    parent.updated_at = Some(parent.created_at + chrono::TimeDelta::seconds(1));
    app.merge_dot_messages(&mut tui, generation, vec![parent]);
    app.dot_live_batch(
        &mut tui,
        generation,
        Batch {
            updates: vec![Update::Changed("parent".into())],
            offsets: Default::default(),
        },
    );
    app.threads
        .dots
        .room
        .as_mut()
        .unwrap()
        .start_read(&app.app_event_tx);
    app.dot_message_action(&mut tui, MessageAction::Reply("parent".into()));
    let queued = app.chat_widget.dot_reply.take();
    app.chat_widget.apply_external_edit(String::new());
    app.dot_page_updated(
        &mut tui,
        generation,
        Ok(Page {
            items: Vec::new(),
            prev_cursor: None,
            next_cursor: None,
        }),
    );
    app.send_dot_message(
        &mut tui,
        &server,
        "room".into(),
        "My draft".to_string().into(),
        queued,
        /*retry*/ None,
    );
    assert!(
        app.threads
            .dots
            .room
            .as_ref()
            .unwrap()
            .pending_sends
            .is_empty()
    );
    assert_eq!(app.chat_widget.composer_text_with_pending(), "My draft");
    assert_eq!(
        app.chat_widget.dot_reply.as_ref().unwrap().preview_text(),
        "Original message unavailable"
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn identical_failed_dot_sends_restore_one_draft_and_request_id_at_a_time() -> Result<()> {
    let mut app = make_test_app().await;
    let (mut server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = crate::app_event_sender::AppEventSender::new(tx);
    install_fixture_dot(&mut app, &mut tui, client);
    for _ in 0..2 {
        app.send_dot_message(
            &mut tui,
            &server,
            "room".into(),
            "OK".to_string().into(),
            /*reply_to*/ None,
            /*retry*/ None,
        );
    }
    let mut failed = Vec::new();
    let mut errors = Vec::new();
    let mut notices = Vec::new();
    while failed.len() < 2 || notices.len() < 2 {
        let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await?
            .expect("send or notice event");
        match event {
            AppEvent::Dot(event) => {
                if let Event::Sent {
                    request, result, ..
                } = &event
                {
                    errors.push(result.as_ref().err().expect("failed send").to_string());
                    failed.push(*request);
                }
                Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
            }
            AppEvent::InsertHistoryCell(cell) => {
                notices.extend(
                    cell.display_lines(/*width*/ 120)
                        .iter()
                        .map(ToString::to_string),
                );
            }
            _ => {}
        }
    }
    assert_ne!(failed[0], failed[1]);
    let notices: Vec<_> = notices
        .into_iter()
        .zip(errors)
        .map(|(notice, error)| notice.replacen(&error, "Send failed", 1))
        .collect();
    insta::assert_snapshot!(notices.join("\n"), @"
    ■ Send failed. Your message is back in the composer.
    ■ Send failed. Your draft is queued behind the current draft.
    ");
    for (index, request) in failed.into_iter().enumerate() {
        assert_eq!(app.chat_widget.composer_text_with_pending(), "OK");
        app.chat_widget.apply_external_edit(String::new());
        app.send_dot_message(
            &mut tui,
            &server,
            "room".into(),
            "OK".to_string().into(),
            /*reply_to*/ None,
            /*retry*/ None,
        );
        let room = app.threads.dots.room.as_ref().unwrap();
        assert_eq!(
            room.pending_sends[index].message.request_id.as_deref(),
            Some(request.to_string().as_str())
        );
    }
    assert_eq!(app.chat_widget.composer_text_with_pending(), "");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn delayed_dot_confirmation_only_clears_the_original_draft() -> Result<()> {
    use crate::dot::transport::Page;

    let mut app = make_test_app().await;
    let (mut server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = crate::app_event_sender::AppEventSender::new(tx);
    install_fixture_dot(&mut app, &mut tui, client);
    let generation = app.threads.dots.room.as_ref().unwrap().generation;

    for (index, edit, submit_before_confirmation, older_page) in [
        (1, None, false, false),
        (2, Some("Edited draft"), false, false),
        (3, None, true, false),
        (4, Some("retype"), false, false),
        (5, Some("edit-and-undo"), false, false),
        (6, Some("cursor-only"), false, false),
        (7, Some("external-same-text"), false, false),
        (8, Some("park-untouched"), false, false),
        (9, Some("park-retyped"), false, false),
        (10, None, false, true),
        (11, Some("Edited older draft"), false, true),
    ] {
        let text = format!("Original draft {index}");
        app.chat_widget.apply_external_edit(text.clone());
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
        let request = loop {
            if let AppEvent::Dot(event) = events.recv().await.expect("send event") {
                let failed = match &event {
                    Event::Sent {
                        request,
                        result: Err(_),
                        ..
                    } => Some(*request),
                    _ => None,
                };
                Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
                if let Some(request) = failed {
                    break request;
                }
            }
        };
        assert_eq!(app.chat_widget.composer_text_with_pending(), text);
        let expected = match edit {
            Some("retype" | "park-retyped") => {
                app.chat_widget
                    .handle_key_event(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
                assert_eq!(app.chat_widget.composer_text_with_pending(), "");
                for ch in text.chars() {
                    app.chat_widget.handle_key_event(KeyCode::Char(ch).into());
                }
                text.as_str()
            }
            Some("edit-and-undo") => {
                app.chat_widget.handle_key_event(KeyCode::Backspace.into());
                app.chat_widget.handle_paste("5".into());
                text.as_str()
            }
            Some("external-same-text") => {
                app.chat_widget.apply_external_edit(text.clone());
                text.as_str()
            }
            Some("park-untouched") => "",
            Some("cursor-only") => {
                app.chat_widget.handle_key_event(KeyCode::Left.into());
                ""
            }
            Some(edit) => {
                app.chat_widget.apply_external_edit(edit.into());
                edit
            }
            None => {
                if submit_before_confirmation {
                    app.chat_widget.handle_key_event(KeyCode::Enter.into());
                }
                ""
            }
        };

        let message = serde_json::from_value(serde_json::json!({
            "id": format!("confirmed-{index}"),
            "request_id": request,
            "created_at": chrono::Utc::now(),
            "role": "user",
            "account_user_id": "viewer",
            "content": { "text": text },
        }))?;
        let snapshot = Snapshot {
            viewer: "viewer".into(),
            dot_member: "dot-member".into(),
            receipt: None,
            viewer_read: None,
            page: Page {
                items: vec![message],
                prev_cursor: None,
                next_cursor: None,
            },
        };
        let parked = matches!(edit, Some("park-untouched" | "park-retyped"));
        if parked {
            app.park_dot();
            let init = app.chatwidget_init_for_forked_or_resumed_thread(
                &mut tui,
                app.config.clone(),
                /*initial_user_message*/ None,
            );
            app.replace_chat_widget(ChatWidget::new_with_app_event(init));
            app.chat_widget.apply_external_edit("Coding draft".into());
        }
        let confirmation = if older_page {
            Event::Older(generation, Ok(snapshot.page))
        } else {
            Event::Refreshed(generation, Ok(snapshot))
        };
        Box::pin(app.handle_dot(&mut tui, &mut server, confirmation)).await?;

        while let Ok(event) = events.try_recv() {
            if let AppEvent::Dot(event) = event {
                Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
            }
        }
        if parked {
            assert_eq!(app.chat_widget.composer_text_with_pending(), "Coding draft");
            let key = app
                .threads
                .dots
                .room
                .as_ref()
                .unwrap()
                .profile
                .messaging_room_id
                .clone();
            let init = app.chatwidget_init_for_forked_or_resumed_thread(
                &mut tui,
                app.config.clone(),
                /*initial_user_message*/ None,
            );
            app.replace_chat_widget(ChatWidget::new_for_dot(init, key, "Juniper"));
            app.pending_thread_switch_resets += 1;
            Box::pin(app.handle_dot(
                &mut tui,
                &mut server,
                Event::PresentHistory(generation, None),
            ))
            .await?;
        }
        assert_eq!(app.chat_widget.composer_text_with_pending(), expected);
        if edit == Some("retype") {
            let screen = render_bottom_popup(&app.chat_widget, /*width*/ 64);
            let draft = screen
                .lines()
                .find(|line| line.contains("Original draft"))
                .unwrap();
            insta::assert_snapshot!(draft.trim(), @"› Original draft 4");
        }
        let room = app.threads.dots.room.as_ref().unwrap();
        assert!(room.retries.is_empty());
        assert!(room.pending_sends.is_empty());
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn submitted_dot_text_survives_switching_before_dispatch_and_failed_retry() -> Result<()> {
    let mut app = make_test_app().await;
    let (mut server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let origin = crate::backend_id::BackendId::new();
    assert_ne!(origin, server.backend_id());
    app.app_event_tx = crate::app_event_sender::AppEventSender::for_app(tx).for_backend(origin);
    install_fixture_dot(&mut app, &mut tui, client);
    assert_eq!(app.chat_widget.view_id().backend_id, Some(origin));
    app.chat_widget.apply_external_edit("question".into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    assert!(app.chat_widget.composer_is_empty());

    // Switch widgets before the queued Send event is handled, as Enter then Ctrl+/ can do.
    app.park_dot();
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_with_app_event(init));
    app.chat_widget.apply_external_edit("coding draft".into());
    let coding = Arc::new(crate::history_cell::PlainHistoryCell::new(vec![
        "Coding output".into(),
    ])) as Arc<dyn HistoryCell>;
    app.transcript_cells = vec![coding.clone()];

    let request = loop {
        let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await?
            .expect("submitted send reaches completion");
        let sent = match &event {
            AppEvent::Dot(Event::Sent {
                request, result, ..
            }) => {
                assert!(result.is_err());
                Some(*request)
            }
            _ => None,
        };
        Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
        if let Some(request) = sent {
            break request;
        }
    };
    assert_eq!(app.chat_widget.composer_text_with_pending(), "coding draft");
    assert_eq!(app.transcript_cells.len(), 1);
    assert!(Arc::ptr_eq(&app.transcript_cells[0], &coding));
    assert_eq!(app.threads.dots.room.as_ref().unwrap().retries.len(), 1);

    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_for_dot(init, "room".into(), "Juniper"));
    assert!(app.restore_next_dot_send());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "question");
    app.chat_widget.apply_external_edit(String::new());
    let (mut release_send, waiting) = tokio::sync::oneshot::channel::<()>();
    let room = app.threads.dots.room.as_mut().unwrap();
    let previous_generation = room.sends.generation;
    room.sends.push(async move {
        let _ = waiting.await;
    });
    app.send_dot_message(
        &mut tui,
        &server,
        "room".into(),
        "question".to_string().into(),
        /*reply_to*/ None,
        /*retry*/ None,
    );
    assert_eq!(
        app.threads.dots.room.as_ref().unwrap().pending_sends[0]
            .message
            .request_id,
        Some(request.to_string())
    );
    let room = app.threads.dots.room.as_ref().unwrap();
    let client = room.client.clone();
    let profile = room.profile.clone();
    app.park_dot();
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_with_app_event(init));
    let reopened = Uuid::new_v4();
    app.chat_widget.opening_dot = Some(crate::dot::Opening {
        generation: reopened,
        source: app.current_displayed_thread_id(),
        target: None,
        displayed: None,
        display_name: None,
        origin: OpenOrigin::Conversation,
        started_at: Instant::now(),
        _task: AbortOnDropHandle::new(tokio::spawn(std::future::pending())),
    });
    let snapshot = Snapshot {
        viewer: "viewer".into(),
        dot_member: "dot-member".into(),
        receipt: None,
        viewer_read: None,
        page: crate::dot::transport::Page {
            items: Vec::new(),
            prev_cursor: None,
            next_cursor: None,
        },
    };
    let subscription = crate::dot::live::Subscription::start(
        client.clone(),
        profile.messaging_room_id.clone(),
        Default::default(),
    );
    let loaded = LoadedRoom {
        client,
        profile,
        initial: Some((snapshot, subscription)),
    };
    Box::pin(app.handle_dot(
        &mut tui,
        &mut server,
        Event::Loaded(reopened, Ok(Some(Box::new(loaded)))),
    ))
    .await?;
    while app.pending_thread_switch_resets != 0 {
        let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await?
            .expect("present reopened room");
        Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
    }
    let room = app.threads.dots.room.as_mut().unwrap();
    assert_eq!(room.generation, reopened);
    assert_eq!(room.sends.generation, previous_generation);
    assert_eq!(
        room.pending_sends[0].message.request_id,
        Some(request.to_string())
    );
    assert!(!release_send.is_closed());
    let (mut release_page, waiting) = tokio::sync::oneshot::channel::<()>();
    room.paging = Some(AbortOnDropHandle::new(tokio::spawn(async move {
        let _ = waiting.await;
    })));
    app.leave_dot(&mut tui, &mut server, /*close*/ true).await?;
    release_send.closed().await;
    release_page.closed().await;
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_for_dot(init, "room".into(), "Juniper"));
    assert!(app.restore_next_dot_send());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "question");
    assert_eq!(
        app.chat_widget.dot_retry_draft.as_ref().unwrap().request,
        request
    );

    let room = app.threads.dots.room.as_mut().unwrap();
    assert_ne!(room.sends.generation, previous_generation);
    room.viewer = "viewer".into();
    let (_send_release, waiting) = tokio::sync::oneshot::channel::<()>();
    room.sends.push(async move {
        let _ = waiting.await;
    });
    let retry = app.chat_widget.dot_retry_draft.take();
    app.send_dot_message(
        &mut tui,
        &server,
        "room".into(),
        "question".into(),
        /*reply_to*/ None,
        retry,
    );
    Box::pin(app.handle_dot(
        &mut tui,
        &mut server,
        Event::Sent {
            generation: previous_generation,
            request,
            result: Err(anyhow::anyhow!("late completion")),
        },
    ))
    .await?;
    let room = app.threads.dots.room.as_ref().unwrap();
    assert_eq!(
        room.pending_sends[0].message.request_id,
        Some(request.to_string())
    );
    assert!(room.retries.is_empty());
    let generation = room.generation;
    let send_generation = room.sends.generation;

    // History can confirm the retry while coding is visible and its POST is still pending.
    app.chat_widget.apply_external_edit(String::new());
    app.park_dot();
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_with_app_event(init));
    app.chat_widget.apply_external_edit("coding draft".into());
    let message = serde_json::from_value(serde_json::json!({
        "id": "delivered",
        "request_id": request,
        "created_at": chrono::Utc::now(),
        "role": "user",
        "account_user_id": "viewer",
        "content": { "text": "question" },
    }))?;
    app.merge_dot_messages(&mut tui, generation, vec![message]);
    Box::pin(app.handle_dot(
        &mut tui,
        &mut server,
        Event::Sent {
            generation: send_generation,
            request,
            result: Err(anyhow::anyhow!("lost POST response")),
        },
    ))
    .await?;
    assert_eq!(app.chat_widget.composer_text_with_pending(), "coding draft");

    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_for_dot(init, "room".into(), "Juniper"));
    app.pending_thread_switch_resets += 1;
    Box::pin(app.handle_dot(
        &mut tui,
        &mut server,
        Event::PresentHistory(generation, None),
    ))
    .await?;
    assert_eq!(app.chat_widget.composer_text_with_pending(), "");
    let room = app.threads.dots.room.as_ref().unwrap();
    assert_eq!(room.messages.last().unwrap().id, "delivered");
    assert!(room.pending_sends.is_empty());
    assert!(room.retries.is_empty());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn identical_dot_sends_keep_distinct_ids_when_close_races_dispatch() -> Result<()> {
    let mut app = make_test_app().await;
    let (mut server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    install_fixture_dot(&mut app, &mut tui, client);
    let (_release, hold) = tokio::sync::oneshot::channel::<()>();
    app.threads
        .dots
        .room
        .as_mut()
        .unwrap()
        .sends
        .push(async move {
            let _ = hold.await;
        });

    app.send_dot_message(
        &mut tui,
        &server,
        "room".into(),
        "OK".into(),
        /*reply_to*/ None,
        /*retry*/ None,
    );
    let room = app.threads.dots.room.as_ref().unwrap();
    let first = Uuid::parse_str(room.pending_sends[0].message.request_id.as_deref().unwrap())?;
    app.leave_dot(&mut tui, &mut server, /*close*/ true).await?;
    app.send_dot_message(
        &mut tui,
        &server,
        "room".into(),
        "OK".into(),
        /*reply_to*/ None,
        /*retry*/ None,
    );

    let room = app.threads.dots.room.as_mut().unwrap();
    room.viewer = "viewer".into();
    room.append_new_messages([serde_json::from_value(serde_json::json!({
        "id": "confirmed",
        "request_id": first,
        "created_at": chrono::Utc::now(),
        "role": "user",
        "account_user_id": "viewer",
        "content": { "text": "OK" },
    }))?]);

    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_for_dot(init, "room".into(), "Juniper"));
    assert!(app.restore_next_dot_send());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "OK");
    assert_ne!(
        app.chat_widget.dot_retry_draft.as_ref().unwrap().request,
        first
    );
    assert_eq!(app.threads.dots.room.as_ref().unwrap().retries.len(), 1);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn queued_dot_send_rechecks_account_after_waiting() -> Result<()> {
    use app_test_support::ChatGptAuthFixture;
    use app_test_support::write_chatgpt_auth;
    use wiremock::MockServer;

    let http = MockServer::start().await;
    let mut app = make_test_app().await;
    let (mut server, client) = connect_fixture_dot(&mut app).await?;
    app.config.chatgpt_base_url = http.uri();
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = crate::app_event_sender::AppEventSender::new(tx);
    install_fixture_dot(&mut app, &mut tui, client);
    let (release, waiting) = tokio::sync::oneshot::channel();
    app.threads
        .dots
        .room
        .as_mut()
        .unwrap()
        .sends
        .push(async move {
            waiting.await.unwrap();
        });
    app.send_dot_message(
        &mut tui,
        &server,
        "room".into(),
        "original account only".to_string().into(),
        /*reply_to*/ None,
        /*retry*/ None,
    );
    write_chatgpt_auth(
        app.config.codex_home.as_path(),
        ChatGptAuthFixture::new("replacement-token")
            .account_id("replacement")
            .chatgpt_account_id("replacement"),
        app.config.cli_auth_credentials_store_mode,
    )
    .expect("replace fixture login");
    release.send(()).unwrap();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await?
            .expect("queued send completes");
        if let AppEvent::Dot(event @ Event::Sent { .. }) = event {
            assert!(matches!(&event, Event::Sent { result: Err(_), .. }));
            Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
            break;
        }
    }
    assert!(http.received_requests().await.unwrap().is_empty());
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "original account only"
    );
    assert_eq!(app.threads.dots.room.as_ref().unwrap().retries.len(), 1);
    server.shutdown().await?;
    Ok(())
}

fn heartbeat(progress: serde_json::Value) -> Update {
    let payload = serde_json::json!({
        "source": {"role": "user", "account_user_id": "dot-member"},
        "typing": false, "progress": progress
    });
    Update::Typing(crate::dot::typing::Heartbeat::from_payload(&payload).unwrap())
}

#[tokio::test]
async fn live_dot_messages_render_before_history_and_reconcile_both_send_orders() -> Result<()> {
    use serde_json::json;

    let mut app = make_test_app().await;
    let (server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    install_fixture_dot(&mut app, &mut tui, client);
    let room = app.threads.dots.room.as_ref().unwrap();
    let generation = room.generation;
    let sends = room.sends.generation;
    let incoming = |id: &str, second: u8, text: &str, request: Option<Uuid>| {
        let at = format!("2026-01-01T00:00:{second:02}Z");
        json!({
            "id": id, "role": "user", "account_user_id": "viewer", "request_id": request,
            "created_at": at, "updated_at": at, "content": {"text": text}
        })
    };
    let rows = |app: &App| {
        app.transcript_cells
            .iter()
            .flat_map(|cell| cell.raw_lines())
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
    };
    let desktop = incoming("desktop", 0, "From Desktop", /*request*/ None);
    app.dot_live_batch(&mut tui, generation, message_batch(&desktop));
    assert_eq!(rows(&app), ["From Desktop"]);
    tui.set_owned_screen(/*owned*/ true)?;
    let area = ratatui::layout::Rect::new(0, 0, 80, 10);
    app.render_transcript(area, &mut ratatui::buffer::Buffer::empty(area));
    app.observe_dot_input(&tui, &TuiEvent::Paste("draft".into()));
    app.acknowledge_visible_dot(&tui);
    let room = app.threads.dots.room.as_ref().unwrap();
    assert_eq!(room.sync.observed.as_deref(), Some("desktop"));
    assert!(
        room.sync.read_task.is_none(),
        "catch up before marking the tail read"
    );
    let mut edit = desktop.clone();
    edit["content"]["text"] = json!("Edited on Desktop");
    edit["updated_at"] = json!("2026-01-01T00:00:10Z");
    app.merge_dot_messages(&mut tui, generation, vec![serde_json::from_value(edit)?]);
    app.dot_live_batch(&mut tui, generation, message_batch(&desktop));

    for (second, text) in [(1, "Push first"), (2, "Ack first")] {
        let request = Uuid::new_v4();
        let sent = incoming(text, second, text, Some(request));
        let local = incoming(&format!("local:{request}"), second, text, Some(request));
        let room = app.threads.dots.room.as_mut().unwrap();
        let pending = Arc::new(serde_json::from_value::<Message>(local)?);
        room.pending_sends.push(pending.into());
        if second == 1 {
            app.dot_live_batch(&mut tui, generation, message_batch(&sent));
            let room = app.threads.dots.room.as_ref().unwrap();
            assert!(room.pending_sends.is_empty());
        }
        let acknowledged = serde_json::from_value(sent.clone())?;
        app.finish_dot_send(&mut tui, sends, request, Ok(acknowledged));
        let mut echo = message_batch(&sent);
        echo.updates.push(heartbeat(json!({
            "request_id": text, "revision": second, "inline": {"emoji": "💭"}
        })));
        app.dot_live_batch(&mut tui, generation, echo);
        let room = app.threads.dots.room.as_ref().unwrap();
        assert!(room.sync.typing.label().is_some(), "{text}");
    }
    let room = app.threads.dots.room.as_ref().unwrap();
    assert!(room.sync.after.is_none());
    assert_eq!(rows(&app), ["Edited on Desktop", "Push first", "Ack first"]);

    // The socket missed the next request. Its progress may beat history.
    let progress =
        heartbeat(json!({"request_id":"recovered","revision":3,"inline":{"emoji":"💭"}}));
    app.dot_live_batch(
        &mut tui,
        generation,
        Batch {
            updates: vec![progress],
            offsets: Default::default(),
        },
    );
    assert!(!render_bottom_popup(&app.chat_widget, /*width*/ 76).contains("💭"));
    let recovered = incoming("recovered", 3, "From history", /*request*/ None);
    app.merge_dot_messages(
        &mut tui,
        generation,
        vec![serde_json::from_value(recovered)?],
    );
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 76).contains("💭"));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn dot_receipt_update_keeps_indexed_cells_correct_after_history_insertion() -> Result<()> {
    let mut app = make_test_app().await;
    let (server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    install_fixture_dot(&mut app, &mut tui, client);
    let message = |index: i64| {
        Arc::new(Message {
            reply_to: None,
            reply_root_message_id: None,
            id: index.to_string(),
            request_id: None,
            created_at: chrono::DateTime::from_timestamp(index, 0).unwrap(),
            updated_at: None,
            account_user_id: Some("viewer".into()),
            role: "user".into(),
            deleted_at: None,
            reactions: None,
            content: crate::dot::transport::Content {
                attachments: Vec::new(),
                text: Some(index.to_string()),
            },
        })
    };
    let header = Arc::new(crate::dot::cell::Header::new(
        "Juniper", /*activity*/ None,
    )) as Arc<dyn HistoryCell>;
    app.transcript_cells.push(header.clone());
    app.threads.dots.room.as_mut().unwrap().messages = (1..=100).map(message).collect();
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    let unchanged = app.transcript_cells[50].clone();
    let room = app.threads.dots.room.as_mut().unwrap();
    room.messages.insert(0, message(0));
    let mut pending = Arc::into_inner(message(101)).unwrap();
    pending.id = "local:101".into();
    pending.request_id = Some("101".into());
    room.pending_sends.push(Arc::new(pending).into());
    app.paint_dot_messages(&mut tui, /*history_page*/ true);
    assert!(Arc::ptr_eq(&app.transcript_cells[0], &header));
    assert!(Arc::ptr_eq(&app.transcript_cells[51], &unchanged));
    let rows: Vec<_> = app
        .transcript_cells
        .iter()
        .filter_map(|cell| {
            DotMessageCell::from_cell(cell.as_ref())
                .map(|cell| (cell.message.id.clone(), cell.receipt.clone()))
        })
        .collect();
    let mut expected: Vec<_> = (0..=100).map(|i| (i.to_string(), None)).collect();
    expected.push(("local:101".into(), Some("Sending…".into())));
    assert_eq!(rows, expected);

    let mut delivered = Arc::into_inner(message(101)).unwrap();
    delivered.request_id = Some("101".into());
    let generation = app.threads.dots.room.as_ref().unwrap().generation;
    app.merge_dot_messages(&mut tui, generation, vec![delivered]);
    let last = DotMessageCell::from_cell(app.transcript_cells.last().unwrap().as_ref()).unwrap();
    assert_eq!(
        (last.message.id.as_str(), last.receipt.as_deref()),
        ("101", Some("Delivered"))
    );
    let painted = app.transcript_cells.clone();
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    assert_eq!(app.transcript_cells.len(), painted.len());
    assert!(
        app.transcript_cells
            .iter()
            .zip(&painted)
            .all(|(a, b)| Arc::ptr_eq(a, b))
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn dot_status_stays_by_the_draft_and_background_updates_stay_out_of_history() -> Result<()> {
    use crate::dot::live::Activity;
    use crate::dot::live::Batch;
    use crate::dot::live::Update;
    use serde_json::json;

    let mut app = make_test_app().await;
    let (mut server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = crate::app_event_sender::AppEventSender::new(tx);
    let id = server.start_thread(&app.config).await?.session.thread_id;
    app.bind_task_root(id);
    let archive = crate::app_event::AgentsOverviewAction::Archive;
    Box::pin(app.run_agents_overview_action(&mut tui, &mut server, id, archive)).await?;
    install_fixture_dot(&mut app, &mut tui, client);
    app.chat_widget.local_settings.tui.animations = false;
    app.chat_widget.apply_external_edit("Dot draft".into());
    app.threads.dots.origin = Some(id);
    let view = app.chat_widget.view_id().clone();
    let input = app.chat_widget.capture_thread_input_state();
    app.drain_archives(&mut tui, &mut server).await?;
    assert_eq!(app.chat_widget.view_id(), &view);
    assert_eq!(app.chat_widget.capture_thread_input_state(), input);
    assert_eq!(app.root_thread_id(), None);
    assert_eq!(app.threads.dots.origin, None);
    assert_eq!(app.reconnect_thread_id(), None);
    let generation = app.threads.dots.room.as_ref().unwrap().generation;

    let batch = Batch {
        updates: vec![
            Update::Activity(Some(Activity::Working)),
            heartbeat(json!({"request_id": "request", "revision": 1,
                "inline": {"image": {"type": "emoji", "emoji": "💭"}}})),
        ],
        offsets: Default::default(),
    };
    Box::pin(app.handle_dot(&mut tui, &mut server, Event::Live(generation, batch))).await?;
    app.chat_widget.handle_server_notification(
        ServerNotification::SkillsChanged(codex_app_server_protocol::SkillsChangedNotification {}),
        /*replay_kind*/ None,
    );
    app.chat_widget
        .add_info_message("Return to your coding thread".into(), /*hint*/ None);
    let mut history = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = event {
            history.extend(cell.raw_lines().into_iter().map(|line| line.to_string()));
        } else if matches!(event, AppEvent::CodexOp(_)) {
            app.handle_event(&mut tui, &mut server, event).await?;
        }
    }
    assert_eq!(history, ["• Return to your coding thread"]);

    let screen = render_bottom_popup(&app.chat_widget, /*width*/ 76);
    let visible = screen
        .lines()
        .filter_map(|line| {
            if line.contains("● ● ●") || line.contains("Dot draft") {
                Some(line)
            } else {
                line.find("Dot · ").map(|start| &line[start..])
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    // The HTTP refresh can store the reply before its dismissal reaches the socket.
    let body = json!({
        "id": "reply", "account_user_id": "dot-member", "role": "user",
        "created_at": "2026-01-01T00:00:00Z", "content": {"text": "On it"}
    });
    app.merge_dot_messages(
        &mut tui,
        generation,
        vec![serde_json::from_value(body.clone())?],
    );
    let dismissal = json!({"hide_indicator": true, "message": body});
    let reply = || Update::Added(AddedMessage::from_payload(&dismissal));
    let mut show = |updates| {
        let batch = Batch {
            updates,
            offsets: Default::default(),
        };
        app.dot_live_batch(&mut tui, generation, batch);
        render_bottom_popup(&app.chat_widget, /*width*/ 76)
            .lines()
            .find(|line| line.contains("● ● ●"))
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let interim = show(vec![
        Update::Added(AddedMessage::from_payload(&json!({"message":body}))),
        Update::Added(AddedMessage::from_payload(
            &json!({"message":body, "hide_indicator":false}),
        )),
    ]);
    assert_eq!(show(vec![reply()]), "");
    let image = json!({"image":{"type":"url","url":"https://example.com/icon.png"}});
    let stale = heartbeat(json!({"request_id":"request","revision":2,"inline":image}));
    assert_eq!(show(vec![stale]), "");
    let continuing = |revision, inline| {
        heartbeat(json!({
            "request_id":"request", "revision":revision, "after_reply_message_id":"reply", "inline":inline
        }))
    };
    let working = show(vec![continuing(3, image.clone())]);
    assert_eq!(show(vec![reply()]), working);
    let label = json!({"image": image["image"], "emoji": "📬", "text": "Checking\nmail"});
    let labeled = show(vec![continuing(4, label)]);
    let next = heartbeat(json!({
        "request_id":"request", "revision":5, "after_reply_message_id":"second",
        "inline":{"text":"", "short_text":"Checking repairs"}
    }));
    let waiting = show(vec![next]);
    let second = Update::Added(AddedMessage::from_payload(&json!({
        "hide_indicator": true,
        "message":{"id":"second", "account_user_id":"dot-member", "created_at":"2026-01-01T00:00:01Z"}
    })));
    let resumed = show(vec![second]);
    let stop = heartbeat(json!({"request_id":"request", "revision":6, "inline":null}));
    let stopped = show(vec![stop, continuing(4, image)]);
    assert_eq!(
        [interim, waiting, resumed, stopped],
        [
            "💭  ● ● ●",
            "📬  ● ● ● Checking mail",
            "● ● ● Checking repairs",
            ""
        ]
    );

    // Progress can arrive before the corresponding message from another device.
    let request = |id: &str, at: &str| {
        Update::Added(AddedMessage::from_payload(&json!({
            "message": {"id": id, "account_user_id": "viewer", "created_at": at}
        })))
    };
    let early = heartbeat(json!({
        "request_id":"next", "revision":7, "inline":{"emoji":"💭"}
    }));
    assert_eq!(
        show(vec![request("request", "2026-01-01T00:00:01Z"), early]),
        ""
    );
    assert_eq!(
        show(vec![request("next", "2026-01-01T00:00:02Z")]),
        "💭  ● ● ●"
    );
    assert_eq!(show(vec![Update::Disconnected]), "");

    // A first, late progress update must respect an already displayed reply.
    let late = heartbeat(json!({"request_id":"request", "revision":1, "inline":{"emoji":"💭"}}));
    assert_eq!(
        show(vec![
            Update::Activity(Some(Activity::Working)),
            request("request", "2025-12-31T23:59:59Z"),
            reply(),
            late
        ]),
        ""
    );

    insta::assert_snapshot!(format!("{visible}\n---\n{working}\n{labeled}"), @"
              💭  ● ● ●
    › Dot draft
    Dot · working · ⌃/ to switch · ⌃c to close
    ---
    ● ● ●
    📬  ● ● ● Checking mail
    ");
    assert_eq!(app.chat_widget.composer_text_with_pending(), "Dot draft");

    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn dot_reaction_survives_an_older_read_until_a_fresh_read_reconciles_it() -> Result<()> {
    let http = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(503).set_body_json(serde_json::json!({
                "detail": {"code": "aeon_reaction_delivery_unconfirmed", "message_id": "message"}
            })),
        )
        .mount(&http)
        .await;
    let mut app = make_test_app().await;
    let (mut server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.config.chatgpt_base_url = http.uri();
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = crate::app_event_sender::AppEventSender::new(tx);
    install_fixture_dot(&mut app, &mut tui, client);
    let mut config = codex_config::types::TuiKeymap::default();
    config.list.accept = Some(codex_config::types::KeybindingsSpec::Many(vec![
        codex_config::types::KeybindingSpec("enter".into()),
        codex_config::types::KeybindingSpec("ctrl-x y".into()),
    ]));
    app.keymap = crate::keymap::RuntimeKeymap::from_config(&config).unwrap();
    app.update_chat_keymap(config);
    let message: Message = serde_json::from_value(serde_json::json!({
        "id": "message", "created_at": "2026-10-28T10:00:00Z", "role": "user",
        "account_user_id": "dot-member", "content": {"text": "Ready for review."},
        "reply_to": {"message_id": "root"}
    }))?;
    let room = app.threads.dots.room.as_mut().unwrap();
    room.messages.push(Arc::new(message.clone()));
    room.reply_histories
        .push(reply_history::ReplyThreadHistory::new("root".into()));
    room.store_messages([message.clone()], history::Window::Replies(0));
    let generation = room.generation;
    room.sync.retry();
    room.start_read(&app.app_event_tx);
    app.start_dot_reaction(
        &mut tui,
        &server,
        generation,
        message.id.clone(),
        Some("👍".into()),
    );
    while let Some(event) = events.recv().await {
        if let AppEvent::Dot(Event::ReactionFinished(id, attempt, delivery)) = event {
            assert!(delivery.is_ok());
            app.finish_dot_reaction(&mut tui, id, attempt, delivery);
            break;
        }
    }
    let mut expected = message.clone();
    expected.set_reaction("viewer", Some("👍"));
    let room = app.threads.dots.room.as_ref().unwrap();
    assert_eq!(
        room.reply_histories[0].replies[&message.id].reactions,
        expected.reactions
    );
    for incoming in [&message, &expected] {
        app.finish_dot_snapshot(
            &mut tui,
            generation,
            Ok(Snapshot {
                viewer: "viewer".into(),
                dot_member: "dot-member".into(),
                receipt: None,
                viewer_read: None,
                page: crate::dot::transport::Page {
                    items: vec![incoming.clone()],
                    prev_cursor: None,
                    next_cursor: None,
                },
            }),
        );
        let room = app.threads.dots.room.as_mut().unwrap();
        assert_eq!(room.messages[0].reactions, expected.reactions);
        assert_eq!(
            room.reply_histories[0].replies[&message.id].reactions,
            expected.reactions
        );
        room.sync.retry();
        room.start_read(&app.app_event_tx);
    }
    // The same emoji retries delivery after history confirms the save.
    let prefix = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
    let suffix = KeyCode::Char('y').into();
    for event in [
        TuiEvent::Key(KeyCode::Char('+').into()),
        TuiEvent::Key(prefix),
        TuiEvent::FocusLost,
        TuiEvent::FocusGained,
        TuiEvent::Key(suffix),
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    assert!(
        app.chat_widget
            .active_view_is(crate::dot::reactions::PICKER_ID)
    );
    for event in [
        TuiEvent::Key(KeyCode::Backspace.into()),
        TuiEvent::Key(prefix),
        TuiEvent::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Moved,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }),
        TuiEvent::Key(suffix),
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    let retry = std::iter::from_fn(|| events.try_recv().ok()).find_map(|event| match event {
        AppEvent::Dot(Event::React(_, id, emoji)) => Some((id, emoji)),
        _ => None,
    });
    assert_eq!(retry, Some((message.id.clone(), Some("👍".into()))));
    app.merge_dot_messages(&mut tui, generation, vec![message]);
    let room = app.threads.dots.room.as_ref().unwrap();
    assert_eq!(room.messages[0].reactions, None);
    assert!(room.reactions.is_empty());
    for (code, draft) in [
        (KeyCode::Char('+'), ""),
        (KeyCode::Esc, "+"),
        (KeyCode::Char('+'), "++"),
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(code.into()))).await?;
        app.chat_widget.flush_pending_composer_input();
        assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    }
    server.shutdown().await?;
    Ok(())
}

pub(super) fn install_fixture_dot(app: &mut App, tui: &mut tui::Tui, client: Client) {
    app.config.features.enable(Feature::TuiDots).unwrap();
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_for_dot(init, "room".into(), "Juniper"));
    app.threads.dots.room = Some(Room {
        history: HistoryState::Presented,
        previews: Default::default(),
        reactions: HashMap::new(),
        profile: Profile {
            id: "dot".into(),
            display_name: "Juniper".into(),
            messaging_room_id: "room".into(),
        },
        client,
        input: None,
        retry_draft: None,
        reply_histories: Vec::new(),
        reply_target: None,
        reply_draft_source: None,
        bookmark: None,
        sync: Default::default(),
        generation: Uuid::new_v4(),
        links: Default::default(),
        messages: Vec::new(),
        pending_sends: Vec::new(),
        sends: sending::SendQueue::default(),
        viewer: "viewer".into(),
        before: None,
        paging: None,
        member: "dot-member".into(),
        retries: VecDeque::new(),
    });
}

pub(super) async fn connect_fixture_dot(app: &mut App) -> Result<(AppServerSession, Client)> {
    app.config.chatgpt_base_url = "http://127.0.0.1:1".into();
    let _ = seed_dot_login(app);
    let server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let client = Client::connect(&app.config, &server.request_handle())
        .await
        .expect("connect with fixture login");
    Ok((server, client))
}
#[tokio::test]
async fn only_visible_room_files_request_a_preview_and_stale_results_are_ignored() -> Result<()> {
    use crate::history_cell::HistoryRenderMode;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use serde_json::json;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::path;

    let mut app = make_test_app().await;
    let http = MockServer::start().await;
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(80, 64).write_to(&mut png, image::ImageFormat::Png)?;
    Mock::given(path("/backend-api/messaging/rooms/room/files/visible"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&http)
        .await;
    Mock::given(path("/backend-api/messaging/rooms/room/files/visible"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name":"chart.png", "id": "visible", "mime_type":"Image/PNG", "download_url":"/estuary/content?id=one"
        }))).expect(1).mount(&http).await;
    Mock::given(path("/backend-api/estuary/content"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .expect(1)
        .mount(&http)
        .await;
    Mock::given(path("/backend-api/estuary/content"))
        .and(wiremock::matchers::header_exists("authorization"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(png.into_inner()))
        .expect(1)
        .mount(&http)
        .await;
    app.config.chatgpt_base_url = format!("{}/backend-api", http.uri());
    seed_dot_login(&app);
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let client = Client::connect(&app.config, &server.request_handle())
        .await
        .unwrap();
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    install_fixture_dot(&mut app, &mut tui, client);
    let generation = app.threads.dots.room.as_ref().unwrap().generation;
    let message = serde_json::from_value(json!({
        "id":"files","created_at":chrono::Utc::now(),"role":"user","account_user_id":"dot-member",
        "content":{"attachments":[
            {"type":"file","file_id":"hidden","file":{"name":"older.png"}},
            {"type":"file","file_id":"visible","file":{"name":"previous.png","mime_type":42}},
            {"type":"file","file_id":"visible","file":{"mime_type":"application/-png"}},
            {"type":"file","file_id":"pdf1","file":{"name":"other.pdf","mime_type":"application/pdf"}},
            {"type":"file","file_id":"pdf","file":{"name":"note.pdf","mime_type":"application/pdf"}}
        ]}
    }))?;
    app.merge_dot_messages(&mut tui, generation, vec![message]);
    let area = Rect::new(0, 0, 60, 2);
    let paint = |app: &mut App| {
        let mut buffer = Buffer::empty(area);
        let thread = app.thread_views.current_mut();
        thread
            .transcript_view
            .render(area, &mut buffer, &thread.transcript_cells);
        crate::app::owned_transcript::tests::buffer_text(&buffer)
    };
    app.transcript_view.image_protocol = None;
    app.transcript_view.set_dot_test_size(Some((8, 16)));
    paint(&mut app);
    assert!(app.transcript_view.visible_dot_files().is_empty());
    // The TUI downloads these bytes locally even when the coding executor is remote.
    app.environment_manager = Arc::new(
        EnvironmentManager::create_for_tests(
            Some("ws://127.0.0.1:8765".to_string()),
            /*local_runtime_paths*/ None,
        )
        .await,
    );
    tui.probed_kitty_graphics = Some(true);
    app.render_owned_transcript(
        &mut tui,
        ratatui::layout::Size::new(/*width*/ 60, /*height*/ 12),
    )?;
    paint(&mut app);
    assert!(app.transcript_view.visible_dot_files().is_empty());
    let thread = app.thread_views.current_mut();
    // Ctrl+T in raw output can show a file label on a graphics-capable terminal.
    thread
        .transcript_view
        .set_presentation(/*detailed*/ true, HistoryRenderMode::Raw);
    thread
        .transcript_view
        .scroll(&thread.transcript_cells, /*rows*/ -1);
    let before = paint(&mut app);
    assert!(before.contains("Attachment"), "{before}");
    app.request_dot_previews(&tui);
    assert!(app.transcript_view.visible_dot_files().is_empty());
    assert!(http.received_requests().await.unwrap().is_empty());
    app.transcript_view
        .set_presentation(/*detailed*/ true, HistoryRenderMode::Rich);
    assert_eq!(paint(&mut app), before);
    assert_eq!(app.transcript_view.visible_dot_files(), ["visible"]);
    app.request_dot_previews(&tui);
    app.request_dot_previews(&tui);
    loop {
        if let AppEvent::Dot(Event::FilePreview(job, id, preview)) =
            tokio::time::timeout(Duration::from_secs(10), events.recv())
                .await?
                .unwrap()
        {
            assert!(
                matches!(&preview, Some(crate::dot::transport::ReceivedFile::Image(p)) if p.name.as_deref() == Some("chart.png"))
            );
            app.finish_dot_preview(&mut tui, Uuid::new_v4(), id.clone(), preview.clone());
            paint(&mut app);
            assert!(app.transcript_view.image_placements().is_empty());
            Box::pin(app.handle_dot(&mut tui, &mut server, Event::FilePreview(job, id, preview)))
                .await?;
            break;
        }
    }
    let after = paint(&mut app);
    assert_eq!(app.transcript_view.visible_dot_files(), ["visible"]);
    let placements = app.transcript_view.image_placements();
    assert_eq!(placements.len(), 1);
    assert_eq!((placements[0].area.y, placements[0].first_row), (1, 0));
    insta::assert_snapshot!(
        "received_dot_attachment",
        format!("{before}\n---\n{after}\nThumbnail {:?}", placements[0].area)
    );
    // An earlier file in the same message gains pixels while we are reading the second.
    let room = app.threads.dots.room.as_mut().unwrap();
    let message = Arc::make_mut(&mut room.messages[0]);
    let crate::dot::transport::Attachment::File { preview, .. } =
        &mut message.content.attachments[0]
    else {
        panic!("first attachment")
    };
    *preview = Some(crate::dot::transport::Preview::new(
        image::DynamicImage::new_rgb8(80, 64),
        /*name*/ None,
    ));
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    assert_eq!(paint(&mut app), after);
    // Move into the thumbnail, then replace a preceding file before the next draw.
    let thread = app.thread_views.current_mut();
    thread
        .transcript_view
        .scroll(&thread.transcript_cells, /*rows*/ 1);
    let room = app.threads.dots.room.as_mut().unwrap();
    Arc::make_mut(&mut room.messages[0])
        .content
        .attachments
        .remove(0);
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    paint(&mut app);
    assert_eq!(app.transcript_view.image_placements()[0].area.y, 0);
    app.request_dot_previews(&tui);
    // The resolved name outlives the bounded pixel cache. The explicit name wins
    // on the other occurrence, even though its media type was malformed.
    let room = app.threads.dots.room.as_mut().unwrap();
    let fresh = (*room.messages[0]).clone();
    let placeholder = crate::dot::transport::Preview::new(
        image::DynamicImage::new_rgb8(1, 1),
        /*name*/ None,
    );
    for i in 0..64 {
        room.previews
            .insert(format!("later-{i}"), Some(placeholder.clone()));
    }
    app.merge_dot_messages(&mut tui, generation, vec![fresh]);
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    let labels = app
        .transcript_cells
        .iter()
        .flat_map(|cell| cell.display_lines(/*width*/ 60))
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        labels.contains("previous.png") && labels.contains("chart.png"),
        "{labels}"
    );
    // Metadata can name an unsupported image even when no pixels can be decoded.
    Mock::given(path("/backend-api/messaging/rooms/room/files/photo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id":"photo", "name":"photo.heic", "mime_type":"image/heic",
            "download_url":"/estuary/decryption_proxy?id=photo"
        })))
        .mount(&http)
        .await;
    Mock::given(path("/backend-api/estuary/decryption_proxy"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"\0\0\0\x18ftypheic".to_vec()))
        .expect(1)
        .mount(&http)
        .await;
    let room = app.threads.dots.room.as_ref().unwrap();
    let file = room
        .client
        .download_preview(
            "room",
            "photo",
            &app.threads.dots.decoder,
            &Default::default(),
        )
        .await;
    assert!(
        matches!(file, Some(crate::dot::transport::ReceivedFile::Label(name)) if name == "photo.heic")
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn reconnect_retains_the_publication_identity_of_a_replaced_image() -> Result<()> {
    use serde_json::json;
    use std::time::Duration;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::body_json;
    use wiremock::matchers::method;
    use wiremock::matchers::path;

    let mut app = make_test_app().await;
    let http = MockServer::start().await;
    for id in ["original", "replacement"] {
        Mock::given(method("POST"))
            .and(path("/messaging/rooms/room/files"))
            .and(move |request: &wiremock::Request| {
                let body = String::from_utf8_lossy(&request.body);
                body.contains("filename=\"retry.heic\"")
                    && body.contains(if id == "original" {
                        "Content-Type: image/heic"
                    } else {
                        "Content-Type: image/png"
                    })
            })
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": id})))
            .up_to_n_times(1)
            .expect(1)
            .mount(&http)
            .await;
    }
    app.config.chatgpt_base_url = http.uri();
    let token = seed_dot_login(&app);
    let (mut server, rpc) = connect_with_stable_fixture_login(
        token,
        crate::app_server_session::ThreadParamsMode::Embedded,
    )
    .await?;
    let client = Client::connect(&app.config, &server.request_handle())
        .await
        .expect("connect with fixture login");
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    install_fixture_dot(&mut app, &mut tui, client);
    tui.probed_kitty_graphics = Some(true);
    let source = app.config.codex_home.join("retry.heic");
    std::fs::write(&source, b"\0\0\0\x18ftypheicoriginal")?;
    app.chat_widget.handle_paste(source.display().to_string());
    app.chat_widget.handle_paste("Hello".into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let draft = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::Dot(Event::Send { draft, .. }) => Some(*draft),
            _ => None,
        })
        .expect("pasted image");
    std::fs::remove_file(source)?;
    let file = &draft.local_images[0].path;
    let submit = |app: &mut App, tui: &mut tui::Tui, server: &AppServerSession| {
        app.send_dot_message(
            tui,
            server,
            "room".into(),
            draft.clone(),
            /*reply_to*/ None,
            /*retry*/ None,
        );
    };

    let mut published = Vec::new();
    for _ in 0..2 {
        if let Some(original) = published.first() {
            // The replacement has different bytes and a decodable format, even with the same name.
            image::RgbImage::from_pixel(8, 8, image::Rgb([255, 0, 0]))
                .save_with_format(file, image::ImageFormat::Png)?;
            // Interrupt a replacement before its bytes have been checked. An
            // acknowledgement for the original must leave the replacement queued.
            submit(&mut app, &mut tui, &server);
            app.retain_unconfirmed_dot_sends();
            let ack = serde_json::from_value(json!({
                "id": "old", "account_user_id": "viewer", "created_at": "2026-10-24T10:00:00Z",
                "request_id": original, "role": "user"
            }))?;
            let generation = app.threads.dots.room.as_ref().unwrap().generation;
            app.merge_dot_messages(&mut tui, generation, vec![ack]);
            assert_eq!(
                app.threads.dots.room.as_ref().unwrap().retries[0].draft,
                draft
            );
        }
        submit(&mut app, &mut tui, &server);
        let status = |app: &App| {
            app.threads.dots.room.as_ref().unwrap().pending_sends[0]
                .uploading()
                .unwrap()
        };
        let mut progress = vec![status(&app)];
        loop {
            if let AppEvent::Dot(
                event @ Event::ImageUploadProgress {
                    request, completed, ..
                },
            ) = tokio::time::timeout(Duration::from_secs(10), events.recv())
                .await?
                .unwrap()
            {
                Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
                if completed == 1 {
                    published.push(request);
                    break;
                }
                progress.push(status(&app));
            }
        }
        insta::allow_duplicates! {
            insta::assert_snapshot!(progress.join(" → "), @"Queued → Uploading image 1 of 1…");
        }
        // Reconnect after the room records the publication and before the result arrives.
        app.retain_unconfirmed_dot_sends();
    }
    let replacement = published[1];
    assert_ne!(replacement, published[0]);
    Mock::given(method("POST"))
        .and(path("/messaging/rooms/room/messages"))
        .and(body_json(json!({
            "content":{"text":"Hello", "attachments":[{"type":"file","file_id":"replacement"}]},
            "request_id":replacement,"idempotency_token":replacement
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "new", "account_user_id": "viewer", "created_at": "2026-10-24T10:00:01Z",
            "request_id": replacement, "role":"user",
            "content":{"attachments":[{"type":"file","file_id":"replacement","file":{"name":"retry.heic"}}]}
        })))
        .expect(1)
        .mount(&http)
        .await;
    assert!(app.restore_next_dot_send());
    let ack = serde_json::from_value(json!({
        "id": "new", "account_user_id": "viewer", "created_at": "2026-10-24T10:00:01Z",
        "request_id": replacement, "role":"user"
    }))?;
    let generation = app.threads.dots.room.as_ref().unwrap().generation;
    app.merge_dot_messages(&mut tui, generation, vec![ack]);
    assert!(app.threads.dots.room.as_ref().unwrap().retries.is_empty());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    // Deliver the preview only after Sent removed its pending message, regardless
    // of which worker wins the race. Stale jobs from earlier attempts cannot help.
    let current = app.threads.dots.room.as_ref().unwrap().sends.generation;
    let mut pixels = None;
    let mut sent = None;
    while pixels.is_none() || sent.is_none() {
        let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await?
            .unwrap();
        if let AppEvent::Dot(event) = event {
            if matches!(event, Event::UploadPreview { generation, .. } if generation == current) {
                pixels = Some(event);
                continue;
            }
            if let Event::Sent {
                generation, result, ..
            } = &event
                && *generation == current
            {
                sent = Some(
                    result
                        .as_ref()
                        .expect("published replacement")
                        .as_ref()
                        .clone(),
                );
            }
            Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
        }
    }
    assert!(
        app.threads
            .dots
            .room
            .as_ref()
            .unwrap()
            .pending_sends
            .is_empty()
    );
    app.transcript_reflow.clear_pending_reflow();
    Box::pin(app.handle_dot(&mut tui, &mut server, pixels.unwrap())).await?;
    assert!(!app.transcript_reflow.has_pending_reflow());
    let message = sent.unwrap();
    assert_eq!(message.id, "new");
    let room = app.threads.dots.room.as_ref().unwrap();
    let cell = room.previews.decorate(Arc::new(message));
    let crate::dot::transport::Attachment::File {
        preview: Some(preview),
        ..
    } = &cell.content.attachments[0]
    else {
        panic!("replacement lost its preview")
    };
    assert_eq!(
        preview.pixels.image.to_rgb8().get_pixel(0, 0).0,
        [255, 0, 0]
    );
    server.shutdown().await?;
    tokio::time::timeout(Duration::from_secs(10), rpc).await???;
    Ok(())
}
