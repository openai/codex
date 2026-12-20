use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use pretty_assertions::assert_eq;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use std::sync::Arc;
use tokio::sync::mpsc::unbounded_channel;
use tokio_stream::StreamExt;

use super::StartupDraftInitialScreen;
use super::StartupDraftPump;
use super::StartupDraftSessionAction;
use super::handle_startup_draft_key;
use super::startup_draft_bottom_pane;
use super::startup_draft_renderable;
use super::startup_session_header;
use crate::app_event_sender::AppEventSender;
use crate::legacy_core::config::ConfigBuilder;
use crate::render::renderable::Renderable;
use crate::resume_picker::SessionSelection;
use crate::tui::FrameRequester;
use crate::tui::TuiEvent;

pub(crate) fn startup_test_pump<I>(events: I) -> StartupDraftPump
where
    I: Iterator<Item = TuiEvent> + Send + 'static,
{
    let (tx, rx) = unbounded_channel();
    let mut blossom = crate::empty_state_animation::EmptyStateAnimation::default();
    blossom.start_fresh();
    let header = startup_session_header(/*cwd*/ None);
    StartupDraftPump {
        command_center: None,
        header,
        blossom: std::cell::RefCell::new(blossom),
        motion: crate::motion::MotionMode::Animated,
        max_conversation_width: None,
        bottom_pane: startup_draft_bottom_pane(
            AppEventSender::new(tx),
            FrameRequester::test_dummy(),
            /*enhanced_keys_supported*/ false,
        ),
        events: Box::pin(futures::stream::iter(events)),
        app_event_rx: rx,
        initial_screen: StartupDraftInitialScreen::Composer,
        session_action: StartupDraftSessionAction::New,
        resolved_selection: None,
        configured_cwd: None,
        pending_paste_newline: None,
        submission_pending: false,
        key_chord_matcher: Default::default(),
        key_chords: crate::keymap::RuntimeKeymap::defaults().chords.clone(),
    }
}

pub(crate) fn quiet_startup_test_pump() -> StartupDraftPump {
    let mut pump = startup_test_pump(std::iter::empty());
    pump.events = Box::pin(futures::stream::pending());
    pump
}

pub(crate) fn startup_test_pump_with_input(text: &str) -> StartupDraftPump {
    let mut pump = startup_test_pump(std::iter::once(TuiEvent::Paste(text.to_string())));
    pump.events = Box::pin(pump.events.chain(futures::stream::pending()));
    pump
}

#[tokio::test]
async fn new_session_composer_renders_edits_before_thread_start_finishes() {
    let (finish_start, started) = tokio::sync::oneshot::channel();
    let mut pump = startup_test_pump(
        [
            TuiEvent::Paste("draft while opening".into()),
            TuiEvent::Key(KeyCode::Enter.into()),
        ]
        .into_iter(),
    );
    pump.session_action = StartupDraftSessionAction::NewWhileRunning;
    pump.events = Box::pin(
        pump.events
            .chain(futures::stream::once(async move {
                finish_start.send(()).expect("release thread start");
                TuiEvent::Draw
            }))
            .chain(futures::stream::pending()),
    );
    let mut tui = crate::tui::test_support::make_test_tui().expect("create test terminal");

    StartupDraftPump::run_during_navigation(Some(&mut pump), &mut tui, started)
        .await
        .expect("finish thread start");

    let frame = tui.terminal.previous_buffer();
    let draft_line = frame
        .content()
        .chunks(usize::from(frame.area.width))
        .map(|row| {
            row.iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
        })
        .find(|row| row.contains("draft while opening"))
        .expect("the typed draft was visible while thread start was pending");
    insta::assert_snapshot!(draft_line.trim(), @"› draft while opening");
    assert_eq!(pump.take_draft().text, "draft while opening");
    assert!(!pump.take_submission_intent());
}

#[tokio::test]
async fn failed_new_session_drains_queued_enter_before_returning_the_draft() {
    let mut pump = quiet_startup_test_pump();
    pump.session_action = StartupDraftSessionAction::NewWhileRunning;
    pump.bottom_pane.insert_str("draft for the new thread");
    let (enter_polled, mut enter_was_polled) = tokio::sync::oneshot::channel();
    pump.events = Box::pin(futures::stream::once(async move {
        enter_polled.send(()).expect("observe the queued Enter");
        TuiEvent::Key(KeyCode::Enter.into())
    }));
    let (mut old_chat, _events, _rx, _ops) =
        crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;
    let mut tui = crate::tui::test_support::make_test_tui().expect("create test terminal");

    pump.handoff_after_navigation(&mut tui, &mut old_chat, /*opened_new_session*/ false)
        .await;

    assert_eq!(enter_was_polled.try_recv(), Ok(()));
    let frame = tui.terminal.previous_buffer();
    let failure_hint = frame
        .content()
        .chunks(usize::from(frame.area.width))
        .map(|row| {
            row.iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
        })
        .find(|row| row.contains("New conversation did not open"))
        .expect("the failure frame was painted before the handoff returned");
    insta::assert_snapshot!(failure_hint.trim(), @"New conversation did not open draft kept");
    assert_eq!(
        old_chat.composer_text_with_pending(),
        "draft for the new thread"
    );
}

