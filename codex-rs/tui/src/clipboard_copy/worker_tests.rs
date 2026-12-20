//! Clipboard delivery, cancellation, and isolation across TUI sessions.

use super::*;
use crate::clipboard_copy::CopyOutcome;
use crate::history_cell::PlainHistoryCell;
use crate::keymap::RuntimeKeymap;
use crate::pager_overlay::Overlay;
use crate::tui::TuiEvent;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use pretty_assertions::assert_eq;
use std::time::Duration;

#[tokio::test]
async fn test_tuis_paste_their_own_clipboard_and_primary_selections() {
    let mut first = crate::tui::test_support::make_test_tui().unwrap();
    let mut second = crate::tui::test_support::make_test_tui().unwrap();
    let selection = crate::tui::SelectionCopy::on_select(
        /*clipboard*/ true, /*primary*/ true, /*clear_selection*/ false,
    );
    for (tui, markdown, plain) in [
        (&mut first, "**café**\n", "café\n"),
        (&mut second, "**other**", "other"),
    ] {
        let mut redraws = crate::tui::test_support::record_frame_requests(tui);
        let (result, _owner) = tui.copy_selection(markdown, CopyFormat::Markdown, selection, plain);
        assert_eq!(result, Ok(CopyStatus::Pending(1)));
        assert!(redraws.try_recv().expect("completion redraw") <= Instant::now());
        assert_eq!(tui.clipboard.poll(), Some(&(1, Ok(CopyStatus::Confirmed))));
    }
    for (source, expected) in [
        (PasteSource::Clipboard, "**café**\n"),
        (PasteSource::Primary, "café\n"),
    ] {
        let _owner = first
            .clipboard
            .read_text(source, first.frame_requester())
            .unwrap()
            .unwrap();
        first.clipboard.poll();
        assert_eq!(
            first.clipboard.take_text_result(),
            Some(Ok(expected.into()))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn cloud_config_completion_does_not_wait_for_the_clipboard() {
    use crate::app::test_support::ClipboardHandoff;
    use crate::app::test_support::wait_for_cloud_switch;

    let mut tui = crate::tui::test_support::make_test_tui().unwrap();
    let mut app = crate::app::test_support::make_test_app().await;
    let (release, released) = mpsc::channel::<()>();
    tui.clipboard
        .start(
            tui.frame_requester(),
            |_, _, _| unreachable!("read-only clipboard fixture"),
            move || {
                move |_| {
                    released.recv().map_err(|error| error.to_string())?;
                    Ok("clipboard draft".into())
                }
            },
        )
        .unwrap();
    app.start_clipboard_text_paste(
        &mut tui,
        PasteSource::Clipboard,
        Some(KeyCode::Char('v')),
        /*image_error*/ None,
    );
    assert!(tui.clipboard.is_busy());

    tokio::time::timeout(
        Duration::from_millis(/*millis*/ 1),
        wait_for_cloud_switch(
            &mut app,
            &mut tui,
            std::future::ready(Ok::<(), std::convert::Infallible>(())),
            tokio_stream::pending(),
            ClipboardHandoff::ContinueEditing,
        ),
    )
    .await
    .expect("Cloud can start while the clipboard request is blocked")
    .unwrap();
    assert!(tui.clipboard.is_busy());
    release.send(()).unwrap();
}

#[tokio::test]
async fn blocked_copy_allows_overlay_exit_rejects_backlog_and_wakes_completion() {
    let mut tui = crate::tui::test_support::make_test_tui().unwrap();
    let (draws, mut draw_rx) = tokio::sync::broadcast::channel(/*capacity*/ 1);
    let frames = FrameRequester::new(draws);
    let (started, start_rx) = mpsc::channel();
    let (release, released) = mpsc::channel();
    tui.clipboard
        .start(
            frames.clone(),
            move |text, format, setup| {
                setup.begin_delivery().unwrap();
                started.send((text.to_owned(), format)).unwrap();
                released.recv().unwrap();
                (Ok(CopyOutcome::Copied(Some(ClipboardLease::test()))), None)
            },
            || |_| unreachable!("copy-only backend"),
        )
        .unwrap();
    let mut app = Box::new(crate::app::test_support::make_test_app().await);
    let (mut chat, tx, mut events, _ops) =
        crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;
    chat.handle_server_notification(
        codex_app_server_protocol::ServerNotification::ItemCompleted(
            codex_app_server_protocol::ItemCompletedNotification::new(
                String::new(),
                "turn-1".into(),
                codex_app_server_protocol::ThreadItemPayload::AgentMessage {
                    file_environment: None,
                    moderation: None,
                    id: "msg-1".into(),
                    text: "café\nsecond line".into(),
                    phase: None,
                    memory_citation: None,
                    delivery: None,
                    questions: None,
                    intelligent_ui: None,
                },
                /*started_at_ms*/ None,
                /*completed_at_ms*/ 0,
            ),
        ),
        /*replay_kind*/ None,
    );
    app.chat_widget = chat;
    app.app_event_tx = tx;
    let mut app_server = crate::start_embedded_app_server_for_picker(&app.config)
        .await
        .unwrap();
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
    )
    .await
    .unwrap();
    // Copy must start without draining AppEvent, before a subsequent paste key can arrive.
    assert!(tui.clipboard.is_busy());
    while events.try_recv().is_ok() {}
    assert_eq!(
        start_rx
            .recv_timeout(Duration::from_secs(/*secs*/ 5))
            .unwrap(),
        ("café\nsecond line".into(), CopyFormat::Markdown)
    );
    assert_eq!(
        tui.copy_transcript_selection("newer", CopyFormat::PlainText),
        Ok(CopyStatus::Busy)
    );
    assert!(tui.clipboard.poll().is_none());
    let mut overlay = Overlay::new_transcript(
        vec![Arc::new(PlainHistoryCell::new(vec!["selected".into()]))],
        RuntimeKeymap::defaults().pager.clone(),
        /*copy_on_select*/ false,
        /*mouse_scroll_speed*/ 1.0,
        /*bidi_layout*/ false,
    );
    overlay
        .handle_event(
            &mut tui,
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL)),
        )
        .unwrap();
    assert!(overlay.is_done());
    drop(overlay);
    assert!(tui.clipboard.is_busy());

    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL)),
    )
    .await
    .unwrap();
    let mut feedback = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let crate::app_event::AppEvent::InsertHistoryCell(cell) = event {
            feedback.extend(
                cell.display_lines(/*width*/ 80)
                    .iter()
                    .map(ToString::to_string),
            );
        }
    }
    insta::assert_snapshot!("image_paste_while_copy_is_busy", feedback.join("\n"));
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(/*secs*/ 5), draw_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tui.clipboard.poll(), Some(&(1, Ok(CopyStatus::Confirmed))));
    assert!(!tui.clipboard.is_busy());
    assert!(start_rx.try_recv().is_err());
}

