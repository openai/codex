#![cfg(test)]
use super::irc::DotMessageCell;
use super::transport::Message;
use super::typing::Heartbeat;
use super::typing::Label;
use super::typing::State;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::chatwidget::ChatWidget;
use crate::history_cell::HistoryCell;
use crate::render::renderable::Renderable;
use pretty_assertions::assert_eq;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use serde_json::json;
use std::time::Duration;

fn incoming_cell(message: Message) -> DotMessageCell {
    DotMessageCell {
        quote: Some(super::irc::QuoteStyle::Link),
        reply_label: None,
        reaction_status: None,
        message: std::sync::Arc::new(message),
        links: Vec::new(),
        viewer: "viewer".into(),
        show_time: false,
        receipt: None,
    }
}

#[tokio::test(start_paused = true)]
async fn typing_pulse_keeps_its_phase_across_heartbeats() {
    let mut app = crate::app::test_support::make_test_app().await;
    let widget = &mut app.chat_widget;
    widget.local_settings.tui.animations = true;
    widget.local_settings.tui.effects.progress = true;
    let generation = uuid::Uuid::new_v4();
    let mut state = State::default();
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let tx = AppEventSender::new(tx);
    let mut update = |widget: &mut ChatWidget, revision, inline| {
        let beat = Heartbeat::from_payload(&json!({
            "source": {"role":"user","account_user_id":"dot"},
            "typing": false,
            "progress": {"request_id":"request","revision":revision,"inline":inline}
        }))
        .unwrap();
        state.receive(beat, generation, &tx);
        widget.set_dot_typing(state.label());
    };
    update(
        widget,
        1,
        json!({"image":{"type":"url","url":"https://example.com/icon.png"}}),
    );

    let render = |widget: &ChatWidget| {
        let width = 76;
        let area = Rect::new(0, 0, width, widget.desired_height(width));
        let mut buffer = Buffer::empty(area);
        widget.render(area, &mut buffer);
        buffer
    };

    let initial = render(widget);
    tokio::time::advance(Duration::from_millis(100)).await;
    let advanced = render(widget);
    assert_ne!(initial, advanced);
    update(widget, 2, json!({"emoji":"unsupported"}));
    assert_eq!(render(widget), advanced);

    update(widget, 3, json!({"emoji":"💭"}));
    assert_ne!(render(widget), advanced);
    update(widget, 4, json!({"image":{"type":"unknown"}}));
    assert_eq!(render(widget), advanced);
    tokio::time::advance(Duration::from_secs(6)).await;
    let AppEvent::Dot(super::Event::TypingExpired(id, until)) = events.recv().await.unwrap() else {
        panic!("expected a typing deadline")
    };
    assert_eq!(id, generation);
    assert!(state.expire(until));
    widget.set_dot_typing(state.label());
    assert!(widget.active_cell_transcript_key().is_none());
    let without_typing = render(widget);

    widget.local_settings.tui.animations = false;
    widget.set_dot_typing(Some(&Label::default()));
    let reduced_motion = render(widget);
    assert_eq!(reduced_motion.area.height, without_typing.area.height + 1);
    let dots = reduced_motion
        .content
        .windows(5)
        .find(|cells| {
            cells
                .iter()
                .map(ratatui::buffer::Cell::symbol)
                .eq(["●", " ", "●", " ", "●"])
        })
        .expect("typing pulse in the composer");
    assert!(
        dots.iter()
            .step_by(2)
            .all(|cell| cell.modifier.contains(Modifier::DIM))
    );
    tokio::time::advance(Duration::from_millis(100)).await;
    assert_eq!(render(widget), reduced_motion);
}