#[tokio::test(start_paused = true)]
async fn new_session_handoff_keeps_delayed_raw_paste_newline() {
    let mut tui = crate::tui::test_support::make_test_tui().expect("create test terminal");
    for draw_before_newline in [false, true] {
        let mut pump = quiet_startup_test_pump();
        pump.session_action = StartupDraftSessionAction::NewWhileRunning;
        for character in "first line".chars() {
            pump.handle_event(&mut tui, TuiEvent::Key(KeyCode::Char(character).into()))
                .expect("buffer the first paste line");
        }
        pump.events = Box::pin(
            futures::stream::once(async move {
                tokio::time::sleep(std::time::Duration::from_millis(/*millis*/ 70)).await;
                if draw_before_newline {
                    TuiEvent::Draw
                } else {
                    TuiEvent::Key(KeyCode::Enter.into())
                }
            })
            .chain(futures::stream::iter(
                draw_before_newline
                    .then_some(TuiEvent::Key(KeyCode::Enter.into()))
                    .into_iter()
                    .chain(
                        "second line"
                            .chars()
                            .map(|c| TuiEvent::Key(KeyCode::Char(c).into())),
                    ),
            )),
        );
        let (mut chat, _events, _rx, _ops) =
            crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;

        pump.handoff_after_navigation(&mut tui, &mut chat, /*opened_new_session*/ true)
            .await;

        assert_eq!(chat.composer_text_with_pending(), "first line\nsecond line");
    }
}