#[test]
fn dropping_worker_does_not_wait_for_blocked_backend() {
    let mut worker = ClipboardWorker::default();
    let (started, start_rx) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let (finished, finish_rx) = mpsc::channel();
    worker
        .start(
            FrameRequester::test_dummy(),
            move |_, _, _| {
                started.send(()).unwrap();
                released.recv().unwrap();
                finished.send(()).unwrap();
                (Err("unavailable".into()), None)
            },
            || |_| unreachable!("copy-only backend"),
        )
        .unwrap();
    worker
        .copy(
            "text".into(),
            CopyFormat::PlainText,
            FrameRequester::test_dummy(),
        )
        .unwrap();
    start_rx
        .recv_timeout(Duration::from_secs(/*secs*/ 5))
        .unwrap();
    drop(worker);
    release.send(()).unwrap();
    finish_rx
        .recv_timeout(Duration::from_secs(/*secs*/ 5))
        .unwrap();
}

#[tokio::test]
async fn expired_setup_discards_delivery_and_keeps_worker_busy_until_it_returns() {
    // Expiry must also be enforced by the worker when the UI has not polled yet.
    for poll_before_release in [true, false] {
        let mut worker = ClipboardWorker::default();
        let (frames, mut scheduled) = FrameRequester::test_channel();
        let (started, start_rx) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let (writes, write_rx) = mpsc::channel();
        worker
            .start(
                frames.clone(),
                move |text, _, setup| {
                    started.send(()).unwrap();
                    released.recv().unwrap();
                    let outcome = setup.begin_delivery().map(|()| {
                        writes.send(text.to_owned()).unwrap();
                        CopyOutcome::Copied(None)
                    });
                    (outcome, None)
                },
                || |_| unreachable!("copy-only backend"),
            )
            .unwrap();
        worker
            .copy("abandoned".into(), CopyFormat::PlainText, frames.clone())
            .unwrap();
        start_rx.recv_timeout(SETUP_TIMEOUT).unwrap();
        scheduled.try_recv().unwrap();
        assert!(worker.poll().is_none());
        // Every poll re-arms the setup deadline after earlier UI draws consume it.
        assert!(scheduled.try_recv().is_ok());
        let setup = &worker.pending.as_ref().unwrap().1;
        *setup.phase.lock().unwrap() = Setup::Pending(Instant::now());
        let failure = (1, Err(SETUP_TIMEOUT_MESSAGE.into()));
        if poll_before_release {
            assert_eq!(worker.poll(), Some(&failure));
        }
        assert!(worker.is_busy());
        assert_eq!(
            worker.copy("retry".into(), CopyFormat::PlainText, frames.clone()),
            Ok(CopyStatus::Busy)
        );
        release.send(()).unwrap();
        tokio::time::timeout(SETUP_TIMEOUT, async {
            while worker.is_busy() {
                worker.poll();
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(worker.poll(), Some(&failure));
        assert!(write_rx.try_recv().is_err());
        assert!(start_rx.try_recv().is_err());
        worker
            .copy("fresh".into(), CopyFormat::PlainText, frames)
            .unwrap();
        start_rx.recv_timeout(SETUP_TIMEOUT).unwrap();
        assert_eq!(worker.poll(), Some(&failure));
        release.send(()).unwrap();
        assert_eq!(write_rx.recv_timeout(SETUP_TIMEOUT).unwrap(), "fresh");
        tokio::time::timeout(SETUP_TIMEOUT, async {
            while worker.is_busy() {
                worker.poll();
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(worker.poll(), Some(&(2, Ok(CopyStatus::Confirmed))));
    }
}

#[test]
fn drop_waits_for_response_channel_disconnect() {
    let (requests, _incoming) = mpsc::channel();
    let (outgoing, responses) = mpsc::sync_channel(/*bound*/ 0);
    let mut worker = ClipboardWorker::default();
    worker.backend = Backend::Thread(requests);
    worker.responses = Some(responses);
    worker
        .copy(
            "text".into(),
            CopyFormat::PlainText,
            FrameRequester::test_dummy(),
        )
        .unwrap();
    let cleanup = std::thread::spawn(move || {
        // The second rendezvous probes cleanup after receiving a result: shutdown
        // must wait for disconnection, not mistake the first result for handoff.
        for _ in 0..2 {
            outgoing
                .send(Response {
                    result: Ok(CopyStatus::Confirmed),
                    terminal_sequence: None,
                })
                .unwrap();
        }
    });
    drop(worker);
    cleanup.join().unwrap();
}

#[test]
fn delivery_claim_cannot_be_abandoned() {
    let setup = CopySetup {
        phase: Mutex::new(Setup::Pending(Instant::now() + SETUP_TIMEOUT)),
        frames: FrameRequester::test_dummy(),
        owner: None,
    };
    assert_eq!(setup.begin_delivery(), Ok(()));
    assert!(
        !setup
            .phase
            .lock()
            .unwrap()
            .timed_out(Instant::now() + SETUP_TIMEOUT)
    );
    // Backend fallback checks cannot revoke a delivery that already began.
    assert_eq!(setup.begin_delivery(), Ok(()));
}

#[tokio::test]
async fn right_click_paste_uses_normal_input_and_discards_stale_reads() {
    use codex_config::types::RightClickPaste;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;
    let mut tui = crate::tui::test_support::make_test_tui().unwrap();
    let (started, start_rx) = mpsc::channel();
    let (release, released) = mpsc::channel();
    tui.clipboard
        .start(
            tui.frame_requester(),
            |_, _, _| unreachable!("no selection"),
            move || {
                move |_| {
                    started.send(()).unwrap();
                    released.recv().unwrap();
                    Ok("café\r\nsecond line\n".into())
                }
            },
        )
        .unwrap();
    let mut app = Box::new(crate::app::test_support::make_test_app().await);
    app.local_settings.tui.right_click_paste = RightClickPaste::On;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config)
        .await
        .unwrap();
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Right),
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_tui_event(&mut tui, &mut server, TuiEvent::Mouse(click))
        .await
        .unwrap();
    assert!(!tui.clipboard.is_busy());
    let ctrl_v = KeyCode::Char('v');
    let shift_insert = KeyCode::Insert;
    for (shortcut, change, expected) in [
        (None, "none", "draft café\nsecond line\n"),
        (None, "native", "draft native"),
        (None, "edit", "replacement"),
        (None, "disable", "draft "),
        (Some(ctrl_v), "none", "draft café\nsecond line\n"),
        (Some(shift_insert), "none", "draft café\nsecond line\n"),
        (Some(ctrl_v), "submit", "draft café\nsecond line\n"),
        (Some(ctrl_v), "queue", "draft café\nsecond line\n"),
        (Some(ctrl_v), "native", "draft native"),
        (Some(shift_insert), "edit", "replacement"),
        (Some(ctrl_v), "click", "draft "),
        // Last, since parent-owned threads no longer allow editing the draft.
        (Some(shift_insert), "readonly", "draft "),
    ] {
        // Shortcuts remain eligible inline, with mouse paste disabled.
        tui.set_owned_screen(shortcut.is_none()).unwrap();
        app.local_settings.tui.right_click_paste = if shortcut.is_some() {
            RightClickPaste::Off
        } else {
            RightClickPaste::On
        };
        app.chat_widget.apply_external_edit("draft ".into());
        // Cover a read still running, and a completed read awaiting its Draw.
        let read_completed = shortcut == Some(ctrl_v) && matches!(change, "none" | "queue");
        if shortcut.is_some() {
            // Enter at the NoImage fallback, independently of the host clipboard.
            app.start_clipboard_text_paste(
                &mut tui,
                PasteSource::Clipboard,
                shortcut,
                /*image_error*/ None,
            );
        } else {
            app.handle_tui_event(&mut tui, &mut server, TuiEvent::Mouse(click))
                .await
                .unwrap();
        }
        start_rx.recv_timeout(SETUP_TIMEOUT).unwrap();
        if let Some(key) = shortcut {
            app.handle_tui_event(
                &mut tui,
                &mut server,
                TuiEvent::Key(KeyEvent {
                    kind: KeyEventKind::Release,
                    ..KeyEvent::from(key)
                }),
            )
            .await
            .unwrap();
            if read_completed {
                // The read may complete on a key event, before Draw delivers the paste.
                release.send(()).unwrap();
                tokio::time::timeout(SETUP_TIMEOUT, async {
                    while tui.clipboard.is_busy() {
                        tui.clipboard.poll();
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
            }
            if change == "none" {
                // Shift+Insert is a native paste shortcut only on Windows.
                let other = if cfg!(windows) && key == ctrl_v {
                    KeyEvent::new(shift_insert, KeyModifiers::SHIFT)
                } else {
                    KeyEvent::new(ctrl_v, KeyModifiers::CONTROL)
                };
                app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(other))
                    .await
                    .unwrap();
            }
        } else if change == "none" {
            app.handle_tui_event(&mut tui, &mut server, TuiEvent::Mouse(click))
                .await
                .unwrap();
            assert!(start_rx.try_recv().is_err());
            assert_eq!(
                tui.clipboard
                    .copy("copy".into(), CopyFormat::PlainText, tui.frame_requester()),
                Ok(CopyStatus::Busy)
            );
            app.handle_tui_event(
                &mut tui,
                &mut server,
                TuiEvent::Mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Right),
                    ..click
                }),
            )
            .await
            .unwrap();
        }
        if matches!(change, "submit" | "queue") {
            let code = if change == "submit" {
                KeyCode::Enter
            } else {
                KeyCode::Tab
            };
            for kind in [
                KeyEventKind::Press,
                KeyEventKind::Repeat,
                KeyEventKind::Release,
            ] {
                app.handle_tui_event(
                    &mut tui,
                    &mut server,
                    TuiEvent::Key(KeyEvent {
                        kind,
                        ..code.into()
                    }),
                )
                .await
                .unwrap();
            }
            assert_eq!(app.chat_widget.composer_text_with_pending(), "draft ");
            if change == "submit" {
                insta::assert_snapshot!(
                    "pending_clipboard_submit",
                    crate::chatwidget::tests::helpers::normalize_snapshot_paths(
                        crate::chatwidget::tests::helpers::render_bottom_popup(
                            &app.chat_widget,
                            /*width*/ 80
                        )
                    )
                );
            }
        } else if change == "native" {
            app.handle_tui_event(&mut tui, &mut server, TuiEvent::Paste("native".into()))
                .await
                .unwrap();
        } else if change == "edit" {
            app.chat_widget.apply_external_edit("replacement".into());
        } else if change == "disable" {
            app.local_settings.tui.right_click_paste = RightClickPaste::Off;
        } else if change == "click" {
            app.handle_tui_event(&mut tui, &mut server, TuiEvent::Mouse(click))
                .await
                .unwrap();
        } else if change == "readonly" {
            app.chat_widget.set_parent_owned_thread();
        }
        if !read_completed {
            release.send(()).unwrap();
        }
        tokio::time::timeout(SETUP_TIMEOUT, async {
            while tui.clipboard.is_busy() {
                app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)
                    .await
                    .unwrap();
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)
            .await
            .unwrap();
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            expected,
            "{shortcut:?} {change}"
        );
        if shortcut.is_some() && change == "none" {
            insta::assert_snapshot!(
                "shortcut_clipboard_paste",
                crate::chatwidget::tests::helpers::normalize_snapshot_paths(
                    crate::chatwidget::tests::helpers::render_bottom_popup(
                        &app.chat_widget,
                        /*width*/ 80
                    )
                )
            );
        }
    }
}

#[test]
fn expired_text_read_rejects_backlog_and_discards_late_completion() {
    let mut worker = ClipboardWorker::default();
    let (release, released) = mpsc::channel();
    worker
        .start(
            FrameRequester::test_dummy(),
            |_, _, _| unreachable!(),
            move || {
                move |_| {
                    released.recv().unwrap();
                    Ok("late".into())
                }
            },
        )
        .unwrap();
    let request = worker
        .read_text(PasteSource::Clipboard, FrameRequester::test_dummy())
        .unwrap()
        .unwrap();
    worker.pending_read.as_mut().unwrap().deadline = Instant::now();
    worker.poll();
    assert_eq!(
        worker.take_text_result(),
        Some(Err("clipboard read timed out".into()))
    );
    assert!(
        worker
            .read_text(PasteSource::Clipboard, FrameRequester::test_dummy())
            .unwrap()
            .is_none()
    );
    release.send(()).unwrap();
    let deadline = Instant::now() + SETUP_TIMEOUT;
    while worker.is_busy() && Instant::now() < deadline {
        worker.poll();
        std::thread::yield_now();
    }
    assert!(!worker.is_busy());
    assert_eq!(worker.take_text_result(), None);
    // A completion harvested by a non-draw event must retain its acceptance deadline.
    worker.read_result = Some((
        Instant::now(),
        Arc::downgrade(&request),
        Ok("completed but no longer current".into()),
    ));
    assert_eq!(
        worker.take_text_result(),
        Some(Err("clipboard read timed out".into()))
    );
}

#[tokio::test(start_paused = true)]
async fn cloud_handoff_keeps_an_owned_clipboard_read_until_completion_or_input() {
    use crate::app::test_support::ClipboardHandoff;
    use codex_config::types::RightClickPaste;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let shortcut = Some(KeyCode::Char('v'));
    for (shortcut, input) in [
        (None, None),
        (shortcut, None),
        (shortcut, Some(TuiEvent::FocusLost)),
        (shortcut, Some(TuiEvent::Key(KeyCode::Enter.into()))),
    ] {
        let mut app = crate::app::test_support::make_test_app().await;
        let mut tui = crate::tui::test_support::make_test_tui().unwrap();
        let config = toml::from_str("composer.submit = ['enter', 'ctrl-x enter']").unwrap();
        let keymap = crate::keymap::RuntimeKeymap::from_config(&config).unwrap();
        app.chat_widget.apply_keymap_update(config, &keymap);
        app.keymap = keymap;
        app.chat_widget.apply_external_edit("draft ".into());
        app.local_settings.tui.right_click_paste = RightClickPaste::On;
        app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Owned;
        tui.set_owned_screen(shortcut.is_none()).unwrap();
        let (requests, incoming) = mpsc::channel();
        tui.clipboard.backend = Backend::Thread(requests);

        let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
        if shortcut.is_some() {
            // Start at the Windows NoImage fallback without accessing the host clipboard.
            app.start_clipboard_text_paste(
                &mut tui,
                PasteSource::Clipboard,
                shortcut,
                /*image_error*/ None,
            );
        } else {
            events_tx
                .send(TuiEvent::Key(KeyCode::Char('x').into()))
                .unwrap();
            events_tx
                .send(TuiEvent::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Right),
                    column: 1,
                    row: 1,
                    modifiers: KeyModifiers::NONE,
                }))
                .unwrap();
        }
        let (prepared_tx, prepared_rx) = tokio::sync::oneshot::channel();
        let events = tokio_stream::wrappers::UnboundedReceiverStream::new(events_rx);
        let expected = if shortcut.is_none() {
            "draft xpasted"
        } else if matches!(input, Some(TuiEvent::FocusLost)) {
            "draft "
        } else {
            "draft pasted"
        };
        {
            let wait = crate::app::wait_for_cloud_switch(
                &mut app,
                &mut tui,
                prepared_rx,
                events,
                ClipboardHandoff::SettleBeforeNextView,
            );
            tokio::pin!(wait);
            assert!(futures::poll!(&mut wait).is_pending());
            let Request::Read { response, .. } = incoming.try_recv().expect("clipboard text read")
            else {
                panic!("expected a clipboard text read");
            };
            prepared_tx.send(()).unwrap();
            assert!(futures::poll!(&mut wait).is_pending());
            // Let the immediate terminal drain expire while the read is still outstanding.
            tokio::time::advance(Duration::from_millis(20)).await;
            assert!(futures::poll!(&mut wait).is_pending());
            events_tx.send(TuiEvent::Draw).unwrap();
            assert!(futures::poll!(&mut wait).is_pending());

            if let Some(event) = input {
                if matches!(event, TuiEvent::Key(_)) {
                    events_tx.send(event.clone()).unwrap();
                    let prefix = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
                    events_tx.send(TuiEvent::Key(prefix)).unwrap();
                }
                events_tx.send(event).unwrap();
            }
            response.send(Ok("pasted".into())).unwrap();
            events_tx.send(TuiEvent::Draw).unwrap();
            wait.await.unwrap();
        }
        assert!(!app.chat_widget.cloud_submission_pending());
        assert_eq!(app.chat_widget.composer_text_with_pending(), expected);
    }
}

