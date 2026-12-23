//! Older page completion preserves answer order, navigation intent, and pending request ownership.

use super::session_lifecycle_requests::start_recording_app_server;
use super::*;
use crate::pager_overlay::TranscriptHistoryState;
use app_test_support::create_fake_paginated_rollout;
use app_test_support::rollout_path;
use chrono::TimeZone;
use codex_app_server_protocol::ThreadItemsListResponse;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserMessageItem;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::user_input::UserInput as CoreUserInput;
use codex_state::SqliteConfig;
use pretty_assertions::assert_eq;

pub(super) async fn completed_history_app(
    names: &[&str],
) -> Result<(Box<App>, tempfile::TempDir, ThreadId)> {
    let mut app = make_test_app().await;
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite = SqliteConfig::new_for_testing(codex_home.path().abs());
    // The inline scrollback row cap fixes the page boundary used by this regression.
    app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Terminal;
    app.local_settings.tui.alternate_screen = codex_config::types::AltScreenMode::Never;
    app.local_settings.tui.terminal_resize_reflow_max_rows = Some(2);
    let completed_at = chrono::Local
        .with_ymd_and_hms(
            /*year*/ 2000, /*month*/ 9, /*day*/ 6, /*hour*/ 14,
            /*min*/ 32, /*sec*/ 0,
        )
        .single()
        .expect("unambiguous local completion time");
    let timestamp = completed_at.to_rfc3339();
    let filename_timestamp = "2000-09-06T14-32-00";
    let thread_id = create_fake_paginated_rollout(
        codex_home.path(),
        filename_timestamp,
        &timestamp,
        "completed pagination",
        Some(app.config.model_provider_id.as_str()),
        /*git_info*/ None,
    )
    .map_err(|error| color_eyre::eyre::eyre!(error))?;
    let path = rollout_path(codex_home.path(), filename_timestamp, &thread_id);
    let thread_id = ThreadId::from_string(&thread_id)?;
    let mut records = std::fs::read_to_string(&path)?
        .lines()
        .take(/*n*/ 1)
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    for (index, name) in names.iter().enumerate() {
        let turn_id = format!("turn-{index}");
        let finished = completed_at.timestamp() + index as i64 * 60;
        let mut events = vec![EventMsg::TurnStarted(TurnStartedEvent {
            turn_attribution: None,
            turn_id: turn_id.clone(),
            client_turn_id: None,
            root_turn_id: None,
            trace_id: None,
            started_at: Some(finished - 125),
            model_context_window: None,
            collaboration_mode_kind: Default::default(),
        })];
        let items = [
            TurnItem::UserMessage(UserMessageItem {
                id: format!("prompt-{index}"),
                client_id: None,
                content: vec![CoreUserInput::Text {
                    text: format!("{name} prompt"),
                    text_elements: Vec::new(),
                }],
            }),
            TurnItem::AgentMessage(AgentMessageItem {
                file_environment: None,
                moderation: None,
                id: format!("answer-{index}"),
                content: vec![AgentMessageContent::Text {
                    text: format!("{name} answer"),
                }],
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
                content_format: None,
                rendering: None,
            }),
        ];
        events.extend(items.into_iter().map(|item| {
            EventMsg::ItemCompleted(ItemCompletedEvent {
                content_token_count: None,
                thread_id,
                turn_id: turn_id.clone(),
                item,
                started_at_ms: None,
                completed_at_ms: finished * 1_000,
            })
        }));
        events.push(EventMsg::TurnComplete(TurnCompleteEvent {
            root_turn_id: None,
            turn_id,
            client_turn_id: None,
            last_agent_message: Some(format!("{name} answer")),
            error: None,
            started_at: Some(finished - 125),
            completed_at: Some(finished),
            duration_ms: Some(125_000),
            time_to_first_token_ms: None,
        }));
        for event in events {
            records.push(serde_json::json!({
                "timestamp": timestamp,
                "ordinal": records.len(),
                "type": "event_msg",
                "payload": event,
            }));
        }
    }
    let records = records
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(path, format!("{records}\n"))?;
    Ok((app, codex_home, thread_id))
}