#[test]
fn startup_draft_renders_full_empty_and_multiline_composer_frames() {
    let mut snapshots = Vec::new();

    for (label, width, text, session_action) in [
        ("empty", 48, "", StartupDraftSessionAction::New),
        ("configured", 48, "", StartupDraftSessionAction::New),
        ("resuming", 48, "", StartupDraftSessionAction::Resume),
        (
            "forking",
            48,
            "draft while loading",
            StartupDraftSessionAction::Fork,
        ),
        (
            "multiline",
            48,
            "first startup line\nsecond startup line",
            StartupDraftSessionAction::New,
        ),
        (
            "narrow",
            18,
            "first startup line\nsecond startup line",
            StartupDraftSessionAction::New,
        ),
    ] {
        let mut pump = startup_test_pump(std::iter::empty());
        pump.session_action = session_action;
        if label == "configured" {
            pump.header = startup_session_header(Some(std::path::Path::new("workspace")));
        }
        pump.bottom_pane
            .set_composer_text(text.to_string(), Vec::new(), Vec::new());
        let renderable =
            startup_draft_renderable(&pump.header, &pump.bottom_pane, pump.session_action);
        assert_eq!(
            renderable.desired_height(width),
            startup_draft_renderable(
                &pump.header,
                &pump.bottom_pane,
                StartupDraftSessionAction::New,
            )
            .desired_height(width),
            "loading status should reuse the existing gap above the composer"
        );
        let area = Rect::new(
            /*x*/ 0,
            /*y*/ 0,
            width,
            renderable.desired_height(width),
        );
        let mut buffer = Buffer::empty(area);
        renderable.render(area, &mut buffer);
        let cursor = renderable
            .cursor_pos(area)
            .expect("keep the editable composer cursor visible below its header");
        let frame = (0..area.height)
            .map(|row| {
                (0..area.width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
            .replace(crate::version::CODEX_CLI_VERSION, "<VERSION>");

        assert!(
            cursor.1 >= pump.header.desired_height(width),
            "the composer cursor should remain below the startup header"
        );
        snapshots.push(format!("{label} ({width} columns):\n{frame}"));
    }

    insta::assert_snapshot!("startup_draft_full_frames", snapshots.join("\n---\n"));
}

#[test]
fn ssh_fallback_renders_inline_startup() {
    let pump = startup_test_pump(std::iter::empty());
    let owned_layout = super::layout::OwnedStartupLayout::new(&pump);
    let mut frames = Vec::new();
    for prefer_inline_screen in [false, true] {
        let owned = crate::determine_alt_screen_mode(
            /*no_alt_screen*/ false,
            codex_config::types::AltScreenMode::Auto,
            prefer_inline_screen,
        );
        let renderable = if owned {
            crate::render::renderable::RenderableItem::Borrowed(&owned_layout)
        } else {
            startup_draft_renderable(
                &pump.header,
                &pump.bottom_pane,
                StartupDraftSessionAction::New,
            )
        };
        let width = 48;
        let height = if owned {
            16
        } else {
            renderable.desired_height(width)
        };
        let area = Rect::new(/*x*/ 0, /*y*/ 0, width, height);
        let mut buffer = Buffer::empty(area);
        renderable.render(area, &mut buffer);
        assert!(
            buffer
                .content
                .iter()
                .any(|cell| { cell.symbol() == ">" && cell.fg == crate::style::accent_color() })
        );
        let frame = (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        frames.push(format!(
            "prefer_inline_screen={prefer_inline_screen}, owned={owned}\n{frame}"
        ));
    }
    insta::assert_snapshot!(
        "ssh_startup",
        frames
            .join("\n---\n")
            .replace(crate::version::CODEX_CLI_VERSION, "<VERSION>")
    );
}

#[tokio::test]
async fn startup_draft_clears_loading_status_when_starting_fresh() {
    let mut snapshots = Vec::new();
    let render_frame = |pump: &StartupDraftPump| {
        let width = 48;
        let renderable =
            startup_draft_renderable(&pump.header, &pump.bottom_pane, pump.session_action);
        let area = Rect::new(
            /*x*/ 0,
            /*y*/ 0,
            width,
            renderable.desired_height(width),
        );
        let mut buffer = Buffer::empty(area);
        renderable.render(area, &mut buffer);
        (0..area.height)
            .map(|row| {
                (0..area.width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
            .replace(crate::version::CODEX_CLI_VERSION, "<VERSION>")
    };

    for (label, initial_screen, session_action) in [
        (
            "resume lookup fallback",
            StartupDraftInitialScreen::Composer,
            StartupDraftSessionAction::Resume,
        ),
        (
            "fork lookup fallback",
            StartupDraftInitialScreen::Composer,
            StartupDraftSessionAction::Fork,
        ),
        (
            "resume picker cancellation",
            StartupDraftInitialScreen::SessionPicker,
            StartupDraftSessionAction::Resume,
        ),
        (
            "fork picker cancellation",
            StartupDraftInitialScreen::SessionPicker,
            StartupDraftSessionAction::Fork,
        ),
    ] {
        let mut pump = startup_test_pump(std::iter::empty());
        pump.initial_screen = initial_screen;
        pump.session_action = session_action;
        pump.blossom.borrow_mut().dismiss();
        if initial_screen == StartupDraftInitialScreen::Composer {
            pump.bottom_pane.insert_str("draft while loading");
        }
        let mut tui = crate::tui::test_support::make_test_tui().expect("create test terminal");
        pump.redraw_if_visible(&mut tui)
            .expect("respect the initial composer or picker screen");
        let before = if tui.terminal.viewport_area.is_empty() {
            "hidden while picker owns input".to_string()
        } else {
            render_frame(&pump)
        };

        pump.update_session_selection(&mut tui, &SessionSelection::StartFresh)
            .expect("clear the loading status after a fresh-session selection");
        assert!(pump.blossom.borrow().is_eligible());
        if initial_screen == StartupDraftInitialScreen::SessionPicker {
            assert!(tui.terminal.viewport_area.is_empty());
            pump.show(&mut tui)
                .expect("reveal the fresh-session composer after the picker");
        }
        let after = render_frame(&pump);
        assert!(!after.contains("Resuming session"));
        assert!(!after.contains("Forking session"));
        if initial_screen == StartupDraftInitialScreen::Composer {
            assert_eq!(pump.bottom_pane.composer_text(), "draft while loading");
        }
        snapshots.push(format!("{label}:\nbefore:\n{before}\nafter:\n{after}"));
    }

    insta::assert_snapshot!(
        "startup_draft_fresh_session_transitions",
        snapshots.join("\n---\n")
    );
}

#[tokio::test]
async fn first_startup_frame_caps_the_draft_without_resizing_the_viewport() -> anyhow::Result<()> {
    use ratatui::layout::Size;
    use ratatui::style::Color;

    let size = Size::new(/*width*/ 164, /*height*/ 57);
    let draft = format!("{}last startup word", "draft ".repeat(15));
    let colors = crate::terminal_probe::DefaultColors {
        fg: (225, 225, 225),
        bg: (32, 37, 49),
    };
    crate::terminal_palette::with_test_default_colors(colors, || {
        let composer_bg = crate::style::user_message_bg(colors.bg);
        let mut snapshots = Vec::new();
        for (mode, owned) in [("inline", false), ("owned", true)] {
            let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
            tui.terminal.ambiguous_width = crate::width::AmbiguousWidth::Wide;
            tui.set_owned_screen(owned)?;
            let mut pump = StartupDraftPump::new(
                &tui,
                StartupDraftInitialScreen::Composer,
                StartupDraftSessionAction::New,
            );
            pump.motion = crate::motion::MotionMode::Reduced;
            pump.max_conversation_width = Some(80);
            for (text, line) in [("", "Ask Codex"), (&draft, "› draft")] {
                pump.bottom_pane.insert_str(text);
                pump.show(&mut tui)?;

                let buffer = tui.terminal.previous_buffer();
                assert_eq!(buffer.area.width, size.width);
                let rows = buffer
                    .content()
                    .chunks(usize::from(size.width))
                    .collect::<Vec<_>>();
                let row_text = |row: &[ratatui::buffer::Cell]| {
                    row.iter()
                        .map(ratatui::buffer::Cell::symbol)
                        .collect::<String>()
                };
                let composer_row = rows
                    .iter()
                    .position(|row| row_text(row).contains(line))
                    .expect("the first frame displays the placeholder or draft");
                assert_eq!(rows[composer_row][79].bg, composer_bg);
                assert_eq!(rows[composer_row][80].bg, Color::Reset);
                assert!(tui.terminal.last_known_cursor_pos.x < 80);
                if !text.is_empty() {
                    assert!(row_text(rows[composer_row + 1]).contains("last startup word"));
                    assert_eq!(rows[composer_row + 1][79].bg, composer_bg);
                    assert_eq!(rows[composer_row + 1][80].bg, Color::Reset);
                }

                for row in &rows[composer_row..composer_row + 1 + usize::from(!text.is_empty())] {
                    let shaded = row.iter().filter(|cell| cell.bg == composer_bg).count();
                    snapshots.push(format!(
                        "{mode} ({shaded}/{} shaded): {}",
                        row.len(),
                        row_text(row).trim_end()
                    ));
                }
            }
            // The composer must use the terminal's startup measurement even on the alternate screen.
            let x = tui.terminal.last_known_cursor_pos.x;
            pump.bottom_pane.insert_str("①");
            pump.show(&mut tui)?;
            assert_eq!(tui.terminal.last_known_cursor_pos.x, x + 2);
            tui.set_owned_screen(/*owned*/ false)?;
        }
        insta::assert_snapshot!("startup_composer_width", snapshots.join("\n"));
        Ok(())
    })
}

#[tokio::test]
async fn startup_draft_hydrates_its_header_without_moving_the_composer() {
    let codex_home = tempfile::tempdir().expect("create temporary Codex home");
    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await
        .expect("build startup configuration");
    let mut pump = startup_test_pump(std::iter::empty());
    let width = 80;
    let initial_height =
        startup_draft_renderable(&pump.header, &pump.bottom_pane, pump.session_action)
            .desired_height(width);

    assert_eq!(pump.header.raw_lines()[2].to_string(), "directory: loading");
    pump.apply_settings(
        &crate::test_support::client_settings(&config),
        config.cwd.as_path(),
    );
    let expected_directory = crate::history_cell::SessionHeaderHistoryCell::format_directory_inner(
        config.cwd.as_path(),
        /*max_width*/ None,
    );
    assert_eq!(
        pump.header.raw_lines()[2].to_string(),
        format!("directory: {expected_directory}")
    );
    assert_eq!(
        startup_draft_renderable(&pump.header, &pump.bottom_pane, pump.session_action)
            .desired_height(width),
        initial_height
    );
}

#[test]
fn startup_draft_preserves_literal_text_without_popups_or_startup_actions() {
    let mut pump = startup_test_pump(std::iter::empty());
    for character in "/quit @src $skill /tmp/image.png".chars() {
        handle_startup_draft_key(
            &mut pump.bottom_pane,
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
        )
        .expect("preserve literal startup text");
    }
    pump.bottom_pane.flush_composer_paste_burst();
    let expected = "/quit @src $skill /tmp/image.png";
    assert_eq!(pump.bottom_pane.composer_text(), expected);

    for key in [
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat),
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT),
        KeyEvent::new_with_kind(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ),
    ] {
        handle_startup_draft_key(&mut pump.bottom_pane, key).expect("ignore startup action");
    }

    assert_eq!(pump.bottom_pane.composer_text(), expected);
    assert!(pump.bottom_pane.composer_local_images().is_empty());
    assert!(pump.bottom_pane.no_modal_or_popup_active());
    assert!(pump.app_event_rx.try_recv().is_err());
}

#[test]
fn startup_draft_preserves_control_cancellation_and_forward_deletion() {
    let mut pump = startup_test_pump(std::iter::empty());
    for character in "abc".chars() {
        handle_startup_draft_key(
            &mut pump.bottom_pane,
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
        )
        .expect("buffer startup text before Ctrl+D");
    }
    assert!(pump.bottom_pane.is_in_paste_burst());
    handle_startup_draft_key(
        &mut pump.bottom_pane,
        KeyEvent::new(KeyCode::Left, KeyModifiers::NONE),
    )
    .expect("move inside the startup draft");
    handle_startup_draft_key(
        &mut pump.bottom_pane,
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
    )
    .expect("delete the character under the cursor");
    assert_eq!(pump.bottom_pane.composer_text(), "ab");

    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    handle_startup_draft_key(&mut pump.bottom_pane, ctrl_c)
        .expect("clear nonempty startup draft before cancelling");
    assert_eq!(pump.bottom_pane.composer_text(), "");

    handle_startup_draft_key(
        &mut pump.bottom_pane,
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
    )
    .expect("hold a startup character before cancellation");
    handle_startup_draft_key(&mut pump.bottom_pane, ctrl_c)
        .expect("clear the held character instead of cancelling startup");

    for key in [
        ctrl_c,
        KeyEvent::new(KeyCode::Char('\u{3}'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('\u{4}'), KeyModifiers::NONE),
    ] {
        let error = handle_startup_draft_key(&mut pump.bottom_pane, key)
            .expect_err("cancel the empty draft using normalized terminal shortcuts");
        assert!(super::StartupCancelled::matches(&error));
    }
}

#[test]
fn startup_draft_preserves_multiline_editing_without_submitting() {
    let mut pump = startup_test_pump(std::iter::empty());
    pump.bottom_pane.insert_str("first");

    for key in [
        KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('\n'), KeyModifiers::NONE),
    ] {
        handle_startup_draft_key(&mut pump.bottom_pane, key).expect("insert a startup newline");
    }
    pump.bottom_pane.flush_composer_paste_burst();
    handle_startup_draft_key(
        &mut pump.bottom_pane,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    )
    .expect("ignore startup submission");
    pump.bottom_pane.insert_str("second");

    assert_eq!(pump.bottom_pane.composer_text(), "first\n\n\n\nsecond");
    assert!(pump.app_event_rx.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn startup_draft_preserves_non_bracketed_multiline_pastes_without_submitting() {
    let payload = "有几个问题:\n问:\nfirst line\n\nsecond line\nthird line";
    let events = payload.chars().map(|character| {
        TuiEvent::Key(KeyEvent::new(
            if character == '\n' {
                KeyCode::Enter
            } else {
                KeyCode::Char(character)
            },
            KeyModifiers::NONE,
        ))
    });
    let mut pump = startup_test_pump(events);
    let mut tui = crate::tui::test_support::make_test_tui().expect("create test terminal");

    pump.flush_pending_events(&mut tui)
        .await
        .expect("preserve multiline non-bracketed paste");
    assert!(!pump.submission_pending);

    assert_eq!(pump.bottom_pane.composer_text(), payload);
    assert!(pump.app_event_rx.try_recv().is_err());

    pump.handle_event(
        &mut tui,
        TuiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
    )
    .expect("ignore standalone Enter after the paste finishes");
    assert_eq!(pump.bottom_pane.composer_text(), payload);
    assert!(pump.app_event_rx.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn startup_draft_preserves_deferred_paste_newlines_across_handoff() {
    let (event_tx, event_rx) = unbounded_channel();
    let mut pump = startup_test_pump(std::iter::empty());
    pump.events = Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(
        event_rx,
    ));
    let mut tui = crate::tui::test_support::make_test_tui().expect("create test terminal");

    for character in "first line".chars() {
        pump.handle_event(
            &mut tui,
            TuiEvent::Key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE)),
        )
        .expect("buffer the first non-bracketed paste line");
    }
    pump.handle_event(
        &mut tui,
        TuiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
    )
    .expect("defer an ambiguous paste newline");
    assert!(pump.pending_paste_newline.is_some());

    let continuation = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(/*millis*/ 10)).await;
        event_tx
            .send(TuiEvent::Key(KeyEvent::new(
                KeyCode::Char('s'),
                KeyModifiers::NONE,
            )))
            .expect("continue the paste during handoff");
    });
    pump.flush_pending_paste_newline(&mut tui)
        .await
        .expect("finish the deferred paste before startup handoff");
    continuation.await.expect("join the paste continuation");

    assert_eq!(pump.into_draft().text, "first line\ns");
}

#[tokio::test(start_paused = true)]
async fn startup_draft_does_not_turn_a_standalone_enter_into_a_newline_at_handoff() {
    let (_event_tx, event_rx) = unbounded_channel();
    let mut pump = startup_test_pump(std::iter::empty());
    pump.events = Box::pin(tokio_stream::wrappers::UnboundedReceiverStream::new(
        event_rx,
    ));
    let mut tui = crate::tui::test_support::make_test_tui().expect("create test terminal");

    for character in "first line".chars() {
        pump.handle_event(
            &mut tui,
            TuiEvent::Key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE)),
        )
        .expect("buffer startup typing");
    }
    pump.handle_event(
        &mut tui,
        TuiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
    )
    .expect("keep standalone startup Enter provisional");
    assert!(pump.pending_paste_newline.is_some());

    pump.flush_pending_paste_newline(&mut tui)
        .await
        .expect("discard standalone Enter after its lookahead expires");

    assert_eq!(pump.into_draft().text, "first line");
}

#[test]
fn startup_draft_allows_local_editor_shortcuts_without_startup_actions() {
    let mut pump = startup_test_pump(std::iter::empty());
    pump.bottom_pane.insert_str("first second");

    for (key, expected_cursor) in [
        (
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT),
            "first ".len(),
        ),
        (KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL), 0),
        (
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
            "first second".len(),
        ),
    ] {
        handle_startup_draft_key(&mut pump.bottom_pane, key).expect("apply editor movement");
        assert_eq!(pump.bottom_pane.composer_cursor(), expected_cursor);
    }
    handle_startup_draft_key(
        &mut pump.bottom_pane,
        KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
    )
    .expect("delete the previous word");
    assert_eq!(pump.bottom_pane.composer_text(), "first ");

    let mut keymap = crate::keymap::RuntimeKeymap::defaults();
    let editor = Arc::make_mut(&mut keymap.editor);
    editor.move_line_start = vec![crate::key_hint::ctrl(KeyCode::Char('z'))];
    editor.move_line_end = vec![crate::key_hint::ctrl(KeyCode::Char('v'))];
    editor.move_left = vec![crate::key_hint::ctrl(KeyCode::Char('s'))];
    editor.insert_newline = vec![crate::key_hint::plain(KeyCode::Enter)];
    keymap.composer.submit = vec![crate::key_hint::ctrl(KeyCode::Char('s'))];
    pump.bottom_pane.set_keymap_bindings(&keymap);
    handle_startup_draft_key(
        &mut pump.bottom_pane,
        KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL),
    )
    .expect("use a configured editor movement");
    assert_eq!(pump.bottom_pane.composer_cursor(), 0);

    handle_startup_draft_key(
        &mut pump.bottom_pane,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    )
    .expect("honor Enter rebound to local newline editing");
    assert_eq!(pump.bottom_pane.composer_cursor(), 1);
    assert_eq!(pump.bottom_pane.composer_text(), "\nfirst ");

    for key in [
        KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('\u{16}'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('\u{12}'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Char('\u{13}'), KeyModifiers::NONE),
    ] {
        handle_startup_draft_key(&mut pump.bottom_pane, key)
            .expect("ignore image, history, and configured submission actions");
    }

    keymap.composer.submit = vec![crate::key_hint::plain(KeyCode::Char('s'))];
    keymap.composer.queue = vec![crate::key_hint::plain(KeyCode::Char('q'))];
    keymap.composer.history_search_previous = vec![crate::key_hint::plain(KeyCode::Char('r'))];
    pump.bottom_pane.set_keymap_bindings(&keymap);
    for character in ['s', 'q', 'r'] {
        handle_startup_draft_key(
            &mut pump.bottom_pane,
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
        )
        .expect("ignore configured plain composer actions");
    }
    assert_eq!(pump.bottom_pane.composer_cursor(), 1);
    assert_eq!(pump.bottom_pane.composer_text(), "\nfirst ");
    assert!(pump.app_event_rx.try_recv().is_err());
}