#[test]
fn messages_focus_rail_and_scoped_selection() {
    use crate::transcript_view::TranscriptView;
    use crate::transcript_view::ViewAction;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use std::sync::Arc;

    let msg = serde_json::from_value(json!({
        "id": "reply",
        "account_user_id": "viewer",
        "role": "user",
        "created_at": "2026-10-26T16:00:00Z",
        "content": { "text": "Ready 🫡 for review\nSecond line\nThird line" },
        "reactions": { "dot": "🫡" },
    }))
    .unwrap();
    let cells: Vec<Arc<dyn HistoryCell>> = vec![Arc::new(incoming_cell(msg))];
    let area = Rect::new(0, 0, 40, 8);
    let mut buf = Buffer::empty(area);
    let mut view = TranscriptView::default();
    view.render(area, &mut buf, &cells);
    assert!(view.begin_select_mode(&cells));
    view.render(area, &mut buf, &cells);
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let screen = (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("dot_irc_message_focus", screen.trim_end());
    let nick = buf
        .content
        .iter()
        .find(|cell| cell.symbol() == "y")
        .unwrap();
    assert_eq!(nick.fg, crate::style::accent_color());
    assert!(nick.modifier.contains(ratatui::style::Modifier::REVERSED));
    let clipped = Rect::new(0, 0, 40, 2);
    let mut clipped_buf = Buffer::empty(clipped);
    view.render(clipped, &mut clipped_buf, &cells);
    view.scroll(&cells, /*rows*/ 10);
    view.render(clipped, &mut clipped_buf, &cells);
    assert_eq!(clipped_buf[(4, 0)].symbol(), "›");
    assert!(
        !clipped_buf[(4, 0)]
            .modifier
            .contains(ratatui::style::Modifier::DIM)
    );
    view.render(area, &mut buf, &cells);
    assert!(
        matches!(view.handle_key(key(KeyCode::Char('c')), &cells), Some(ViewAction::Copy(text)) if text == "Ready 🫡 for review\nSecond line\nThird line")
    );
    view.handle_key(key(KeyCode::Char('s')), &cells);
    view.handle_key(key(KeyCode::Char('v')), &cells);
    view.handle_key(key(KeyCode::Right), &cells);
    assert!(
        matches!(view.handle_key(key(KeyCode::Char('c')), &cells), Some(ViewAction::Copy(text)) if text == "Re")
    );
    for width in [68, 44, 16, 40] {
        let resized = Rect::new(0, 0, width, area.height);
        view.render(resized, &mut Buffer::empty(resized), &cells);
        assert!(
            matches!(view.handle_key(key(KeyCode::Char('c')), &cells), Some(ViewAction::Copy(text)) if text == "Re")
        );
    }
}

#[test]
fn message_navigation_can_return_to_the_first_row_and_exit_after_removal() {
    use crate::transcript_view::TranscriptView;
    use crate::transcript_view::ViewAction;
    use crossterm::event::KeyCode;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use std::sync::Arc;

    let first = format!("Start here {}", "wrap this line ".repeat(14));
    let cells: Vec<Arc<dyn HistoryCell>> = [first.as_str(), "Latest note"]
        .into_iter()
        .map(|text| {
            let message = serde_json::from_value(json!({
                "id": text, "role": "user", "created_at": "2026-10-26T16:00:00Z",
                "content": {"text": text}
            }))
            .unwrap();
            Arc::new(incoming_cell(message)) as Arc<dyn HistoryCell>
        })
        .collect();
    let area = Rect::new(0, 0, 28, 5);
    let mut view = TranscriptView::default();
    view.render(area, &mut Buffer::empty(area), &cells);
    assert!(view.begin_select_mode(&cells));
    view.handle_key(KeyCode::Home.into(), &cells);

    let mut buf = Buffer::empty(area);
    view.render(area, &mut buf, &cells);
    let row = buf.content[..usize::from(area.width)]
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect::<String>();
    assert!(row.contains("Start here"), "{row:?}");

    assert!(matches!(
        view.handle_key(KeyCode::Esc.into(), &cells[1..]),
        Some(ViewAction::ExitSelectMode)
    ));
    assert!(!view.has_dot_focus());
}

#[test]
fn moving_down_reveals_the_message_at_the_bottom_edge() {
    use crate::transcript_view::TranscriptView;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use std::sync::Arc;

    let cells: Vec<Arc<dyn HistoryCell>> = ["First", "Second", "Third", "Fourth\n\nLast line."]
        .into_iter()
        .map(|text| {
            let message = serde_json::from_value(json!({
                "id": text, "role": "user", "created_at": "2026-10-26T16:00:00Z",
                "content": {"text": text}
            }))
            .unwrap();
            Arc::new(incoming_cell(message)) as Arc<dyn HistoryCell>
        })
        .collect();
    let area = Rect::new(0, 0, 28, 6);
    let mut buf = Buffer::empty(area);
    let mut view = TranscriptView::default();
    view.jump_to_entry(&cells, /*index*/ 0);
    view.render(area, &mut buf, &cells);
    assert!(view.begin_select_mode(&cells));
    for key in [KeyCode::Home, KeyCode::Down, KeyCode::Char('j')] {
        view.handle_key(KeyEvent::from(key), &cells);
        view.render(area, &mut buf, &cells);
    }
    // Re-enter from an earlier visible message. The viewport ends with the spacer before Fourth.
    view.handle_key(KeyCode::Up.into(), &cells);
    view.render(area, &mut buf, &cells);
    view.handle_key(KeyCode::Esc.into(), &cells);
    view.render(area, &mut buf, &cells);
    assert!(view.begin_select_mode(&cells));
    view.render(area, &mut buf, &cells);
    let rows = buf
        .content
        .chunks(usize::from(area.width))
        .map(|row| {
            row.iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>();
    insta::assert_snapshot!("dot_move_down_at_viewport_edge", rows.join("\n"));

    view.handle_key(KeyEvent::from(KeyCode::Down), &cells);
    view.render(area, &mut buf, &cells);
    assert!(view.dot_tail_is_visible(&cells));
    view.scroll(&cells, /*rows*/ -1);
    view.render(area, &mut buf, &cells);
    assert!(!view.dot_tail_is_visible(&cells));
    view.handle_key(KeyEvent::from(KeyCode::Char('j')), &cells);
    view.render(area, &mut buf, &cells);
    assert!(view.has_dot_focus() && view.dot_tail_is_visible(&cells));

    // Resizing keeps the final message anchored to the bottom.
    let larger = Rect::new(0, 0, 40, 7);
    view.render(larger, &mut Buffer::empty(larger), &cells);
    assert_eq!(view.remaining_area().height, 0);
    assert!(view.has_dot_focus() && !view.is_following());
    view.handle_key(KeyCode::Esc.into(), &cells);
    assert!(!view.has_dot_focus());
}

#[test]
fn reaction_picker_previews_the_target_and_confirms_pasted_emoji() {
    use crate::bottom_pane::BottomPaneView;
    use crate::bottom_pane::CenteredView;
    use crate::bottom_pane::ListSelectionView;
    use crossterm::event::KeyCode;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let msg = serde_json::from_value(json!({
        "id":"confirmed", "role":"user", "created_at":"2026-10-26T16:00:00Z",
        "content":{"text":"Ready for review?"}, "reactions":{"viewer":"❤️","dot":"🫡"}
    }))
    .unwrap();
    let generation = uuid::Uuid::new_v4();
    let keys = crate::keymap::RuntimeKeymap::from_config(&Default::default()).unwrap();
    let open = || {
        ListSelectionView::new(
            crate::dot::reactions::picker(
                generation, &msg, "viewer", /*unconfirmed*/ false, &keys,
                /*vim_enabled*/ true, /*from_composer*/ false,
            )
            .0,
            AppEventSender::new(tx.clone()),
            keys.list.clone(),
        )
    };
    let mut picker = open();
    let area = Rect::new(0, 0, 42, 20);
    let mut buf = Buffer::empty(area);
    CenteredView(&picker).render(area, &mut buf);
    assert!(CenteredView(&picker).cursor_pos(area).is_some());
    let screen = buf
        .content
        .chunks(usize::from(area.width))
        .map(|row| {
            row.iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("dot_reaction_picker", screen.trim_end());
    assert!(picker.handle_paste("👩🏽‍💻".into()));
    assert!(rx.try_recv().is_err());
    picker.handle_key_event(KeyCode::Enter.into());
    assert!(
        matches!(rx.try_recv(), Ok(AppEvent::Dot(crate::dot::Event::React(key,id,Some(emoji)))) if (key,id.as_str(),emoji.as_str()) == (generation,"confirmed","👩🏽‍💻"))
    );
    for (query, expected) in [("rocket", "🚀"), (":thumbsup:", "👍"), (":+1:", "👍")] {
        let mut picker = open();
        for c in query.chars() {
            picker.handle_key_event(KeyCode::Char(c).into());
        }
        picker.handle_key_event(KeyCode::Enter.into());
        assert!(
            matches!(rx.try_recv(), Ok(AppEvent::Dot(crate::dot::Event::React(_, _, Some(e)))) if e == expected),
            "{query}"
        );
    }
}

#[test]
fn irc_pending_reaction_becomes_the_viewers_emoji_in_place() {
    let message = serde_json::from_value(json!({
        "id":"first", "created_at":"2026-10-28T10:00:00Z", "role":"user",
        "account_user_id":"dot", "content": {"text":"Ready for review."},
        "reactions":{"dot":"🫡","viewer":"👀"}
    }))
    .unwrap();
    let mut cell = DotMessageCell {
        reaction_status: Some(super::irc::ReactionStatus::Pending(
            super::irc::ReactionSpinner {
                started: std::time::Instant::now(),
                motion: crate::motion::MotionMode::Reduced,
                frames: crate::tui::FrameRequester::test_dummy(),
            },
        )),
        ..incoming_cell(message)
    };
    let render = |cell: &DotMessageCell| {
        cell.display_lines(/*width*/ 40)
            .into_iter()
            .map(|line| line.to_string().trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let pending = render(&cell);
    cell.reaction_status = Some(super::irc::ReactionStatus::Failed);
    let failed = render(&cell);
    cell.reaction_status = Some(super::irc::ReactionStatus::Unconfirmed);
    let unconfirmed = render(&cell);
    cell.reaction_status = None;
    std::sync::Arc::make_mut(&mut cell.message)
        .reactions
        .as_mut()
        .unwrap()
        .insert("viewer".into(), "👍".into());
    insta::assert_snapshot!(
        "irc_reaction_placeholder",
        format!(
            "{pending}\n\n{failed}\n\n{unconfirmed}\n\n{}",
            render(&cell)
        )
    );
}

#[tokio::test]
async fn restored_dot_reply_shows_draft_thumbnails_above_editable_text() -> color_eyre::Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    let path = app.config.codex_home.join("draft.png").to_path_buf();
    image::RgbImage::new(32, 16).save(&path)?;
    let widget = &mut app.chat_widget;
    widget.dot_room = Some("room".into());
    widget.dot_reply = Some(serde_json::from_value(json!({"message_id": "parent"}))?);
    let mut draft: crate::chatwidget::UserMessage = "[Image #1]".to_owned().into();
    draft
        .local_images
        .push(crate::bottom_pane::LocalImageAttachment {
            placeholder: "[Image #1]".into(),
            path,
        });
    draft
        .text_elements
        .push(codex_protocol::user_input::TextElement::new(
            (0..10).into(),
            Some("[Image #1]".into()),
        ));
    widget.restore_user_message_to_composer(draft);
    let size = ratatui::layout::Size::new(/*width*/ 76, /*height*/ 24);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    tui.set_owned_screen(/*owned*/ true)?;
    tui.probed_kitty_graphics = Some(true);
    let mut redraws = crate::tui::test_support::record_frame_requests(&mut tui);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    app.render_owned_transcript(&mut tui, size)?;
    while tui.retained_images.is_empty() {
        tokio::time::timeout_at(deadline, redraws.recv())
            .await?
            .unwrap();
        app.render_owned_transcript(&mut tui, size)?;
    }
    let [tile] = tui.retained_images.as_slice() else {
        panic!("expected a draft thumbnail")
    };
    let lines: Vec<String> = tui
        .terminal
        .previous_buffer()
        .content
        .chunks(76)
        .map(|row| row.iter().map(ratatui::buffer::Cell::symbol).collect())
        .collect();
    assert!(
        lines[..tile.area.y as usize]
            .iter()
            .any(|line| line.contains("Replying to"))
    );
    assert!(
        lines[tile.area.bottom() as usize..]
            .iter()
            .any(|line| line.contains("[Image #1]"))
    );
    tui.probed_kitty_graphics = Some(false);
    app.render_owned_transcript(&mut tui, size)?;
    assert!(tui.retained_images.is_empty());
    Ok(())
}

#[test]
fn attachment_pixels_clip_independently_without_becoming_message_text() {
    use super::transport::Attachment;
    use std::sync::Arc;

    let mut message: Message = serde_json::from_value(json!({
        "account_user_id":"viewer", "id":"image", "created_at":"2026-10-23T10:00:00Z",
        "role":"user", "content":{"text":"Before and after","attachments":[
            {"type":"file","file":{"name":"before.png"}},
            {"type":"file","file":{"name":"after.png"}}
        ]}
    }))
    .unwrap();
    let labels: Vec<Arc<dyn HistoryCell>> = vec![Arc::new(incoming_cell(message.clone()))];
    let mut upload = message.clone();
    for attachment in &mut message.content.attachments {
        if let Attachment::File { preview, .. } = attachment {
            *preview = Some(super::transport::Preview::new(
                image::DynamicImage::new_rgb8(80, 61),
                /*name*/ None,
            ));
        }
    }
    let uploaded = message.content.clone();
    let cell = DotMessageCell {
        receipt: Some("Delivered".into()),
        ..incoming_cell(message)
    };
    let cells: Vec<Arc<dyn HistoryCell>> = vec![Arc::new(cell)];
    let mut view = crate::transcript_view::TranscriptView::default();
    view.image_protocol = Some(crate::pets::ImageProtocol::Kitty);
    view.set_dot_test_size(Some((8, 16)));
    let area = Rect::new(3, 2, 42, 12);
    let mut buf = Buffer::empty(area);
    view.render(area, &mut buf, &cells);
    let rows = buf
        .content
        .chunks(42)
        .map(|row| {
            row.iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let placements = view.image_placements();
    let pixels = &placements[0].image.pixels;
    assert_eq!(pixels.dimensions(), (80, 64));
    assert_eq!(pixels[(0, 61)][3], 0, "pad the partial terminal cell");
    let rects: Vec<_> = placements.iter().map(|p| p.area).collect();
    insta::assert_snapshot!("inline_dot_attachments", format!("{rows}\n{rects:?}"));
    let short = Rect::new(3, 2, 42, 3);
    view.render(short, &mut Buffer::empty(short), &cells);
    let visible: Vec<_> = view
        .image_placements()
        .iter()
        .map(|p| (p.area, p.first_row))
        .collect();
    assert_eq!(visible, [(Rect::new(9, 2, 10, 2), 2)]);
    view.jump_to_entry(&cells, /*index*/ 0);
    view.scroll(&cells, /*rows*/ 1);
    view.render(short, &mut Buffer::empty(short), &cells);
    let narrow = Rect::new(0, 0, 18, 3);
    let mut reflowed = Buffer::empty(narrow);
    view.render(narrow, &mut reflowed, &cells);
    let label = reflowed
        .content
        .iter()
        .take(36)
        .map(ratatui::buffer::Cell::symbol)
        .collect::<String>();
    assert!(label.contains("before"), "{label}");
    view.render(short, &mut Buffer::empty(short), &cells);
    view.scroll(&cells, /*rows*/ 1);
    view.render(narrow, &mut Buffer::empty(narrow), &cells);
    let images = view.image_placements();
    assert_eq!((images[0].area.y, images[0].first_row), (0, 0));
    // Two wheel events can arrive after the images but before the next draw.
    view.jump_to_entry(&labels, /*index*/ 0);
    view.render(short, &mut Buffer::empty(short), &labels);
    view.replace_range(&labels, 0..1, &cells[0]);
    view.scroll(&cells, /*rows*/ 1);
    view.scroll(&cells, /*rows*/ 1);
    view.render(short, &mut Buffer::empty(short), &cells);
    let visible = view.image_placements();
    assert_eq!((visible[0].area.y, visible[0].first_row), (short.y, 0));
    view.image_protocol = None;
    view.render(area, &mut buf, &cells);
    assert!(view.image_placements().is_empty());

    // Upload completion can change the request ID and add pixels just before
    // confirmation replaces the local message. There is no paint between them.
    let mut queued = upload.clone();
    queued.content.attachments.clear();
    queued.id = "local:queued".into();
    let queued: Arc<dyn HistoryCell> = Arc::new(incoming_cell(queued));
    upload.id = "local:attempt".into();
    upload.request_id = Some("attempt".into());
    let uploading: Vec<Arc<dyn HistoryCell>> = vec![
        Arc::new(DotMessageCell {
            receipt: Some("Uploading…".into()),
            ..incoming_cell(upload.clone())
        }),
        Arc::clone(&queued),
    ];
    let mut reader = crate::pager_overlay::TranscriptOverlay::new(
        uploading.clone(),
        crate::keymap::RuntimeKeymap::defaults().pager.clone(),
    );
    let area = Rect::new(0, 0, 42, 1);
    let mut row = Buffer::empty(area);
    let view = reader.dot_view();
    view.image_protocol = Some(crate::pets::ImageProtocol::Kitty);
    view.render(area, &mut row, &uploading);
    view.jump_to_entry(&uploading, /*index*/ 0);
    view.scroll(&uploading, /*rows*/ 2);
    view.render(area, &mut row, &uploading);
    assert!(
        row.content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>()
            .contains("after.png")
    );
    let before = row.clone();
    upload.content = uploaded;
    upload.request_id = Some("published".into());
    reader.replace_cells(vec![
        Arc::new(incoming_cell(upload.clone())),
        Arc::clone(&queued),
    ]);
    upload.id = "confirmed".into();
    for (i, attachment) in upload.content.attachments.iter_mut().enumerate() {
        if let Attachment::File { file_id, .. } = attachment {
            *file_id = Some(format!("file-{i}"));
        }
    }
    // The confirmed timestamp can place the upload after the queued sibling.
    let confirmed: Vec<Arc<dyn HistoryCell>> = vec![queued, Arc::new(incoming_cell(upload))];
    reader.replace_cells(confirmed.clone());
    reader.dot_view().render(area, &mut row, &confirmed);
    assert_eq!(row, before);
}

#[test]
fn image_only_message_keeps_the_filename_with_its_upload_status() {
    let message = serde_json::from_value(json!({
        "account_user_id":"viewer","id":"local:test", "created_at":"2026-10-23T10:00:00Z","role":"user",
        "content":{"text":"","attachments":[{"type":"file","file":{"name":"example.png"}}]}
    }))
    .unwrap();
    let message_cell = DotMessageCell {
        receipt: Some("Uploading image 1 of 1…".into()),
        ..incoming_cell(message)
    };
    insta::assert_snapshot!(
        "outgoing_dot_image",
        message_cell
            .display_lines(/*width*/ 42)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
    let cells: Vec<std::sync::Arc<dyn HistoryCell>> = vec![std::sync::Arc::new(message_cell)];
    let area = ratatui::layout::Rect::new(0, 0, 42, 6);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    let mut view = crate::transcript_view::TranscriptView::default();
    view.render(area, &mut buffer, &cells);
    assert!(view.begin_select_mode(&cells));
    assert!(matches!(
        view.handle_key(crossterm::event::KeyCode::Char('c').into(), &cells),
        Some(crate::transcript_view::ViewAction::Changed)
    ));
}
