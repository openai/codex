//! Foreground lifecycle, actual exposure, and dedicated-row geometry.

use super::*;
use crate::app::owned_transcript::tests::attach_thread;
use crate::app::owned_transcript::tests::buffer_text;
use crate::app::owned_transcript::tests::user_cell;
use crate::clipboard_copy::worker::PasteSource;
use codex_config::types::CopyOnSelect;
use crossterm::event::MouseButton::Left;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind::Down;
use crossterm::event::MouseEventKind::Drag;
use crossterm::event::MouseEventKind::Up;
use pretty_assertions::assert_eq;

fn notification(method: &str, thread: ThreadId, turn: usize, status: &str) -> ServerNotification {
    serde_json::from_value(serde_json::json!({
        "method": method,
        "params": { "threadId": thread.to_string(), "turn": {
            "id": turn.to_string(), "items": [], "itemsView": "full", "status": status,
            "error": null, "startedAt": null, "completedAt": null, "durationMs": 500,
        }},
    }))
    .unwrap()
}

fn answer(thread: ThreadId, turn: usize) -> ServerNotification {
    serde_json::from_value(serde_json::json!({
        "method": "item/completed", "params": {
            "threadId": thread.to_string(), "turnId": turn.to_string(), "completedAtMs": 0,
            "item": {"type": "agentMessage", "id": "answer", "text": "Done.",
                "phase": "final_answer", "memoryCitation": null, "delivery": null, "questions": null},
        },
    })).unwrap()
}

fn deliver(app: &mut App, notification: ServerNotification) {
    app.handle_thread_event_now(ThreadBufferedEvent::Notification(Box::new(notification)));
}

#[test]
fn completion_cadence_counts_exposure_and_ignores_duplicate_or_failed_turns() {
    let thread = ThreadId::new();
    let now = Instant::now();
    let mut tips = TurnTips::default();
    let mut candidates = Vec::new();
    for turn in 1..=12 {
        let start = notification("turn/started", thread, turn, "inProgress");
        tips.observe(&start, now);
        tips.observe(&start, now);
        assert_eq!(tips.starts, turn);
        if turn == 3 {
            tips.acknowledge(Some(TipSurface::Working));
        }
        tips.observe(&answer(thread, turn), now);
        let status = match turn {
            4 => "failed",
            5 => "interrupted",
            _ => "completed",
        };
        let completed = notification("turn/completed", thread, turn, status);
        if tips.observe(&completed, now).is_some() {
            candidates.push(turn);
            // A hidden candidate spends nothing; two painted frames spend only once.
            if turn != 6 {
                tips.acknowledge(Some(TipSurface::Completion));
                tips.acknowledge(Some(TipSurface::Completion));
            }
        }
        assert!(tips.observe(&completed, now).is_none());
    }
    assert_eq!(
        (candidates, tips.completions_shown, tips.next_completion),
        (vec![6, 7, 10], 2, 13)
    );
    tips.dismiss();
    assert!(
        tips.observe(
            &notification("turn/completed", thread, /*turn*/ 12, "completed"),
            now
        )
        .is_none()
    );
    assert_eq!(tips.starts, 12);
}