#[cfg(target_os = "windows")]
#[tokio::test]
async fn startup_draft_preserves_windows_altgr_text_input() {
    let mut pump = startup_test_pump(std::iter::empty());
    pump.bottom_pane.insert_str("first");
    pump.pending_paste_newline = Some((tokio::time::Instant::now(), "\n".to_string()));
    let mut tui = crate::tui::test_support::make_test_tui().expect("create test terminal");
    pump.handle_event(
        &mut tui,
        TuiEvent::Key(KeyEvent::new(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        )),
    )
    .expect("preserve printable AltGr input");
    pump.bottom_pane.flush_composer_paste_burst();
    assert_eq!(pump.bottom_pane.composer_text(), "first\n@");
}

#[tokio::test]
async fn startup_draft_applies_paste_burst_preferences_without_losing_buffered_input() {
    let codex_home = tempfile::tempdir().expect("create temporary Codex home");
    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await
        .expect("build startup configuration");
    let mut settings = crate::test_support::client_settings(&config);
    let mut pump = startup_test_pump(std::iter::empty());

    handle_startup_draft_key(
        &mut pump.bottom_pane,
        KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
    )
    .expect("buffer input before startup configuration loads");
    assert!(pump.bottom_pane.is_in_paste_burst());
    assert_eq!(pump.bottom_pane.composer_text(), "");

    settings.tui.disable_paste_burst = Some(true);
    pump.apply_settings(&settings, config.cwd.as_path());
    assert_eq!(pump.bottom_pane.composer_text(), "a");
    assert!(!pump.bottom_pane.is_in_paste_burst());

    handle_startup_draft_key(
        &mut pump.bottom_pane,
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE),
    )
    .expect("insert text immediately when paste detection is disabled");
    assert_eq!(pump.bottom_pane.composer_text(), "ab");
    assert!(!pump.bottom_pane.is_in_paste_burst());

    settings.tui.disable_paste_burst = Some(false);
    pump.apply_settings(&settings, config.cwd.as_path());
    handle_startup_draft_key(
        &mut pump.bottom_pane,
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
    )
    .expect("restore paste detection after a later configuration change");
    assert_eq!(pump.bottom_pane.composer_text(), "ab");
    assert!(pump.bottom_pane.is_in_paste_burst());

    settings.tui.disable_paste_burst = Some(true);
    pump.apply_settings(&settings, config.cwd.as_path());
    assert_eq!(pump.bottom_pane.composer_text(), "abc");
    assert!(!pump.bottom_pane.is_in_paste_burst());
    assert!(pump.app_event_rx.try_recv().is_err());
}