#[test]
fn latest_primary_is_published_before_read_but_does_not_preempt_explicit_copy() {
    let frames = FrameRequester::test_dummy();
    let (requests, incoming) = mpsc::channel();
    let (outgoing, responses) = mpsc::channel();
    let mut worker = ClipboardWorker::default();
    worker.backend = Backend::Thread(requests);
    worker.responses = Some(responses);
    let complete = || {
        outgoing
            .send(Response {
                result: Ok(CopyStatus::Confirmed),
                terminal_sequence: None,
            })
            .unwrap();
    };
    worker
        .copy("original".into(), CopyFormat::PlainText, frames.clone())
        .unwrap();
    assert!(matches!(incoming.try_recv(), Ok(Request::Copy { .. })));
    let (result, _old) = worker.select(
        "old".into(),
        CopyFormat::PlainText,
        CopyDestination::Primary,
        frames.clone(),
    );
    assert_eq!(result, Ok(CopyStatus::Busy));
    let (result, _latest) = worker.select(
        "**visit the café**".into(),
        CopyFormat::Markdown,
        CopyDestination::ClipboardAndPrimary("visit the café".into()),
        frames.clone(),
    );
    assert_eq!(result, Ok(CopyStatus::Busy));
    let _read = worker
        .read_text(PasteSource::Primary, frames.clone())
        .unwrap()
        .unwrap();
    assert!(
        worker
            .read_text(PasteSource::Clipboard, frames.clone())
            .unwrap()
            .is_none()
    );
    assert!(incoming.try_recv().is_err());
    complete();
    assert_eq!(worker.poll(), Some(&(1, Ok(CopyStatus::Confirmed))));
    // This models a completion arriving with a real copy key, before an idle draw.
    assert_eq!(
        worker.copy("explicit".into(), CopyFormat::PlainText, frames.clone()),
        Ok(CopyStatus::Pending(2))
    );
    assert!(
        matches!(incoming.try_recv(), Ok(Request::Copy { text, destination: CopyDestination::Clipboard, .. })
        if text.as_ref() == "explicit")
    );
    worker.advance(frames.clone());
    assert!(incoming.try_recv().is_err());
    complete();
    worker.poll();
    worker.advance(frames.clone());
    assert!(
        matches!(incoming.try_recv(), Ok(Request::Copy { text, format: CopyFormat::PlainText, destination: CopyDestination::Primary, .. })
        if text.as_ref() == "visit the café")
    );
    assert!(incoming.try_recv().is_err());
    complete();
    worker.poll();
    worker.advance(frames);
    let Ok(Request::Read {
        source: PasteSource::Primary,
        response,
        ..
    }) = incoming.try_recv()
    else {
        panic!("one PRIMARY read must follow the latest publication");
    };
    response.send(Ok("visit the café".into())).unwrap();
    worker.poll();
    assert_eq!(worker.take_text_result(), Some(Ok("visit the café".into())));
    assert!(incoming.try_recv().is_err());
    drop(outgoing);
}