#[tokio::test]
async fn working_deadline_rearms_and_hidden_rows_do_not_spend_exposure() {
    let (mut app, _events, _ops) = crate::app::tests::make_test_app_with_channels().await;
    let thread = ThreadId::new();
    attach_thread(&mut app, thread);
    app.local_settings.tui.animations = false;
    app.local_settings.tui.show_tooltips = true;
    let now = Instant::now();
    deliver(
        &mut app,
        notification("turn/started", thread, /*turn*/ 1, "inProgress"),
    );
    app.threads.turn_tips.current.as_mut().unwrap().started_at = now;
    let (frames, mut requests) = tui::FrameRequester::test_channel();
    for elapsed in [0, 10, 29] {
        assert!(
            app.turn_tip(
                /*width*/ 100,
                now + Duration::from_secs(elapsed),
                &frames
            )
            .is_none()
        );
        let remaining = requests
            .try_recv()
            .unwrap()
            .saturating_duration_since(Instant::now());
        assert!(remaining <= WORKING_DELAY - Duration::from_secs(elapsed));
        assert!(remaining > WORKING_DELAY - Duration::from_secs(elapsed + 1));
    }
    let current = app.threads.turn_tips.current.as_mut().unwrap();
    // Use a catalog-independent key-free fixture for width and visibility.
    current.template = Some("Try /help.");
    assert!(
        app.turn_tip(/*width*/ 8, now + WORKING_DELAY, &frames)
            .is_none()
    );
    assert!(!app.threads.turn_tips.current.as_ref().unwrap().shown);
    app.chat_widget.apply_external_edit("draft".into());
    assert!(
        app.turn_tip(/*width*/ 100, now + WORKING_DELAY, &frames)
            .is_none()
    );
    app.chat_widget.apply_external_edit(String::new());
    app.local_settings.tui.show_tooltips = false;
    assert!(
        app.turn_tip(/*width*/ 100, now + WORKING_DELAY, &frames)
            .is_none()
    );
    app.local_settings.tui.show_tooltips = true;
    assert!(
        app.turn_tip(/*width*/ 100, now + WORKING_DELAY, &frames)
            .is_some()
    );
    assert!(requests.try_recv().is_err());

    app.handle_thread_event_replay(ThreadBufferedEvent::Notification(Box::new(notification(
        "turn/started",
        thread,
        /*turn*/ 1,
        "inProgress",
    ))));
    assert!(app.threads.turn_tips.current.is_none());
    assert_eq!(
        (
            app.threads.turn_tips.starts,
            app.threads.turn_tips.completions_shown
        ),
        (1, 0)
    );
    app.threads.turn_tips.starts = 2;
    deliver(
        &mut app,
        notification("turn/started", thread, /*turn*/ 3, "inProgress"),
    );
    app.chat_widget
        .apply_external_edit("queued follow-up".into());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    deliver(&mut app, answer(thread, /*turn*/ 3));
    deliver(
        &mut app,
        notification("turn/completed", thread, /*turn*/ 3, "completed"),
    );
    app.transcript_cells
        .push(Arc::new(history_cell::PlainHistoryCell::new(vec![
            "Done.".into(),
        ])));
    app.threads.turn_tips.ready(
        thread,
        "3",
        app.thread_views.current_mut().transcript_cells.last(),
    );
    assert!(app.chat_widget.is_user_turn_pending_or_running());
    assert!(
        app.turn_tip(/*width*/ 100, now + WORKING_DELAY, &frames)
            .is_none()
    );
    app.reset_transcript_state_after_clear();
    assert!(app.threads.turn_tips.current.is_none());
    assert_eq!(
        (
            app.threads.turn_tips.starts,
            app.threads.turn_tips.completions_shown
        ),
        (3, 0)
    );
}