#[tokio::test]
async fn older_page_updates_the_parked_parent_without_moving_focus() -> Result<()> {
    let (mut app, _codex_home, thread_id) =
        completed_history_app(&["Oldest", "Middle", "Newest"]).await?;
    let mut app_server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let started = app_server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            thread_id,
            crate::app_server_session::ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    let (event_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = crate::app_event_sender::AppEventSender::for_app(event_tx);
    app.bind_test_backend(app_server.backend_id());
    let mut tui = crate::tui::test_support::make_test_tui()?;
    enable_side_retention(&mut app)?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.replace_chat_widget_with_app_server_thread(
        &mut tui,
        started,
        session_lifecycle::ThreadAttachPresentation::SessionLineage,
        /*initial_user_message*/ None,
    )
    .await?;
    drain_app_events(&mut app, &mut tui, &mut app_server, &mut events).await?;

    let started = app_server.start_thread(&app.config).await?;
    let child = started.session.thread_id;
    app.ensure_thread_channel(child)
        .store
        .lock()
        .await
        .set_session(started.session, started.turns);
    app.threads
        .side_threads
        .insert(child, SideThreadState::new(thread_id));
    app.select_agent_thread(&mut tui, &mut app_server, child)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut app_server, &mut events).await?;
    app.sidebar_mut().show(
        sidebar::SidebarContent::Chat(child),
        sidebar::PaneFocus::Sidebar,
    );
    let size = Size::new(/*width*/ 120, /*height*/ 18);
    tui.terminal = crate::tui::Terminal::with_screen_size_and_cursor_position_for_test(
        ratatui::backend::CrosstermBackend::new(std::io::stdout()),
        size,
        Default::default(),
    );
    side_frame(&mut app, &mut tui, size)?;
    let wheel = mouse(MouseEventKind::ScrollUp, /*column*/ 4, /*row*/ 3);
    for _ in 0..3 {
        assert!(app.handle_owned_transcript_event(&mut tui, &mut app_server, &wheel)?);
    }
    let mut first_page = true;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), events.recv())
            .await?
            .expect("wheel on the parent requests its older page");
        if first_page && let AppEvent::OlderThreadHistoryLoaded { cursor, .. } = &event {
            // Keep a real continuation cursor but model a page with no visible rows.
            let mut page = app_server
                .thread_items_page(
                    thread_id,
                    /*turn_id*/ None,
                    Some(cursor.clone()),
                    /*limit*/ 1,
                )
                .await?;
            let next = page.next_cursor.clone().expect("another page");
            page.data.clear();
            app.handle_older_history_page(&mut tui, &mut app_server, thread_id, cursor, Ok(page))
                .await?;
            assert!(app_server.is_older_history_page_pending(thread_id, &next));
            assert!(side_frame(&mut app, &mut tui, size)?.contains("Loading earlier messages"));
            first_page = false;
            continue;
        }
        let loaded = matches!(event, AppEvent::OlderThreadHistoryLoaded { .. });
        if loaded {
            // The request can finish while the focused thread is replaying its own history.
            app.pending_thread_switch_resets += 1;
        }
        boxed_future!(app.handle_event(&mut tui, &mut app_server, event)).await?;
        if loaded {
            break;
        }
    }

    assert_eq!(app.chat_widget.thread_id(), Some(child));
    let parent = app
        .thread_views
        .get(app.thread_view_key(thread_id))
        .expect("retained parent");
    let text = parent
        .transcript_cells
        .iter()
        .flat_map(|cell| cell.display_lines(/*width*/ 100))
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Oldest answer"), "{text}");
    assert_eq!(
        parent.transcript_view.history,
        TranscriptHistoryState::Complete
    );
    assert!(!parent.scrollback_has_older_history);
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn older_pagination_completion_footers_follow_answers_without_overlap_duplicates()
-> Result<()> {
    let (mut app, codex_home, thread_id) =
        completed_history_app(&["Oldest", "Middle", "Newest"]).await?;
    // Reuse an item ID across turns without changing the expected transcript.
    let path = rollout_path(
        codex_home.path(),
        "2000-09-06T14-32-00",
        &thread_id.to_string(),
    );
    std::fs::write(
        &path,
        std::fs::read_to_string(&path)?.replace("answer-0", "prompt-1"),
    )?;
    let (mut app_server, _requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let started = app_server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            thread_id,
            crate::app_server_session::ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    app.bind_test_backend(app_server.backend_id());
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    // Snapshot only the prepended pages; the newest turn is already hydrated in the store.
    app.local_settings.tui.terminal_resize_reflow_max_rows = None;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.open_transcript_overlay(&mut tui);
    let mut overlapping_answer = None;
    let mut snapshots = Vec::new();
    for limit in [1, 100] {
        let cursor = app_server
            .begin_older_history_page(thread_id)
            .expect("older page");
        let mut page: ThreadItemsListResponse = app_server
            .thread_items_page(
                thread_id,
                /*turn_id*/ None,
                Some(cursor.clone()),
                limit,
            )
            .await?;
        if let Some(answer) = overlapping_answer.take() {
            // The later response repeats the preceding page's completed answer.
            page.data.insert(/*index*/ 0, answer);
        } else {
            overlapping_answer = page.data.first().cloned();
        }
        app.handle_older_history_page(&mut tui, &mut app_server, thread_id, &cursor, Ok(page))
            .await?;
        snapshots.push(
            app.render_transcript_lines_for_reflow(/*width*/ 80)
                .lines
                .iter()
                .map(rendered_line_text)
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    // Canonicalize the fixture's afternoon clock while retaining minute differences.
    let afternoon_clock = regex_lite::Regex::new(r"at 14:(\d\d)").unwrap();
    insta::assert_snapshot!(afternoon_clock.replace_all(
        &snapshots.join("\n\n--- next overlapping page ---\n\n"),
        "at 2:$1 PM",
    ));
    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn beginning_navigation_holds_the_view_until_the_last_page_arrives() -> Result<()> {
    for initial_scroll in [0, -1] {
        let (mut app, _codex_home, thread_id) =
            completed_history_app(&["Oldest", "Middle", "Newest"]).await?;
        let (mut app_server, _requests, proxy) = start_recording_app_server(
            &app.config,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
        )
        .await?;
        let started = app_server
            .resume_thread(
                &app.local_settings,
                app.config.clone(),
                thread_id,
                crate::app_server_session::ResumeModelSettings::RestoreFromThread,
            )
            .await?;
        app.transcript_cells = crate::thread_transcript::thread_items_to_transcript_cells(
            Some(thread_id),
            &app.config.cwd,
            started.turns.iter().flat_map(Turn::item_payloads).cloned(),
            crate::thread_transcript::RawReasoningVisibility::Hidden,
            Some(&app.config),
        );
        app.bind_test_backend(app_server.backend_id());
        app.enqueue_primary_thread_session(started.session, started.turns)
            .await?;
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = crate::app_event_sender::AppEventSender::new(event_tx);
        app.scrollback_has_older_history = app_server.has_older_history(thread_id);
        app.transcript_view.history = TranscriptHistoryState::Partial;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_owned_screen(/*owned*/ true)?;
        let size = ratatui::layout::Size::new(/*width*/ 80, /*height*/ 12);
        let render = |app: &mut App, tui: &mut tui::Tui| -> Result<Buffer> {
            tui.screen_size_for_event(&TuiEvent::Resize(size))?;
            let bottom = app.render_owned_transcript(tui, size)?;
            let area = Rect::new(/*x*/ 0, /*y*/ 0, size.width, bottom.y);
            let mut buffer = Buffer::empty(area);
            app.render_transcript(area, &mut buffer);
            Ok(buffer)
        };
        render(&mut app, &mut tui)?;
        if initial_scroll != 0 {
            app.scroll_transcript(initial_scroll);
        }
        let before = render(&mut app, &mut tui)?;

        // Hold a small first page so the test can inspect each request/completion boundary.
        let cursor = app_server
            .begin_older_history_page(thread_id)
            .expect("older page");
        let first_page = app_server
            .thread_items_page(
                thread_id,
                /*turn_id*/ None,
                Some(cursor.clone()),
                /*limit*/ 1,
            )
            .await?;
        let final_cursor = first_page.next_cursor.clone().expect("another older page");
        tui.screen_size_for_event(&TuiEvent::Resize(size))?;
        assert!(app.handle_owned_transcript_event(
            &mut tui,
            &mut app_server,
            &TuiEvent::Key(KeyEvent::new(KeyCode::Char('<'), KeyModifiers::ALT)),
        )?);
        assert_eq!(
            (render(&mut app, &mut tui)?, app.transcript_view.history),
            (before.clone(), TranscriptHistoryState::LoadingBeginning),
        );
        app.handle_older_history_page(
            &mut tui,
            &mut app_server,
            thread_id,
            &cursor,
            Ok(first_page),
        )
        .await?;
        assert!(app_server.is_older_history_page_pending(thread_id, &final_cursor));
        let final_event = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), event_rx.recv())
            .await?
            .expect("final page completion");
        assert!(matches!(
            &final_event,
            AppEvent::OlderThreadHistoryLoaded { result: Ok(page), .. }
                if page.next_cursor.is_none()
        ));
        // A draw while the completion is waiting must leave the viewport and loading intent intact.
        app.handle_owned_transcript_event(&mut tui, &mut app_server, &TuiEvent::Draw)?;
        assert_eq!(
            (render(&mut app, &mut tui)?, app.transcript_view.history),
            (before, TranscriptHistoryState::LoadingBeginning),
        );
        Box::pin(app.handle_event(&mut tui, &mut app_server, final_event)).await?;
        let final_buffer = render(&mut app, &mut tui)?;
        let visible = final_buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();
        assert!(visible.contains("Oldest prompt"), "visible: {visible}");
        assert_eq!(
            (
                app.transcript_view.history,
                app.transcript_view.is_following(),
                app_server.has_older_history(thread_id),
            ),
            (TranscriptHistoryState::Complete, false, false),
        );
        tui.set_owned_screen(/*owned*/ false)?;
        app_server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test]
async fn returning_to_latest_retains_pending_pages_without_continuing_to_the_beginning()
-> Result<()> {
    let (mut app, _codex_home, thread_id) =
        completed_history_app(&["Oldest", "Middle", "Newest"]).await?;
    let (mut app_server, _requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let started = app_server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            thread_id,
            crate::app_server_session::ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    app.transcript_cells = crate::thread_transcript::thread_items_to_transcript_cells(
        Some(thread_id),
        &app.config.cwd,
        started.turns.iter().flat_map(Turn::item_payloads).cloned(),
        crate::thread_transcript::RawReasoningVisibility::Hidden,
        Some(&app.config),
    );
    app.bind_test_backend(app_server.backend_id());
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    app.scrollback_has_older_history = app_server.has_older_history(thread_id);
    app.transcript_view.history = TranscriptHistoryState::Partial;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;

    for (limit, expected_history) in [
        (1, TranscriptHistoryState::Partial),
        (100, TranscriptHistoryState::Complete),
    ] {
        let thread_view = app.thread_views.current_mut();
        thread_view.transcript_view.handle_key(
            KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL),
            &thread_view.transcript_cells,
        );
        let cursor = app_server
            .begin_older_history_page(thread_id)
            .expect("older page");
        let page = app_server
            .thread_items_page(
                thread_id,
                /*turn_id*/ None,
                Some(cursor.clone()),
                limit,
            )
            .await?;
        let next_cursor = page.next_cursor.clone();
        let before = thread_view.transcript_cells.len();

        thread_view.transcript_view.handle_key(
            KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL),
            &thread_view.transcript_cells,
        );
        app.handle_older_history_page(&mut tui, &mut app_server, thread_id, &cursor, Ok(page))
            .await?;
        assert!(
            app.transcript_cells.len() > before,
            "received history is retained"
        );
        assert_eq!(
            (
                app.transcript_view.history,
                app.transcript_view.is_following()
            ),
            (expected_history, true),
        );
        if let Some(next_cursor) = next_cursor {
            assert!(!app_server.is_older_history_page_pending(thread_id, &next_cursor));
        }
    }
    tui.set_owned_screen(/*owned*/ false)?;
    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn stale_history_completions_preserve_the_current_request_and_failure_can_retry() -> Result<()>
{
    let (mut app, _codex_home, thread_id) =
        completed_history_app(&["Oldest", "Middle", "Newest"]).await?;
    let (mut app_server, _requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let started = app_server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            thread_id,
            crate::app_server_session::ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    app.bind_test_backend(app_server.backend_id());
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    app.scrollback_has_older_history = app_server.has_older_history(thread_id);
    app.transcript_view.history = TranscriptHistoryState::LoadingBeginning;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let cursor = app_server
        .begin_older_history_page(thread_id)
        .expect("older page");
    let page = app_server
        .thread_items_page(
            thread_id,
            /*turn_id*/ None,
            Some(cursor.clone()),
            /*limit*/ 1,
        )
        .await?;
    for result in [Ok(page.clone()), Err("obsolete request failed".to_string())] {
        app.handle_older_history_page(
            &mut tui,
            &mut app_server,
            thread_id,
            "obsolete-cursor",
            result,
        )
        .await?;
        assert_eq!(
            (
                app.transcript_cells.len(),
                app.transcript_view.history,
                app_server.is_older_history_page_pending(thread_id, &cursor),
            ),
            (0, TranscriptHistoryState::LoadingBeginning, true),
        );
    }
    let failure = AppEvent::OlderThreadHistoryLoaded {
        key: app_server.backend_id().thread(thread_id),
        cursor: cursor.clone(),
        result: Err("current request failed".to_string()),
    };
    Box::pin(app.handle_event(&mut tui, &mut app_server, failure)).await?;
    app.handle_owned_transcript_event(&mut tui, &mut app_server, &TuiEvent::Draw)?;
    assert_eq!(
        (
            app.transcript_view.history,
            app_server.is_older_history_page_pending(thread_id, &cursor),
        ),
        (TranscriptHistoryState::Failed, false),
    );
    assert_eq!(
        app_server.begin_older_history_page(thread_id),
        Some(cursor.clone())
    );
    app_server.cancel_older_history_page(thread_id, "obsolete-cursor");
    assert!(app_server.is_older_history_page_pending(thread_id, &cursor));
    app.transcript_view.history = TranscriptHistoryState::LoadingOlder;
    // Initialize the viewport as the app's first draw does before accepting Find input.
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 80, /*height*/ 1,
    );
    let mut buffer = Buffer::empty(area);
    app.render_transcript(area, &mut buffer);
    app.jump_to_transcript_entry(/*index*/ 0);
    app.transcript_view.begin_search();
    app.transcript_view.paste_search("Middle answer");
    let view = app.thread_views.current_mut();
    view.transcript_view.advance_search(&view.transcript_cells);
    let next_cursor = page.next_cursor.clone().expect("another older page");
    app.handle_older_history_page(&mut tui, &mut app_server, thread_id, &cursor, Ok(page))
        .await?;
    assert_eq!(app.transcript_view.history, TranscriptHistoryState::Partial);
    assert!(!app.transcript_cells.is_empty());
    // The received page must be searched before another page can start, even near the top.
    assert!(!app_server.is_older_history_page_pending(thread_id, &next_cursor));
    // Scanning yields after the completion footer before reaching the answer in the same page.
    let thread_view = app.thread_views.current_mut();
    for _ in 0..8 {
        if !thread_view
            .transcript_view
            .advance_search(&thread_view.transcript_cells)
        {
            break;
        }
    }

    thread_view.render_transcript(area, &mut buffer);
    let rendered = buffer
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect::<String>();
    assert!(rendered.contains("Middle answer"), "rendered: {rendered:?}",);

    assert_eq!(
        app_server.begin_older_history_page(thread_id),
        Some(next_cursor.clone())
    );
    app.handle_older_history_page(
        &mut tui,
        &mut app_server,
        thread_id,
        &cursor,
        Err("previous page failed late".to_string()),
    )
    .await?;
    assert!(app_server.is_older_history_page_pending(thread_id, &next_cursor));
    let history = app.transcript_view.history;
    let cell_count = app.transcript_cells.len();
    app.clear_active_thread().await;
    app.configure_test_thread(ThreadId::new());
    app.handle_older_history_page(
        &mut tui,
        &mut app_server,
        thread_id,
        &next_cursor,
        Err("previous thread failed late".to_string()),
    )
    .await?;
    assert_eq!(
        (
            app.transcript_view.history,
            app.transcript_cells.len(),
            app_server.is_older_history_page_pending(thread_id, &next_cursor),
        ),
        (history, cell_count, false),
    );
    tui.set_owned_screen(/*owned*/ false)?;
    app_server.shutdown().await?;
    proxy.await??;
    Ok(())
}

#[cfg(not(windows))]
#[tokio::test]
async fn closing_the_first_preview_restores_the_draft_and_keeps_the_file_available() -> Result<()> {
    let (mut app, _codex_home, thread_id) =
        completed_history_app(&["[Guide](./guide.md)", "[Notes](./notes.md)"]).await?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let started = server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            thread_id,
            crate::app_server_session::ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    enable_side_retention(&mut app)?;
    tui.set_owned_screen(/*owned*/ true)?;

    let original_path = codex_app_server_client::AppServerPath::from_app_server("notes.md");
    app.chat_widget.apply_external_edit("ab".into());
    app.chat_widget.set_composer_cursor(/*cursor*/ 1);
    let path = server
        .file_system()
        .resolve_thread_file(thread_id, &original_path)
        .await?;
    Box::pin(app.open_resolved_document(
        &mut tui,
        &mut server,
        thread_id,
        original_path,
        path.into(),
        crate::markdown_render::PreviewTarget::Unknown,
        /*focus*/ true,
    ))
    .await?;
    assert!(app.sidebar().and_then(|pane| pane.files.as_ref()).is_none());
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
        .await?;
    assert_eq!(app.panel_focus(), None);
    assert!(!app.sidebar_is_hidden());
    Box::pin(app.handle_tui_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyCode::Char('X').into()),
    ))
    .await?;
    app.chat_widget.flush_pending_composer_input();
    let restored = side_frame(&mut app, &mut tui, Size::new(/*width*/ 110, /*height*/ 10))?;
    let draft = restored.lines().find(|line| line.starts_with('›')).unwrap();
    insta::assert_snapshot!(draft, @"› aXb");
    app.open_sidebar_tabs(&mut tui, &mut server).await?;
    assert_eq!(app.chooser_focus(), Some(sidebar::PaneFocus::Sidebar));
    let files = app
        .sidebar()
        .and_then(|pane| pane.files.as_ref())
        .expect("file inventory");
    let entries = files
        .entries
        .iter()
        .map(|file| {
            std::path::Path::new(file.as_str())
                .file_name()
                .and_then(|name| name.to_str())
        })
        .collect::<Vec<_>>();
    assert_eq!(entries, vec![Some("notes.md")]);
    Ok(())
}

#[cfg(not(windows))]
#[tokio::test]
async fn sidebar_files_load_older_items_without_advancing_transcript_history() -> Result<()> {
    let (mut app, _codex_home, thread_id) =
        completed_history_app(&["[Earlier file](./earlier.md)", "[Latest file](./latest.md)"])
            .await?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let started = server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            thread_id,
            crate::app_server_session::ResumeModelSettings::RestoreFromThread,
        )
        .await?;
    let cursor = server
        .older_item_cursor(thread_id)
        .expect("resume leaves an older page")
        .to_owned();
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    let (event_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = crate::app_event_sender::AppEventSender::new(event_tx);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    enable_side_retention(&mut app)?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.sidebar_mut().show(
        sidebar::SidebarContent::Chooser,
        sidebar::PaneFocus::Sidebar,
    );

    // During a switch, the displayed identity is already the parent but the
    // committed cells can still be from the previously focused side chat.
    app.thread_views
        .current_mut()
        .transcript_cells
        .push(Arc::new(crate::history_cell::AgentMarkdownCell::new(
            "[Child only](./child-only.md)".into(),
            app.config.cwd.as_path(),
        )));
    app.pending_thread_switch_resets = 1;
    app.refresh_sidebar_files(&server, thread_id).await;
    assert!(app.sidebar().and_then(|pane| pane.files.as_ref()).is_none());
    app.transcript_cells.clear();
    Box::pin(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::ThreadReplayFinished(thread_id),
    ))
    .await?;
    let has_earlier_file = |app: &App| {
        app.sidebar()
            .and_then(|pane| pane.files.as_ref())
            .is_some_and(|files| {
                files
                    .entries
                    .iter()
                    .any(|entry| entry.as_str().ends_with("earlier.md"))
            })
    };
    assert!(!has_earlier_file(&app));
    let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await?
        .expect("older files completion");
    assert!(matches!(event, AppEvent::SidebarFilesLoaded { .. }));
    // A completion that arrives after hiding the chooser must not advance its cursor.
    app.sidebar_mut().hide();
    Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
    assert!(!has_earlier_file(&app));
    assert_eq!(
        app.sidebar_mut()
            .files
            .as_ref()
            .and_then(|files| files.next.as_deref()),
        Some(cursor.as_str())
    );
    app.sidebar_mut().show(
        sidebar::SidebarContent::Chooser,
        sidebar::PaneFocus::Sidebar,
    );
    app.refresh_sidebar_files(&server, thread_id).await;
    let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await?
        .expect("older files completion after reopening");
    // Following a transcript link cancels the scan. Closing the preview must resume it.
    app.focus_workspace_composer(&mut tui);
    app.open_preview(&mut tui, &mut server, "latest.md").await?;
    Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
    assert!(!has_earlier_file(&app));
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
        .await?;
    assert_eq!(app.chooser_focus(), Some(sidebar::PaneFocus::Main));
    let event = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.expect("resumed file scan");
            if matches!(event, AppEvent::SidebarFilesLoaded { .. }) {
                break event;
            }
        }
    })
    .await?;
    // Model an exhausted inventory before reconnect. The old completion must
    // be discarded, then the fresh resume cursor must discover the missing file.
    let files = app.sidebar_mut().files.as_mut().expect("file inventory");
    files.next = None;
    files.connection_replaced();
    Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
    assert!(!has_earlier_file(&app));
    app.refresh_sidebar_files(&server, thread_id).await;
    let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await?
        .expect("older files completion after reconnect");
    Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
    assert!(has_earlier_file(&app));
    assert_eq!(server.older_item_cursor(thread_id), Some(cursor.as_str()));
    Ok(())
}