#[test]
fn cancelling_owners_after_poll_drops_deferred_work_without_releasing_worker_early() {
    let frames = FrameRequester::test_dummy();
    let (requests, incoming) = mpsc::channel();
    let (outgoing, responses) = mpsc::channel();
    let mut worker = ClipboardWorker::default();
    worker.backend = Backend::Thread(requests);
    worker.responses = Some(responses);
    worker
        .copy("active".into(), CopyFormat::PlainText, frames.clone())
        .unwrap();
    assert!(matches!(incoming.try_recv(), Ok(Request::Copy { .. })));
    let (_, selection) = worker.select(
        "cancelled".into(),
        CopyFormat::PlainText,
        CopyDestination::Primary,
        frames.clone(),
    );
    let read = worker
        .read_text(PasteSource::Primary, frames.clone())
        .unwrap()
        .unwrap();
    worker.poll();
    drop(selection);
    drop(read);
    worker.advance(frames.clone());
    assert!(worker.is_busy());
    assert!(incoming.try_recv().is_err());
    outgoing
        .send(Response {
            result: Ok(CopyStatus::Confirmed),
            terminal_sequence: None,
        })
        .unwrap();
    worker.poll();
    worker.advance(frames.clone());
    assert!(!worker.is_busy());
    assert!(worker.take_text_result().is_none());
    assert!(incoming.try_recv().is_err());

    let read = worker
        .read_text(PasteSource::Primary, frames.clone())
        .unwrap()
        .unwrap();
    let Ok(Request::Read { response, .. }) = incoming.try_recv() else {
        panic!("an available read must start immediately");
    };
    response
        .send(Ok("completed before validation".into()))
        .unwrap();
    worker.poll();
    drop(read);
    assert!(worker.take_text_result().is_none());
    let (_, selection) = worker.select(
        "cancelled during setup".into(),
        CopyFormat::PlainText,
        CopyDestination::Primary,
        frames,
    );
    let Ok(Request::Copy { setup, .. }) = incoming.try_recv() else {
        panic!("selection must reach the worker");
    };
    drop(selection);
    assert_eq!(
        setup.begin_delivery(),
        Err("selection ended before clipboard delivery".into())
    );
    drop(outgoing);
}