#[tokio::test]
async fn turn_tip_placements_and_completion_barrier() -> Result<()> {
    let mut screens = Vec::new();
    for (working, rows, width, height) in [
        (true, 1, 80, 12),
        (true, 1, 80, 9),
        (true, 1, 80, 6),
        (false, 1, 80, 12),
        (false, 1, 80, 24),
        (false, 30, 80, 12),
        (false, 1, 80, 9),
        (false, 1, 80, 10),
        (false, 1, 80, 11),
        (false, 1, 12, 12),
        (false, 1, 80, 4),
    ] {
        let (mut app, mut events, _ops) = crate::app::tests::make_test_app_with_channels().await;
        let thread = ThreadId::new();
        attach_thread(&mut app, thread);
        app.local_settings.tui.show_tooltips = true;
        app.local_settings.tui.animations = false;
        app.threads.turn_tips.starts = 2;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_owned_screen(/*owned*/ true)?;
        let size = Size::new(width, height);
        tui.terminal.resize(size)?;
        while events.try_recv().is_ok() {}
        app.transcript_cells = vec![
            user_cell("Show a response."),
            Arc::new(history_cell::PlainHistoryCell::new(
                (0..rows)
                    .map(|row| format!("Response row {row}").into())
                    .collect(),
            )),
        ];
        deliver(
            &mut app,
            notification("turn/started", thread, /*turn*/ 3, "inProgress"),
        );
        app.threads.turn_tips.current.as_mut().unwrap().started_at = Instant::now() - WORKING_DELAY;
        app.threads.turn_tips.current.as_mut().unwrap().template = Some("Try /help.");
        if !working {
            deliver(&mut app, answer(thread, /*turn*/ 3));
            deliver(
                &mut app,
                notification("turn/completed", thread, /*turn*/ 3, "completed"),
            );
            app.render_owned_transcript(&mut tui, size)?;
            assert!(!app.threads.turn_tips.current.as_ref().unwrap().shown);
        }
        let mut saw_barrier = false;
        while let Ok(event) = events.try_recv() {
            match event {
                AppEvent::InsertHistoryCell(cell) => {
                    assert!(!saw_barrier);
                    app.insert_history_cell(&mut tui, cell);
                }
                AppEvent::TurnTipReady { thread_id, turn_id } => {
                    app.threads.turn_tips.ready(
                        thread_id,
                        &turn_id,
                        app.thread_views.current_mut().transcript_cells.last(),
                    );
                    saw_barrier = true;
                }
                _ => {}
            }
        }
        assert_eq!(saw_barrier, !working);
        app.chat_widget
            .set_status_line(Some("gpt-test default · /tmp/project".into()));
        let frames = tui.frame_requester();
        let mut painted = Default::default();
        tui.draw(height, |frame| {
            let prepared = app.prepare_conversation(frame.area(), Some(size.into()), &frames);
            painted = app.paint_conversation(frame, &prepared);
        })?;
        app.finish_conversation(&mut tui, painted)?;
        let screen = crate::chatwidget::tests::helpers::normalize_completion_timestamps(
            app.transcript_cells.last().unwrap().as_ref(),
            buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
                &tui.terminal,
            )),
        );
        let shown = screen.contains("└ Tip:");
        if shown && !working {
            assert!(screen.contains("• Done."), "{screen}");
        }
        assert_eq!(app.threads.turn_tips.current.as_ref().unwrap().shown, shown);
        assert_eq!(
            app.threads.turn_tips.completions_shown,
            usize::from(!working && shown)
        );
        screens.push(format!(
            "working={working}, response rows={rows}, {width}x{height}\n{screen}"
        ));
        if shown {
            let narrow = Size::new(/*width*/ 8, height);
            tui.terminal.resize(narrow)?;
            app.render_owned_transcript(&mut tui, narrow)?;
            assert!(
                !buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
                    &tui.terminal
                ))
                .contains("Tip:")
            );
            tui.terminal.resize(size)?;
            app.render_owned_transcript(&mut tui, size)?;
            assert_eq!(
                app.threads.turn_tips.completions_shown,
                usize::from(!working)
            );
        }
        if !working && shown {
            if rows == 1 && size == tui.terminal.size()? {
                app.local_settings.tui.copy_on_select = CopyOnSelect::Always;
                let (row, line) = screen
                    .lines()
                    .enumerate()
                    .find(|(_, line)| line.contains("└ Tip:"))
                    .unwrap();
                let column = line[..line.find("/help").unwrap()].chars().count() as u16;
                for (kind, column) in [
                    (Down(Left), column),
                    (Drag(Left), column + 5),
                    (Up(Left), column + 5),
                ] {
                    assert!(app.handle_rendered_selection_event(
                        &mut tui,
                        &TuiEvent::Mouse(MouseEvent {
                            kind,
                            column,
                            row: row as u16,
                            modifiers: KeyModifiers::NONE,
                        }),
                    )?);
                    app.render_owned_transcript(&mut tui, size)?;
                }
                assert_eq!(tui.clipboard.copied_text(PasteSource::Clipboard), "/help");
                let mut selection = app.chat_widget.rendered_selection.borrow_mut();
                let crate::rendered_selection::RenderedSelection { view, cells, .. } =
                    &mut *selection;
                assert_eq!(view.selected_text(cells), Some("/help".into()));
                screens.push(format!(
                    "Completion tip selected, {width}x{height}\n{}",
                    crate::chatwidget::tests::helpers::normalize_completion_timestamps(
                        app.transcript_cells.last().unwrap().as_ref(),
                        buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
                            &tui.terminal,
                        )),
                    )
                ));
            }
            assert!(
                !app.transcript_cells
                    .iter()
                    .flat_map(|cell| cell.raw_lines())
                    .any(|line| line.to_string().contains("Try /help"))
            );
            let response_row = screen
                .lines()
                .position(|line| line.contains("• Done."))
                .unwrap() as u16;
            for (kind, column, row) in [
                (
                    crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                    0,
                    response_row,
                ),
                (
                    crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
                    width - 1,
                    height - 1,
                ),
            ] {
                let thread_view = app.thread_views.current_mut();
                thread_view.transcript_view.handle_mouse(
                    crossterm::event::MouseEvent {
                        kind,
                        column,
                        row,
                        modifiers: KeyModifiers::NONE,
                    },
                    &thread_view.transcript_cells,
                );
            }
            let selected = app.selected_transcript_text().unwrap();
            assert!(selected.contains("Done."));
            assert!(
                selected.contains(&app.transcript_cells.last().unwrap().raw_lines()[0].to_string())
            );
            assert!(!selected.contains("Try /help"));
            app.end_transcript_selection();
            app.transcript_view.begin_search();
            app.transcript_view.paste_search("Try /help");
            let view = app.thread_views.current_mut();
            while view.transcript_view.advance_search(&view.transcript_cells) {}
            app.render_owned_transcript(&mut tui, size)?;
            assert!(
                buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
                    &tui.terminal
                ))
                .contains("No matches")
            );
            app.transcript_view.cancel_search();
            app.transcript_cells
                .push(Arc::new(history_cell::PlainHistoryCell::new(vec![
                    "Unrelated output".into(),
                ])));
            assert!(
                app.turn_tip(width, Instant::now(), &tui.frame_requester())
                    .is_none()
            );
        }
        tui.set_owned_screen(/*owned*/ false)?;
    }
    insta::assert_snapshot!(
        "turn_tip_placements",
        crate::chatwidget::tests::helpers::normalize_snapshot_paths(screens.join("\n\n"))
    );
    Ok(())
}

