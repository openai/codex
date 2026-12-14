#![cfg(test)]

use super::tests::connect_fixture_dot;
use super::tests::install_fixture_dot;
use super::tests::locate;
use super::*;
use crate::app::owned_transcript::tests::buffer_text;
use crate::app::test_support::make_test_app;
use crate::dot::MessageAction;
use crate::dot::live::Batch;
use crate::dot::live::Update;
use pretty_assertions::assert_eq;
use serde_json::json;

async fn fixture(owned: bool) -> Result<(Box<App>, AppServerSession, tui::Tui)> {
    let mut app = make_test_app().await;
    let (server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui_with_size(ratatui::layout::Size::new(
        /*width*/ 80, /*height*/ 18,
    ))?;
    tui.set_owned_screen(owned)?;
    app.enhanced_keys_supported = false;
    install_fixture_dot(&mut app, &mut tui, client);
    let room = app.threads.dots.room.as_mut().unwrap();
    for minute in 0..10 {
        room.append_new_messages([serde_json::from_value(json!({
            "id": minute.to_string(), "role": "user", "account_user_id": "dot-member",
            "created_at": format!("2026-10-24T00:0{minute}:00Z"),
            "reply_root_message_id": (minute > 0).then_some("0"),
            "content": { "text": format!("Question {minute}?") }
        }))?]);
    }
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    Ok((app, server, tui))
}

fn changed(room: Uuid, id: &str) -> Event {
    Event::Live(
        room,
        Batch {
            updates: vec![Update::Changed(id.to_owned())],
            offsets: Default::default(),
        },
    )
}

fn filtered(history: Uuid, item: &serde_json::Value) -> Event {
    Event::Replies(
        history,
        Ok(serde_json::from_value(json!({"items": [item]})).unwrap()),
    )
}

#[tokio::test]
async fn conversation_only_returns_from_dot_navigation_without_typing_a_held_key() -> Result<()> {
    let (mut app, mut server, mut tui) = fixture(/*owned*/ true).await?;
    app.enhanced_keys_supported = true;
    app.local_settings.tui.keymap =
        toml::from_str("[global]\nhide_all_sidebars = ['leader o', 'leader ctrl-/', 'leader +']")?;
    crate::app::test_support::enable_side_retention(&mut app)?;
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
    let ctrl = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
    let plus = KeyEvent::from(KeyCode::Char('+'));
    app.open_agents_overview(&server);
    app.focus_workspace_composer(&mut tui);
    for stroke in [ctrl('x'), plus, plus] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(stroke))).await?;
    }
    assert!(!app.agents_overview.workspace.is_open());
    assert!(
        !app.chat_widget
            .active_view_is(crate::dot::reactions::PICKER_ID)
    );

    app.chat_widget.insert_str("draft");
    // Ctrl+7 is a terminal alias for Ctrl+/. With no panes, the Dot switch wins.
    for (suffix, pane_open) in [
        (KeyCode::Char('o').into(), true),
        (ctrl('7'), true),
        (ctrl('/'), false),
    ] {
        if pane_open {
            app.open_agents_overview(&server);
            app.focus_workspace_composer(&mut tui);
        }
        let view = app.thread_views.current_mut();
        view.transcript_view
            .focus_dot_entry(&view.transcript_cells, /*index*/ 0);
        assert!(app.transcript_view.has_dot_focus());
        for stroke in [ctrl('x'), suffix] {
            Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(stroke))).await?;
        }
        assert!(!app.key_chord_matcher.is_pending());
        if !pane_open {
            assert!(app.workspace_center_owns_input());
            continue;
        }
        let repeat = KeyEvent {
            kind: KeyEventKind::Repeat,
            ..suffix
        };
        for stroke in [repeat, suffix] {
            Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(stroke))).await?;
        }
        assert!(!app.agents_overview.workspace.is_open());
        assert!(!app.transcript_view.has_dot_focus());
        app.chat_widget.flush_pending_composer_input();
        assert_eq!(app.chat_widget.composer_text_with_pending(), "draft");
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_draw_during_an_edit_keeps_copy_and_reply_on_the_focused_message() -> Result<()> {
    use crate::clipboard_copy::worker::PasteSource;

    let (mut app, mut server, mut tui) = fixture(/*owned*/ true).await?;
    app.dot_message_action(&mut tui, MessageAction::Exchange("9".into()));
    let room = app.threads.dots.room.as_ref().unwrap();
    let (generation, history) = (room.generation, room.reply_histories[0].generation);
    let mut target = json!({
        "id":"target", "role":"user", "account_user_id":"dot-member", "reply_root_message_id":"0",
        "created_at":"2026-10-24T00:10:00Z", "content":{"text":"Before edit"}
    });
    let key = |c| TuiEvent::Key(KeyCode::Char(c).into());
    app.handle_dot(&mut tui, &mut server, filtered(history, &target))
        .await?;
    for event in [TuiEvent::Draw, key('j'), TuiEvent::Draw] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    app.handle_dot(&mut tui, &mut server, changed(generation, "target"))
        .await?;
    for event in [
        TuiEvent::Draw,
        key('c'),
        key(':'),
        TuiEvent::Paste("rocket".into()),
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    assert_eq!(
        tui.clipboard.copied_text(PasteSource::Clipboard),
        "Before edit"
    );
    target["content"]["text"] = json!("After edit");
    app.handle_dot(&mut tui, &mut server, filtered(history, &target))
        .await?;
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
    let screen = buffer_text(tui.terminal.previous_buffer());
    assert!(
        screen.contains("After edit") && screen.contains("🚀") && !screen.contains("Before edit"),
        "{screen}"
    );
    for event in [
        TuiEvent::Key(KeyCode::Esc.into()),
        TuiEvent::Draw,
        key('c'),
        key('r'),
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    let addressed = &app.chat_widget.dot_reply.as_ref().unwrap().message_id;
    assert_eq!(
        (
            tui.clipboard.copied_text(PasteSource::Clipboard),
            addressed.as_str()
        ),
        ("After edit", "target")
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn nested_quote_refreshes_when_only_its_child_is_loaded() -> Result<()> {
    let (mut app, mut server, mut tui) = fixture(/*owned*/ true).await?;
    app.threads.dots.room.as_mut().unwrap().messages.truncate(1);
    app.dot_message_action(&mut tui, MessageAction::Exchange("0".into()));
    let room = app.threads.dots.room.as_ref().unwrap();
    let (generation, history) = (room.generation, room.reply_histories[0].generation);
    let child = json!({
        "id":"child", "role":"user", "account_user_id":"dot-member", "reply_root_message_id":"0",
        "created_at":"2026-10-24T00:02:00Z", "content":{"text":"Child"},
        "reply_to":{"message_id":"parent","message":{"content":{"text":"Before edit"}}}
    });
    app.handle_dot(&mut tui, &mut server, filtered(history, &child))
        .await?;
    let mut deleted = child.clone();
    deleted["reply_to"]["message"]["deleted_at"] = json!("2026-10-24T00:03:00Z");
    let mut quotes = Vec::new();
    for event in [
        changed(generation, "parent"),
        changed(generation, "parent"),
        filtered(history, &child),
        filtered(history, &deleted),
    ] {
        app.handle_dot(&mut tui, &mut server, event).await?;
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
        let screen = buffer_text(tui.terminal.previous_buffer());
        let quote = screen
            .lines()
            .find_map(|line| line.split_once("In reply to"))
            .unwrap()
            .1;
        quotes.push(quote.trim().to_string());
    }
    // Room pagination may return the old parent after its child's quote confirmed deletion.
    app.merge_dot_messages(&mut tui, generation, vec![serde_json::from_value(json!({
        "id":"parent", "role":"user", "account_user_id":"dot-member", "reply_root_message_id":"0",
        "created_at":"2026-10-24T00:01:00Z", "updated_at":"2026-10-24T00:01:00Z",
        "content":{"text":"Before edit"}
    }))?]);
    app.update_exchange();
    app.dot_message_action(&mut tui, MessageAction::Reply("parent".into()));
    assert!(app.chat_widget.dot_reply.is_none());
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
    let screen = buffer_text(tui.terminal.previous_buffer());
    assert!(!screen.contains("Before edit"), "{screen}");
    assert!(screen.contains("Original message deleted"), "{screen}");
    insta::assert_snapshot!(quotes.join("\n"), @r"
    · Original message unavailable
    · Original message unavailable
    · Original message unavailable
    · Original message deleted
    ");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn uninterrupted_dot_replies_keep_the_exchange_accessible() -> Result<()> {
    use crate::app::owned_transcript::tests::mouse;
    use crossterm::event::MouseButton::Left;
    use crossterm::event::MouseEventKind::Down;
    use crossterm::event::MouseEventKind::Up;

    let mut app = make_test_app().await;
    let (mut server, client) = connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    install_fixture_dot(&mut app, &mut tui, client);
    let generation = app.threads.dots.room.as_ref().unwrap().generation;
    let message = |id: u8, author: &str, text: &str, parent: Option<&str>| -> Message {
        serde_json::from_value(json!({
            "id": id.to_string(), "role": "user", "account_user_id": author,
            "created_at": format!("2026-10-24T00:0{id}:00Z"), "content": {"text":text},
            "reply_to": parent.map(|id| json!({"message_id":id})),
        }))
        .unwrap()
    };
    // An unsupported widget must not interrupt the visible reply chain or steal its receipt.
    let mut widget = message(1, "viewer", "", None);
    widget.id = "widget".into();
    widget.created_at += chrono::Duration::seconds(20);
    widget.content = serde_json::from_value(json!({"attachments": [{"type":"widget"}]}))?;
    app.merge_dot_messages(
        &mut tui,
        generation,
        vec![
            message(0, "dot-member", "Run the tests?", None),
            message(1, "viewer", "Yes, please.", Some("0")),
            widget,
            message(2, "dot-member", "They passed.", Some("1")),
        ],
    );
    let transcript = |app: &App| {
        app.transcript_cells
            .iter()
            .flat_map(|cell| cell.display_lines(/*width*/ 80))
            .map(|line| {
                line.to_string()
                    .split_once('│')
                    .unwrap()
                    .1
                    .trim()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut frames = vec![transcript(&app)];
    let room = app.threads.dots.room.as_ref().unwrap();
    assert!(room.find_message("widget").is_some());
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
    let (x, y) = locate(
        &buffer_text(tui.terminal.previous_buffer()),
        "dot │ Run the tests?",
    );
    for events in [
        vec![mouse(Down(Left), x, y), mouse(Up(Left), x, y)],
        vec![
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)),
            TuiEvent::Key(KeyCode::Char('[').into()),
            TuiEvent::Key(KeyCode::Home.into()),
            TuiEvent::Key(KeyCode::Enter.into()),
        ],
    ] {
        for event in events {
            Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
        }
        assert!(
            matches!(&app.overlay, Some(Overlay::Transcript(reader)) if reader.is_dot_exchange())
        );
        app.close_dot_exchange(&mut tui);
    }
    // A pending upload belongs to the run, but only confirmed rows count.
    let mut upload = message(0, "viewer", "Uploading", Some("0"));
    upload.id = "local:upload".into();
    upload.created_at += chrono::Duration::seconds(30);
    let room = app.threads.dots.room.as_mut().unwrap();
    room.pending_sends.push(Arc::new(upload).into());
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    frames.push(transcript(&app));
    app.threads
        .dots
        .room
        .as_mut()
        .unwrap()
        .pending_sends
        .clear();
    app.merge_dot_messages(
        &mut tui,
        generation,
        vec![
            message(3, "viewer", "What changed?", None),
            message(4, "dot-member", "Also passed on Windows.", Some("1")),
        ],
    );
    let mut pending = message(5, "viewer", "Thanks!", Some("4"));
    pending.id = "local:pending".into();
    let room = app.threads.dots.room.as_mut().unwrap();
    room.pending_sends.push(Arc::new(pending).into());
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    let last = app.transcript_cells.last().unwrap();
    assert!(
        last.display_hyperlink_lines(/*width*/ 80)
            .iter()
            .all(|row| row.hyperlinks.is_empty())
    );
    frames.push(transcript(&app));
    // A notification can land during a periodic read that subsequently fails.
    Box::pin(app.handle_dot(&mut tui, &mut server, Event::Retry(generation))).await?;
    app.dot_live_batch(
        &mut tui,
        generation,
        Batch {
            updates: vec![Update::Added(None)],
            offsets: Default::default(),
        },
    );
    app.finish_dot_snapshot(&mut tui, generation, Err(anyhow::anyhow!("offline")));
    frames.push(transcript(&app));

    // A recent snapshot cannot verify a reply on an older page after a gap.
    let room = app.threads.dots.room.as_mut().unwrap();
    room.sync.restart();
    app.dot_live_batch(
        &mut tui,
        generation,
        Batch {
            updates: vec![Update::Subscribed { gap: true }],
            offsets: Default::default(),
        },
    );
    let room = app.threads.dots.room.as_mut().unwrap();
    room.start_read(&app.app_event_tx);
    let recent = message(4, "dot-member", "Also passed on Windows.", Some("1"));
    let snapshot = Snapshot {
        viewer: "viewer".into(),
        dot_member: "dot-member".into(),
        viewer_read: None,
        receipt: None,
        page: crate::dot::transport::Page {
            items: vec![recent],
            prev_cursor: Some("older".into()),
            next_cursor: None,
        },
    };
    app.finish_dot_snapshot(&mut tui, generation, Ok(snapshot));
    assert_eq!(transcript(&app), *frames.last().unwrap());
    let room = app.threads.dots.room.as_mut().unwrap();
    room.start_read(&app.app_event_tx);
    let reading_older = room.sync.reply_counts_known();
    app.dot_page_updated(&mut tui, generation, Err(anyhow::anyhow!("offline")));
    let room = app.threads.dots.room.as_ref().unwrap();
    assert_eq!(
        (reading_older, room.sync.reply_counts_known()),
        (false, false)
    );
    insta::assert_snapshot!(frames.join("\n---\n"));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn hidden_dot_rows_stay_out_of_replies_and_read_targets() -> Result<()> {
    let (mut app, server, mut tui) = fixture(/*owned*/ true).await?;
    let room = app.threads.dots.room.as_mut().unwrap();
    room.messages.truncate(6);
    for i in [0, 3] {
        Arc::make_mut(&mut room.messages[i]).content = serde_json::from_value(json!({
            "text":" \u{1b}[31m\n", "attachments":[{"type":"widget"},{"type":"thread","thread_id":"bad"}]
        }))?;
    }
    let child = Arc::make_mut(&mut room.messages[1]);
    child.reply_to = Some(serde_json::from_value(json!({"message_id":"0"}))?);
    child.content = serde_json::from_value(json!({
        "text":"Question 1?", "attachments":[{"type":"future_card"}]
    }))?;
    Arc::make_mut(&mut room.messages[2]).content = serde_json::from_value(json!({
        "attachments":[{"type":"future_card"}]
    }))?;
    Arc::make_mut(&mut room.messages[4]).content = serde_json::from_value(json!({
        "attachments":[{"type":"future_card"},{"type":"file","file":{"name":"notes.md"}}]
    }))?;
    Arc::make_mut(&mut room.messages[5]).content = serde_json::from_value(json!({
        "text":"[ref]: https://example.com"
    }))?;
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    let room = app.threads.dots.room.as_ref().unwrap();
    assert_eq!(room.last_visible_message().unwrap().id, "4");
    assert_eq!(app.transcript_cells.len(), 2);
    for id in ["2", "3", "5"] {
        app.dot_message_action(&mut tui, MessageAction::Reply(id.into()));
        assert!(app.chat_widget.dot_reply.is_none());
    }
    app.dot_message_action(&mut tui, MessageAction::Exchange("1".into()));
    let Some(Overlay::Transcript(reader)) = &app.overlay else {
        panic!("expected Replies");
    };
    let replies = reader
        .dot_cells()
        .iter()
        .flat_map(|cell| cell.display_lines(/*width*/ 40))
        .map(|line| line.to_string().trim().to_owned())
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(replies, @r"
    dot │ Question 1?
    dot │ 📎 notes.md
    ");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn opened_reply_stays_selected_after_scrolling_into_the_panel() -> Result<()> {
    let mut screens = Vec::new();
    for (owned, width, height) in [
        (true, 80, 18),
        (true, 80, 16),
        (true, 46, 9),
        (false, 80, 18),
    ] {
        let (mut app, mut server, _) = fixture(owned).await?;
        let mut tui = crate::tui::test_support::make_test_tui_with_size(
            ratatui::layout::Size::new(width, height),
        )?;
        tui.set_owned_screen(owned)?;
        for event in [
            TuiEvent::Draw,
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)),
            TuiEvent::Key(KeyCode::Char('[').into()),
            TuiEvent::Draw,
            TuiEvent::Key(KeyCode::Char('k').into()),
            TuiEvent::Key(KeyCode::Char('k').into()),
            TuiEvent::Key(KeyCode::Char('k').into()),
            TuiEvent::Key(KeyCode::Enter.into()),
            TuiEvent::Draw,
            TuiEvent::Draw,
        ] {
            Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
        }
        assert!(
            matches!(&app.overlay, Some(Overlay::Transcript(reader)) if reader.is_dot_exchange())
        );
        screens.push(format!(
            "owned={owned}, {width}x{height}\n{}",
            buffer_text(tui.terminal.previous_buffer()).trim_end()
        ));
        let generation = app.threads.dots.room.as_ref().unwrap().generation;
        let followup = serde_json::from_value(json!({
            "id": "10", "role": "user", "account_user_id": "dot-member",
            "created_at": "2026-10-24T00:10:00Z", "reply_root_message_id": "0",
            "content": { "text": "One more question?" }
        }))?;
        app.merge_dot_messages(&mut tui, generation, vec![followup]);
        app.update_exchange();
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
        let mut previous = app
            .threads
            .dots
            .room
            .as_ref()
            .unwrap()
            .find_message("5")
            .unwrap()
            .clone();
        previous.content.text = Some("Longer question. ".repeat(40));
        app.merge_dot_messages(&mut tui, generation, vec![previous]);
        app.update_exchange();
        Box::pin(app.handle_tui_event(
            &mut tui,
            &mut server,
            TuiEvent::Key(KeyCode::Char('r').into()),
        ))
        .await?;
        assert_eq!(app.chat_widget.dot_reply.as_ref().unwrap().message_id, "6");
        for event in [
            TuiEvent::Key(KeyCode::Char('r').into()),
            TuiEvent::Key(KeyCode::Char('j').into()),
            TuiEvent::Key(KeyCode::End.into()),
            TuiEvent::Draw,
        ] {
            Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
        }
        assert!(app.dot_composer_focused());
        assert!(!tui.terminal.hidden_cursor);
        let screen = buffer_text(tui.terminal.previous_buffer());
        assert!(screen.contains("Replies · Esc to navigate"), "{screen}");
        assert!(screen.contains("› rj"), "{screen}");
        server.shutdown().await?;
    }
    let timestamps = regex_lite::Regex::new(r"\b\d{2}:\d{2}\b")?;
    insta::assert_snapshot!(timestamps.replace_all(&screens.join("\n---\n"), "[time]"));
    Ok(())
}

#[tokio::test]
async fn replies_composer_copies_a_dragged_selection_on_explicit_request() -> Result<()> {
    use crate::app::owned_transcript::tests::mouse;
    use crossterm::event::MouseButton::Left;
    use crossterm::event::MouseButton::Right;
    use crossterm::event::MouseEventKind::Down;
    use crossterm::event::MouseEventKind::Drag;
    use crossterm::event::MouseEventKind::Up;

    let draft = "hello world";
    for right_click in [false, true] {
        let (mut app, mut server, mut tui) = fixture(/*owned*/ true).await?;
        app.local_settings.tui.copy_on_select = codex_config::types::CopyOnSelect::Never;
        app.dot_message_action(&mut tui, crate::dot::MessageAction::Exchange("1".into()));
        for event in [
            TuiEvent::Key(KeyCode::Tab.into()),
            TuiEvent::Paste(draft.into()),
            TuiEvent::Draw,
        ] {
            Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
        }
        assert!(app.dot_composer_focused());
        let (x, y) = locate(&buffer_text(tui.terminal.previous_buffer()), draft);
        let copy = if right_click {
            mouse(Down(Right), x + 2, y)
        } else {
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
        };
        for event in [
            mouse(Down(Left), x, y),
            mouse(Drag(Left), x + 5, y),
            mouse(Up(Left), x + 5, y),
            copy,
        ] {
            Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
        }
        let area = ratatui::layout::Rect::new(0, 0, 80, 1);
        let mut feedback = ratatui::buffer::Buffer::empty(area);
        app.transcript_view.render_composer_gap(
            Some(area),
            /*hint*/ None,
            &mut feedback,
            std::time::Instant::now(),
        );
        assert_eq!(buffer_text(&feedback).trim(), "Copying 5 chars…");
        assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn editing_replies_in_a_short_terminal_hides_room_thumbnails() -> Result<()> {
    use crate::dot::MessageAction;
    use crate::dot::transport::Attachment;
    use crate::dot::transport::Preview;

    let (mut app, mut server, mut tui) = fixture(/*owned*/ true).await?;
    tui.probed_kitty_graphics = Some(true);
    let room = app.threads.dots.room.as_mut().unwrap();
    let last = Arc::make_mut(room.messages.last_mut().unwrap());
    last.reply_root_message_id = None;
    last.content.attachments.push(Attachment::File {
        file_id: None,
        file: None,
        preview: Some(Preview::new(
            image::DynamicImage::new_rgb8(80, 64),
            /*name*/ None,
        )),
    });
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    let short = ratatui::layout::Size::new(/*width*/ 80, /*height*/ 9);
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Resize(short))).await?;
    assert_eq!(tui.retained_images.len(), 1);
    app.dot_message_action(&mut tui, MessageAction::Exchange("1".into()));
    app.dot_message_action(&mut tui, MessageAction::Reply("1".into()));
    // Keep both frames short even after the terminal-size debounce expires.
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Resize(short))).await?;
    assert!(app.dot_composer_focused());
    assert!(tui.retained_images.is_empty());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn sixel_geometry_changes_keep_dot_find_in_place_and_the_draft_intact() -> Result<()> {
    use crate::dot::transport::Attachment;
    use crate::dot::transport::Preview;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Modifier;

    let (mut app, server, mut tui) = fixture(/*owned*/ true).await?;
    app.chat_widget.apply_external_edit("unfinished".into());
    let room = app.threads.dots.room.as_mut().unwrap();
    let message = Arc::make_mut(&mut room.messages[3]);
    message.content.attachments.push(Attachment::File {
        file_id: Some("chart".into()),
        file: Some(serde_json::from_value(
            json!({"name":"chart.png","mime_type":"IMAGE/png"}),
        )?),
        preview: Some(Preview::new(
            image::DynamicImage::new_rgb8(80, 64),
            /*name*/ None,
        )),
    });
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    let area = Rect::new(0, 0, 80, 10);
    let thread = app.thread_views.current_mut();
    let view = &mut thread.transcript_view;
    let cells = &thread.transcript_cells;
    view.image_protocol = Some(crate::pets::ImageProtocol::Sixel);
    view.set_dot_test_size(Some((8, 16)));
    view.render(area, &mut Buffer::empty(area), cells);
    view.begin_search();
    view.paste_search("Question 3?");
    while view.advance_search(cells) {}
    view.handle_key(KeyCode::Enter.into(), cells);
    let mut position = None;
    let mut text_rows = None;
    for size in [Some((8, 16)), None, Some((12, 24))] {
        view.set_dot_test_size(size);
        let height = view.dot_content_height(cells, area.width, /*cap*/ 80);
        let mut buf = Buffer::empty(area);
        view.render(area, &mut buf, cells);
        let screen = buffer_text(&buf);
        let hit = locate(&screen, "Question 3?");
        assert_eq!(hit, *position.get_or_insert(hit));
        assert!(buf[hit].modifier.contains(Modifier::REVERSED));
        assert!(screen.contains("chart.png"));
        assert_eq!(
            view.visible_dot_files(),
            if size.is_some() {
                vec!["chart"]
            } else {
                vec![]
            }
        );
        let placements = view.image_placements();
        let other_rows = height - placements.first().map_or(0, |p| p.image.rows);
        assert_eq!(other_rows, *text_rows.get_or_insert(other_rows));
        assert_eq!(placements.len(), usize::from(size.is_some()));
        assert_eq!(
            placements
                .first()
                .map(|p| (p.image.cell_width, p.image.cell_height)),
            size
        );
    }
    assert_eq!(app.chat_widget.composer_text_with_pending(), "unfinished");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn replies_keep_quotes_to_earlier_replies_but_not_the_root() -> Result<()> {
    let (mut app, mut server, mut tui) = fixture(/*owned*/ true).await?;
    let room = app.threads.dots.room.as_mut().unwrap();
    room.messages.truncate(3);
    for message in &mut room.messages[1..] {
        Arc::make_mut(message).reply_to = Some(serde_json::from_value(json!({
            "message_id": "0", "message": {"content": {"text": "Question 0?"}}
        }))?);
    }
    room.append_new_messages([serde_json::from_value(json!({
        "id": "3", "role": "user", "account_user_id": "viewer",
        "created_at": "2026-10-24T00:03:00Z", "reply_root_message_id": "0",
        "reply_to": {"message_id": "1", "message": {"content": {"text": "Question 1?"}}},
        "content": {"text": "Yes"}
    }))?]);
    app.paint_dot_messages(&mut tui, /*history_page*/ false);
    for event in [
        TuiEvent::Draw,
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)),
        TuiEvent::Key(KeyCode::Char('[').into()),
        TuiEvent::Draw,
        TuiEvent::Key(KeyCode::Enter.into()),
        TuiEvent::Draw,
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    let screen = buffer_text(tui.terminal.previous_buffer());
    let panel = screen
        .split_once('─')
        .unwrap()
        .1
        .lines()
        .skip(1)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(panel.contains("In reply to"), "{panel}");
    assert!(panel.contains("Question 1?"), "{panel}");
    assert_eq!(panel.matches("In reply to").count(), 1);
    let (column, row) = locate(&screen, "In reply to");
    assert!(app.dot_action_view().reader_link_at(column, row).is_none());
    let mut panels = vec![panel];
    let generation = app.threads.dots.room.as_ref().unwrap().generation;
    for (author, deleted, expected) in [
        ("dot-member", true, "Original message deleted"),
        ("other", false, "Original message unavailable"),
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
            .await?;
        let mut parent = app
            .threads
            .dots
            .room
            .as_ref()
            .unwrap()
            .find_message("1")
            .unwrap()
            .clone();
        let stale = parent.clone();
        parent.updated_at =
            Some(parent.updated_at.unwrap_or(parent.created_at) + chrono::TimeDelta::seconds(1));
        parent.account_user_id = Some(author.into());
        parent.deleted_at = deleted.then_some(parent.created_at);
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Enter.into())))
            .await?;
        // Exercise both read orders. The later response carries the older version.
        let (reply, room) = if deleted {
            (parent, stale)
        } else {
            (stale, parent)
        };
        let history = app.threads.dots.room.as_ref().unwrap().reply_histories[0].generation;
        let result = Event::Replies(
            history,
            Ok(crate::dot::transport::Page {
                items: vec![reply],
                prev_cursor: None,
                next_cursor: None,
            }),
        );
        if deleted {
            app.handle_dot(&mut tui, &mut server, result).await?;
            app.merge_dot_messages(&mut tui, generation, vec![room]);
            app.update_exchange();
        } else {
            app.merge_dot_messages(&mut tui, generation, vec![room]);
            app.handle_dot(&mut tui, &mut server, result).await?;
        }
        app.dot_message_action(&mut tui, MessageAction::Reply("1".into()));
        assert!(app.chat_widget.dot_reply.is_none());
        if deleted {
            // The child keeps the tombstone independently of its parent's window.
            let room = app.threads.dots.room.as_ref().unwrap();
            let target = room.find_message("3").unwrap().reply_to.as_ref().unwrap();
            assert_eq!(target.preview_text(), "Original message deleted");
        }
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)).await?;
        let screen = buffer_text(tui.terminal.previous_buffer());
        assert!(!screen.contains("Question 1?"), "{screen}");
        let panel = screen
            .split_once('─')
            .unwrap()
            .1
            .lines()
            .skip(1)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(panel.contains(expected), "{panel}");
        assert!(!panel.contains("Question 1?"), "{panel}");
        panels.push(panel);
    }
    let timestamps = regex_lite::Regex::new(r"\b\d{2}:\d{2}\b")?;
    insta::assert_snapshot!(timestamps.replace_all(&panels.join("\n---\n"), "[time]"));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn consecutive_escape_returns_from_inline_replies_and_room_reader() -> Result<()> {
    let (mut app, mut server, mut tui) = fixture(/*owned*/ false).await?;
    for event in [
        TuiEvent::Draw,
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)),
        TuiEvent::Key(KeyCode::Char('[').into()),
        TuiEvent::Draw,
        TuiEvent::Key(KeyCode::Enter.into()),
        TuiEvent::Draw,
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    assert!(matches!(&app.overlay, Some(Overlay::Transcript(reader)) if reader.is_dot_exchange()));
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
        .await?;
    assert!(matches!(&app.overlay, Some(Overlay::Transcript(reader)) if !reader.is_dot_exchange()));
    // Press-only terminals cannot release the first Esc before this second press.
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
        .await?;
    assert!(app.overlay.is_none());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn returning_from_replies_preserves_the_accepted_find_hit() -> Result<()> {
    let (mut app, mut server, mut tui) = fixture(/*owned*/ false).await?;
    for event in [
        TuiEvent::Draw,
        TuiEvent::Key(KeyCode::F(3).into()),
        TuiEvent::Paste("Question".into()),
        TuiEvent::Draw,
        TuiEvent::Key(KeyCode::Enter.into()),
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)),
        TuiEvent::Key(KeyCode::Char('[').into()),
        TuiEvent::Draw,
        TuiEvent::Key(KeyCode::Enter.into()),
        TuiEvent::Draw,
        TuiEvent::Key(KeyCode::Esc.into()),
        TuiEvent::Draw,
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
        TuiEvent::Draw,
        TuiEvent::Key(KeyCode::Char('r').into()),
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    assert_eq!(app.chat_widget.dot_reply.as_ref().unwrap().message_id, "8");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn enter_on_the_original_in_replies_keeps_the_reader_and_hints() -> Result<()> {
    let (mut app, mut server, mut tui) = fixture(/*owned*/ true).await?;
    for event in [
        TuiEvent::Draw,
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)),
        TuiEvent::Key(KeyCode::Char('[').into()),
        TuiEvent::Draw,
        TuiEvent::Key(KeyCode::Enter.into()),
        TuiEvent::Draw,
        TuiEvent::Key(KeyCode::Char('g').into()),
        TuiEvent::Draw,
    ] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    let before = tui.terminal.previous_buffer().clone();
    for event in [TuiEvent::Key(KeyCode::Enter.into()), TuiEvent::Draw] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    assert!(matches!(&app.overlay, Some(Overlay::Transcript(reader)) if reader.is_dot_exchange()));
    assert_eq!(tui.terminal.previous_buffer(), &before);
    server.shutdown().await?;
    Ok(())
}