#[tokio::test]
async fn startup_draft_applies_super_editor_keymap_without_inserting_pending_newline() {
    let codex_home = tempfile::tempdir().expect("create temporary Codex home");
    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await
        .expect("build startup configuration");
    let mut settings = crate::test_support::client_settings(&config);
    settings.tui.vim_mode_default = true;
    settings.tui.keymap.editor.move_line_start = Some(codex_config::types::KeybindingsSpec::One(
        codex_config::types::KeybindingSpec("super-z".to_string()),
    ));
    let mut pump = startup_test_pump(std::iter::empty());
    pump.bottom_pane.insert_str("draft");
    pump.apply_settings(&settings, config.cwd.as_path());
    assert!(!pump.bottom_pane.composer_is_vim_enabled());
    handle_startup_draft_key(
        &mut pump.bottom_pane,
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
    )
    .expect("insert ordinary text despite the configured Vim mode");
    pump.bottom_pane.flush_composer_paste_burst();
    assert_eq!(pump.bottom_pane.composer_text(), "draftx");
    pump.pending_paste_newline = Some((tokio::time::Instant::now(), "\n".to_string()));
    let mut tui = crate::tui::test_support::make_test_tui().expect("create test terminal");
    pump.handle_event(
        &mut tui,
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::SUPER)),
    )
    .expect("honor a configured safe editor shortcut");
    pump.bottom_pane.flush_composer_paste_burst();
    assert_eq!(pump.bottom_pane.composer_cursor(), 0);
    assert_eq!(pump.bottom_pane.composer_text(), "draftx");
    settings.tui.keymap.composer.history_search_previous =
        Some(codex_config::types::KeybindingsSpec::One(
            codex_config::types::KeybindingSpec("f12 h".into()),
        ));
    settings.tui.keymap.editor.move_line_end = Some(codex_config::types::KeybindingsSpec::One(
        codex_config::types::KeybindingSpec("f12 e".into()),
    ));
    pump.apply_settings(&settings, config.cwd.as_path());
    tokio::time::pause();
    pump.handle_event(&mut tui, TuiEvent::Key(KeyCode::F(12).into()))
        .expect("begin startup chord");
    tokio::time::advance(crate::keymap::CHORD_REVEAL_DELAY).await;
    pump.handle_event(&mut tui, TuiEvent::Draw)
        .expect("show startup-safe actions");
    let mut panel = Buffer::empty(tui.shortcut_hud_area.expect("startup shortcut guide"));
    for pos in panel.area.positions() {
        panel[pos] = tui.terminal.previous_buffer()[pos].clone();
    }
    let text = panel
        .content()
        .chunks(usize::from(panel.area.width))
        .map(|row| {
            row.iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("startup_draft_safe_chord_guide", text);
    pump.handle_event(&mut tui, TuiEvent::Key(KeyCode::Char('e').into()))
        .expect("complete startup editor chord");
    assert_eq!(pump.bottom_pane.composer_cursor(), "draftx".len());
    tokio::time::resume();
    pump.handle_event(&mut tui, TuiEvent::Key(KeyEvent::from(KeyCode::Enter)))
        .expect("confirm draft");
    pump.apply_settings(&settings, config.cwd.as_path());
    assert!(pump.submission_pending);
    settings.tui.keymap.composer.submit =
        Some(codex_config::types::KeybindingsSpec::Many(Vec::new()));
    pump.apply_settings(&settings, config.cwd.as_path());
    assert!(!pump.submission_pending);
    assert_eq!(pump.bottom_pane.composer_text(), "draftx");
}

#[tokio::test]
async fn startup_draft_waits_for_onboarding_before_accepting_input() {
    let mut composer_pump = startup_test_pump(std::iter::empty());
    let mut composer_tui =
        crate::tui::test_support::make_test_tui().expect("create composer test terminal");
    composer_pump
        .redraw_if_visible(&mut composer_tui)
        .expect("draw the composer when no protected screen is expected");
    assert!(!composer_tui.terminal.viewport_area.is_empty());
    drop(composer_tui);

    let mut pump = startup_test_pump(
        [
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            TuiEvent::Paste("not a draft".to_string()),
            TuiEvent::Draw,
        ]
        .into_iter(),
    );
    let codex_home = tempfile::tempdir().expect("create an existing custom Codex home");
    std::fs::write(codex_home.path().join("history.jsonl"), "")
        .expect("create existing startup history");
    let system_config_path = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(
        codex_home.path().join("system.toml"),
    )
    .expect("resolve missing system configuration");
    pump.initial_screen = if crate::startup_preflight::should_delay_startup_composer_for_first_login(
        codex_home.path(),
        Ok(system_config_path),
        || Ok(false),
        |name| (name == "CODEX_HOME").then(|| codex_home.path().as_os_str().to_os_string()),
    ) {
        StartupDraftInitialScreen::Onboarding
    } else {
        StartupDraftInitialScreen::Composer
    };
    let mut tui = crate::tui::test_support::make_test_tui().expect("create test terminal");
    pump.redraw_if_visible(&mut tui)
        .expect("keep the composer hidden until onboarding finishes");

    pump.flush_pending_events(&mut tui)
        .await
        .expect("ignore input before onboarding owns the screen");
    assert!(pump.bottom_pane.composer_is_empty());
    assert!(tui.terminal.viewport_area.is_empty());
    let hidden_area = tui.terminal.viewport_area;
    let mut frames = format!(
        "before onboarding: hidden ({}x{} viewport)",
        hidden_area.width, hidden_area.height
    );

    pump.show(&mut tui)
        .expect("show the composer after onboarding finishes");
    assert!(!tui.terminal.viewport_area.is_empty());
    let area = tui.terminal.viewport_area;
    let renderable = startup_draft_renderable(&pump.header, &pump.bottom_pane, pump.session_action);
    let mut buffer = Buffer::empty(area);
    renderable.render(area, &mut buffer);
    let visible_frame = (area.top()..area.bottom())
        .map(|row| {
            (area.left()..area.right())
                .map(|column| buffer[(column, row)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
        .replace(crate::version::CODEX_CLI_VERSION, "<VERSION>");
    drop(renderable);
    frames.push_str(&format!("\n---\nafter onboarding:\n{visible_frame}"));
    insta::assert_snapshot!("startup_draft_onboarding_transition", frames);

    pump.handle_event(
        &mut tui,
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
    )
    .expect("edit the composer after onboarding finishes");
    pump.bottom_pane.flush_composer_paste_burst();
    assert_eq!(pump.bottom_pane.composer_text(), "y");
}

#[tokio::test]
async fn startup_draft_allows_cancellation_before_onboarding_appears() {
    for character in ['c', 'd'] {
        let mut pump = startup_test_pump(std::iter::once(TuiEvent::Key(KeyEvent::new(
            KeyCode::Char(character),
            KeyModifiers::CONTROL,
        ))));
        pump.initial_screen = StartupDraftInitialScreen::Onboarding;
        let mut tui = crate::tui::test_support::make_test_tui().expect("create test terminal");

        let error = pump
            .flush_pending_events(&mut tui)
            .await
            .expect_err("cancel startup before onboarding appears");
        assert!(super::StartupCancelled::matches(&error));
    }
}

#[tokio::test]
async fn startup_draft_waits_for_session_picker_before_accepting_input() {
    let mut pump = startup_test_pump(
        [
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            TuiEvent::Paste("not a draft".to_string()),
            TuiEvent::Draw,
        ]
        .into_iter(),
    );
    pump.initial_screen = StartupDraftInitialScreen::SessionPicker;
    let mut tui = crate::tui::test_support::make_test_tui().expect("create test terminal");

    pump.flush_pending_events(&mut tui)
        .await
        .expect("ignore input before the session picker owns the screen");
    assert!(pump.bottom_pane.composer_is_empty());
    assert!(tui.terminal.viewport_area.is_empty());

    pump.show(&mut tui)
        .expect("show the composer after a session is selected");
    assert!(!tui.terminal.viewport_area.is_empty());
    pump.handle_event(
        &mut tui,
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
    )
    .expect("edit the composer after the session picker exits");
    pump.bottom_pane.flush_composer_paste_burst();
    assert_eq!(pump.bottom_pane.composer_text(), "y");

    let ctrl_c = TuiEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    pump.handle_event(&mut tui, ctrl_c.clone())
        .expect("clear the visible startup draft before cancelling");
    assert!(pump.bottom_pane.composer_is_empty());
    let error = pump
        .handle_event(&mut tui, ctrl_c)
        .expect_err("cancel the visible startup composer");
    assert!(super::StartupCancelled::matches(&error));
}

#[tokio::test]
async fn startup_draft_allows_cancellation_before_session_picker_appears() {
    let mut pump = startup_test_pump(std::iter::once(TuiEvent::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    ))));
    pump.initial_screen = StartupDraftInitialScreen::SessionPicker;
    let mut tui = crate::tui::test_support::make_test_tui().expect("create test terminal");

    let error = pump
        .flush_pending_events(&mut tui)
        .await
        .expect_err("cancel startup before the session picker appears");
    assert!(super::StartupCancelled::matches(&error));
}

#[tokio::test]
async fn startup_draft_flushes_large_event_backlogs_without_submitting_or_retaining_app_events() {
    let events = (0..=1024).map(|_| TuiEvent::Draw).chain([
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)),
        TuiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiEvent::Paste("\u{1b}[31m last\r\nline ".to_string()),
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE)),
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE)),
        TuiEvent::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
    ]);
    let mut pump = startup_test_pump(events);
    pump.bottom_pane.insert_str("trusted");
    let mut tui = crate::tui::test_support::make_test_tui().expect("create test terminal");
    pump.flush_pending_events(&mut tui)
        .await
        .expect("flush safe startup input");

    assert!(pump.app_event_rx.try_recv().is_err());
    let draft = pump.into_draft();
    assert_eq!(draft.text, "trusted! last\nline @s");
    assert_eq!(draft.cursor, draft.text.len() - 1);
    assert!(draft.local_images.is_empty());
}

#[tokio::test]
async fn startup_draft_preserves_large_pastes_without_attaching_images() {
    let pasted = "x".repeat(/*n*/ 1_100);
    let mut pump = startup_test_pump(std::iter::once(TuiEvent::Paste(pasted.clone())));
    let mut tui = crate::tui::test_support::make_test_tui().expect("create test terminal");
    pump.flush_pending_events(&mut tui)
        .await
        .expect("preserve large startup paste");

    let draft = pump.into_draft();
    assert_eq!(draft.pending_pastes, vec![(draft.text.clone(), pasted)]);
    assert_eq!(draft.cursor, draft.text.len());
    assert!(draft.local_images.is_empty());
}