#[tokio::test]
async fn working_tip_stays_put_through_mouse_selection() -> Result<()> {
    let (mut app, _events, _ops) = crate::app::tests::make_test_app_with_channels().await;
    let thread = ThreadId::new();
    attach_thread(&mut app, thread);
    app.local_settings.tui.show_tooltips = true;
    app.local_settings.tui.animations = false;
    app.local_settings.tui.copy_on_select = CopyOnSelect::Never;
    app.transcript_cells = vec![Arc::new(history_cell::PlainHistoryCell::new(
        (0..10)
            .map(|row| format!("Response row {row}").into())
            .collect(),
    ))];
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let size = tui.terminal.size()?;
    deliver(
        &mut app,
        notification("turn/started", thread, /*turn*/ 1, "inProgress"),
    );
    app.threads.turn_tips.current.as_mut().unwrap().template = Some("Try /help.");
    let initial_area = app.render_owned_transcript(&mut tui, size)?;
    let initial = buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
        &tui.terminal,
    ));
    let row = initial
        .lines()
        .position(|line| line.contains("Response row 9"))
        .unwrap() as u16;
    // A deadline reached while the mouse is held must not introduce a new row.
    app.handle_owned_transcript_event(
        &mut tui,
        &mut server,
        &TuiEvent::Mouse(MouseEvent {
            kind: Down(Left),
            column: 1,
            row,
            modifiers: KeyModifiers::NONE,
        }),
    )?;
    app.threads.turn_tips.current.as_mut().unwrap().started_at = Instant::now() - WORKING_DELAY;
    assert_eq!(app.render_owned_transcript(&mut tui, size)?, initial_area);
    assert!(!app.threads.turn_tips.current.as_ref().unwrap().shown);
    app.handle_owned_transcript_event(
        &mut tui,
        &mut server,
        &TuiEvent::Mouse(MouseEvent {
            kind: Up(Left),
            column: 1,
            row,
            modifiers: KeyModifiers::NONE,
        }),
    )?;
    let tip_area = app.render_owned_transcript(&mut tui, size)?;
    assert_eq!(tip_area.height, initial_area.height + 1);
    assert_eq!(tip_area.bottom(), initial_area.bottom());
    assert!(app.threads.turn_tips.current.as_ref().unwrap().shown);
    let before = buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
        &tui.terminal,
    ));
    let response_row = before
        .lines()
        .position(|line| line.contains("Response row 9"))
        .unwrap() as u16;
    for (kind, column) in [(Down(Left), 3), (Drag(Left), 8), (Up(Left), 8)] {
        app.handle_owned_transcript_event(
            &mut tui,
            &mut server,
            &TuiEvent::Mouse(MouseEvent {
                kind,
                column,
                row: response_row,
                modifiers: KeyModifiers::NONE,
            }),
        )?;
        assert_eq!(app.render_owned_transcript(&mut tui, size)?, tip_area);
        let screen = buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
            &tui.terminal,
        ));
        assert_eq!(
            screen
                .lines()
                .position(|line| line.contains("Response row 9")),
            Some(usize::from(response_row)),
        );
        assert!(screen.contains("└ Tip: Try /help."), "{screen}");
        if kind == Down(Left) {
            insta::assert_snapshot!(
                "working_tip_mouse_down",
                crate::chatwidget::tests::helpers::normalize_working_snapshot(screen)
            );
        }
    }
    assert_eq!(app.selected_transcript_text(), Some("ponse".into()),);
    // Start from the usual following viewport, without an existing transcript selection.
    app.transcript_view.jump_to_latest();
    app.local_settings.tui.copy_on_select = CopyOnSelect::Always;
    app.render_owned_transcript(&mut tui, size)?;
    let before = buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
        &tui.terminal,
    ));
    let (tip_row, tip_line) = before
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("└ Tip:"))
        .unwrap();
    let column = tip_line[..tip_line.find("/help").unwrap()].chars().count() as u16;
    for (kind, column) in [
        (Down(Left), column),
        (Drag(Left), column + 5),
        (Up(Left), column + 5),
    ] {
        assert!(app.handle_rendered_selection_event(
            &mut tui,
            &TuiEvent::Mouse(MouseEvent {
                kind,
                column,
                row: tip_row as u16,
                modifiers: KeyModifiers::NONE,
            }),
        )?);
        if kind == Drag(Left) {
            let mut selection = app.chat_widget.rendered_selection.borrow_mut();
            let crate::rendered_selection::RenderedSelection { view, cells, .. } = &mut *selection;
            assert_eq!(view.selected_text(cells), Some("/help".into()));
        }
        assert_eq!(app.render_owned_transcript(&mut tui, size)?, tip_area);
    }
    assert_eq!(tui.clipboard.copied_text(PasteSource::Clipboard), "/help");
    insta::assert_snapshot!(
        "working_tip_selected",
        crate::chatwidget::tests::helpers::normalize_working_snapshot(buffer_text(
            crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal),
        ))
    );
    app.transcript_view.jump_to_latest();
    app.chat_widget
        .on_rate_limit_snapshot(Some(serde_json::from_value(serde_json::json!({
            "primary": {"usedPercent": 92, "windowDurationMins": 300},
        }))?));
    assert!(app.composer_hint(size.width).is_some());
    app.render_owned_transcript(&mut tui, size)?;
    app.handle_owned_transcript_event(
        &mut tui,
        &mut server,
        &TuiEvent::Mouse(MouseEvent {
            kind: Down(Left),
            column: 1,
            row: response_row,
            modifiers: KeyModifiers::NONE,
        }),
    )?;
    assert!(app.composer_hint(size.width).is_none());
    app.render_owned_transcript(&mut tui, size)?;
    assert!(
        !buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
            &tui.terminal,
        ))
        .contains("└ Tip:")
    );
    {
        let mut selection = app.chat_widget.rendered_selection.borrow_mut();
        let crate::rendered_selection::RenderedSelection { view, cells, .. } = &mut *selection;
        assert_eq!(view.selected_text(cells), None);
    }
    server.shutdown().await?;
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn streaming_keeps_the_working_row_and_composer_stable() -> Result<()> {
    // Isolate status layout from the separate folding of completed tool calls.
    // This turn streams a comment and an answer without running tools.
    let mut completions = Vec::new();
    for (owned, tips, draft) in [
        (true, true, false),
        (true, true, true),
        (true, false, false),
        (false, false, false),
    ] {
        for (width, height, rows) in [(159, 35, 48), (80, 24, 38), (80, 24, 1)] {
            let (mut app, mut events, _ops) =
                crate::app::tests::make_test_app_with_channels().await;
            let thread = ThreadId::new();
            attach_thread(&mut app, thread);
            let size = Size::new(width, height);
            let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
            tui.set_owned_screen(owned)?;
            app.local_settings.transcript_mode = tui.transcript_mode();
            app.chat_widget.local_settings.transcript_mode = tui.transcript_mode();
            app.local_settings.tui.animations = false;
            app.local_settings.tui.show_tooltips = tips;
            while events.try_recv().is_ok() {}
            app.insert_history_cell(
                &mut tui,
                Box::new(history_cell::PlainHistoryCell::new(
                    (0..rows).map(|i| format!("History {i}").into()).collect(),
                )),
            );
            deliver(
                &mut app,
                notification("turn/started", thread, /*turn*/ 1, "inProgress"),
            );
            let current = app.threads.turn_tips.current.as_mut().unwrap();
            current.started_at = Instant::now() - WORKING_DELAY;
            current.template = Some("Try /help.");
            if draft {
                app.render_owned_transcript(&mut tui, size)?;
                assert!(app.threads.turn_tips.current.as_ref().unwrap().shown);
                app.chat_widget
                    .restore_user_message_to_composer("Next question".into());
            }
            let mut prompt_row = None;
            let mut answer_row = None;
            let mut status_row = None;
            let mut draw = |app: &mut App, step: &str| -> Result<()> {
                while let Ok(event) = events.try_recv() {
                    match event {
                        AppEvent::InsertHistoryCell(cell) => {
                            app.insert_history_cell(&mut tui, cell)
                        }
                        AppEvent::ConsolidateAgentMessage { .. } => {
                            app.apply_stream_event(&mut tui, event)?
                        }
                        _ => {}
                    }
                }
                app.handle_draw_pre_render(&mut tui, size)?;
                app.render_chat_widget_frame(&mut tui, size)?;
                let buf = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
                let frame = buffer_text(buf);
                let row = |needle: &str| {
                    frame
                        .lines()
                        .position(|line| line.contains(needle))
                        .map(|i| i + usize::from(buf.area.y))
                };
                let busy = !matches!(step, "done" | "idle");
                let prompt = row("›").expect("visible composer");
                let context = format!(
                    "{step}, owned={owned}, tips={tips}, draft={draft}, {width}x{height}, history={rows}\n{frame}"
                );
                assert_eq!(row("Working").is_some(), busy, "{context}");
                assert_eq!(
                    row("Tip: Try /help.").is_some(),
                    tips && !draft && busy,
                    "{context}"
                );
                assert_eq!(
                    frame.matches("to interrupt").count(),
                    usize::from(busy),
                    "{context}"
                );
                assert_eq!(row("esc to interrupt"), row("Working"), "{context}");
                // Native scrollback grows as text is inserted. Compare the settled prompt
                // immediately before and after turn completion in that mode.
                if owned || matches!(step, "finalized" | "done" | "idle") {
                    assert_eq!(*prompt_row.get_or_insert(prompt), prompt, "{context}");
                }
                if owned && busy {
                    let working = row("Working").unwrap();
                    assert_eq!(*status_row.get_or_insert(working), working, "{context}");
                }
                if owned && matches!(step, "tail" | "last" | "finalized" | "done" | "idle") {
                    let last = row("Final line.").expect("visible final answer");
                    assert_eq!(*answer_row.get_or_insert(last), last, "{context}");
                }
                if owned && !busy {
                    assert!(frame.contains("Worked for"), "{context}");
                }
                Ok(())
            };
            let delta = |id: &str, text: &str| {
                ServerNotification::AgentMessageDelta(
                    codex_app_server_protocol::AgentMessageDeltaNotification {
                        thread_id: thread.to_string(),
                        turn_id: "1".into(),
                        item_id: id.into(),
                        delta: text.into(),
                        delta_encoded: None,
                    },
                )
            };
            let complete = |id: &str, text: &str, phase: &str| {
                serde_json::from_value(serde_json::json!({
                    "method": "item/completed", "params": {
                        "threadId": thread.to_string(), "turnId": "1", "completedAtMs": 0,
                        "item": {
                            "type": "agentMessage", "id": id, "text": text, "phase": phase,
                            "memoryCitation": null, "delivery": null, "questions": null
                        }
                    }
                }))
                .unwrap()
            };
            draw(&mut app, "start")?;
            deliver(&mut app, delta("note", "Checking"));
            draw(&mut app, "partial")?;
            deliver(&mut app, delta("note", " files.\n"));
            app.chat_widget.on_commit_tick();
            draw(&mut app, "committed")?;
            deliver(
                &mut app,
                complete("note", "Checking files.\n", "commentary"),
            );
            draw(&mut app, "commentary")?;
            deliver(&mut app, delta("answer", "First line.\n"));
            app.chat_widget.on_commit_tick();
            draw(&mut app, "first")?;
            deliver(&mut app, delta("answer", "Final line."));
            draw(&mut app, "tail")?;
            deliver(&mut app, delta("answer", "\n"));
            app.chat_widget.on_commit_tick();
            draw(&mut app, "last")?;
            deliver(
                &mut app,
                complete("answer", "First line.\nFinal line.\n", "final_answer"),
            );
            draw(&mut app, "finalized")?;
            deliver(
                &mut app,
                notification("turn/completed", thread, /*turn*/ 1, "completed"),
            );
            draw(&mut app, "done")?;
            draw(&mut app, "idle")?;
            if tips && width == 80 && rows == 38 {
                // Keep the project path identical across platforms before the narrow footer wraps.
                app.chat_widget
                    .set_status_line(Some("gpt-test default · /tmp/project".into()));
                for viewport in [size, Size::new(/*width*/ 12, /*height*/ 12)] {
                    tui.terminal.resize(viewport)?;
                    app.render_owned_transcript(&mut tui, viewport)?;
                    let buf =
                        crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
                    let screen = crate::chatwidget::tests::helpers::normalize_completion_timestamps(
                        app.transcript_cells.last().unwrap().as_ref(),
                        buffer_text(buf),
                    );
                    completions.push(format!("draft={draft}, {viewport:?}\n{screen}"));
                }
            }
        }
    }
    insta::assert_snapshot!(
        "working_tip_completion",
        crate::chatwidget::tests::helpers::normalize_snapshot_paths(completions.join("\n\n"))
    );
    Ok(())
}
