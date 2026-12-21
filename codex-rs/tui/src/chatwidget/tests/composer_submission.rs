use super::*;
use crate::app_event::ConnectorsSnapshot;
use crate::bottom_pane::CommandPrefixHandling;
use crate::bottom_pane::RestrictedInputMode;
use crate::history_cell::ThreadRecapLoadingCell;
use base64::Engine;
use codex_app_server_protocol::ImageReference;
use codex_protocol::models::ManagedFileSystemPermissions;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_protocol::permissions::NetworkSandboxPolicy;
use pretty_assertions::assert_eq;
use std::collections::VecDeque;

#[tokio::test]
async fn cloud_recovery_fills_an_earlier_gap_without_replacing_the_active_copy() {
    use crate::history_cell::UserHistoryCell;
    use codex_app_server_protocol::ThreadItem;

    let (mut chat, mut events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    let reply = |id: &str, text: &str| {
        let item = serde_json::json!({"type":"agentMessage","id":id,"text":text});
        ThreadItem::untimed(serde_json::from_value(item).unwrap())
    };
    let [outside, mut old, mut gap, later, mut active] =
        ["Outside", "Old", "Gap", "Later", "Current"].map(|id| {
            let mut turn = app_server_turn(
                id,
                TurnStatus::Completed,
                /*duration_ms*/ None,
                /*error*/ None,
            );
            turn.items.push(reply(id, id));
            turn
        });
    active.status = TurnStatus::InProgress;
    active
        .items
        .extend([reply("pending", ""), reply("pending-silent", "")]);
    let replay = ReplayKind::ThreadSnapshot;
    let cloud = &crate::AppServerTarget::Cloud;
    chat.replay_backend_thread_turns(vec![old.clone(), later.clone()], replay, cloud);
    chat.thread_id = Some(ThreadId::new());
    let [hydrated, latest, held] = std::array::from_fn(|_| {
        chat.submit_user_message("Repeat".into());
        let id = chat.last_rendered_user_message_client_id.clone().unwrap();
        chat.hold_unconfirmed_user_message(&id);
        id
    });
    chat.replay_thread_turns(vec![active.clone()], replay);
    let anchor = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) if cell.copy_source() == Some("Later") => Some(cell),
            _ => None,
        })
        .unwrap();
    let _ = drain_insert_history(&mut events);
    chat.thread_stream_disconnected = true;
    let prompt = |id: &str, text: &str| ThreadItemPayload::UserMessage {
        id: id.into(),
        client_id: (!matches!(id, "legacy-echo" | "server-only")).then(|| id.into()),
        content: vec![codex_app_server_protocol::UserInput::Text {
            text: text.into(),
            text_elements: Vec::new(),
        }],
    };
    let same = |id: &str| ThreadItem::untimed(prompt(id, "Repeat"));
    old.items
        .insert(0, ThreadItem::untimed(prompt("unseen", "Missed")));
    gap.items.splice(0..0, ["first", "second"].map(same));
    // One ID-less row echoes the held prompt; the next is a distinct remote prompt.
    let ids: [&str; 5] = [&hydrated, &latest, "same", "legacy-echo", "server-only"];
    let mut received = ids.map(same).to_vec();
    received.push(ThreadItem::untimed(prompt("remote", "Remote")));
    let mut paged = reply("paged", "Older page");
    paged.completed_at_ms = Some(1);
    chat.remember_older_cloud_reply(&active.id, &paged, &active.status);
    received.push(paged);
    let mut earlier = reply("seen-start", "Finished earlier");
    earlier.completed_at_ms = Some(1);
    received.push(earlier);
    active.items.splice(0..0, received);
    chat.reconcile_cloud_input(&[hydrated, latest]);
    assert_eq!(chat.queued_user_message_texts(), ["Repeat"]);
    let current = Some("Current");
    let seen = std::collections::HashSet::from([old.id.clone(), "seen-start".into()]);
    let mut page = vec![outside, old, gap, later, active];
    let corrected = crate::chatwidget::CloudReplayCorrections {
        previously_running: Some("Old".into()),
        ..Default::default()
    };
    let live = ThreadItemRenderSource::Live;
    let expected = [
        "< Missed",
        "< Repeat",
        "< Repeat",
        "< Gap",
        "> Repeat",
        "> Repeat",
        "> Remote",
        "> Finished earlier",
    ];
    for expected in [&expected[..], &[]] {
        chat.replay_cloud_recovery(page.clone(), current, &seen, &corrected, current);
        if !expected.is_empty() {
            assert_eq!(chat.queued_user_message_texts(), ["Repeat"]);
            chat.handle_thread_item(prompt(&held, "Wire echo"), "Current".into(), live);
            assert!(chat.queued_user_message_texts().is_empty());
        }
        let positions = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::InsertRecoveredHistoryCell { cell, order }
                    if cell.copy_source().is_some() || cell.as_any().is::<UserHistoryCell>() =>
                {
                    assert_eq!(order.prompts[&held], order.prompts["legacy-echo"]);
                    if cell.copy_source() == Some("Gap") {
                        let cell = cell
                            .as_any()
                            .downcast_ref::<crate::history_cell::AgentMarkdownCell>()
                            .unwrap();
                        assert_eq!(cell.completed_item_id.as_deref(), Some("Gap"));
                    }
                    let before = order.position(cell.as_ref()).unwrap()
                        < order.position(anchor.as_ref()).unwrap();
                    let text = match cell.as_any().downcast_ref::<UserHistoryCell>() {
                        Some(user) => user.message.as_str(),
                        None => cell.copy_source().unwrap(),
                    };
                    let side = if before { "<" } else { ">" };
                    Some(format!("{side} {text}"))
                }
                AppEvent::InsertHistoryCell(cell) if cell.as_any().is::<UserHistoryCell>() => {
                    panic!("recovery inserted an unordered prompt")
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        // Two same-text prompts and their reply go before the existing anchor.
        assert_eq!(positions, expected);
        assert_eq!(chat.last_agent_markdown_text(), Some("Current"));
    }
    // An empty placeholder after the newest reply is not a copy target.
    let items = &mut page.last_mut().unwrap().items;
    let mut newest = reply("newest", "Newest");
    newest.completed_at_ms = Some(1);
    items.insert(items.len() - 2, newest);
    chat.replay_cloud_recovery(page.clone(), current, &seen, &corrected, current);
    assert_eq!(chat.last_agent_markdown_text(), Some("Newest"));

    // The placeholder completing after a second disconnect comes after the inserted reply.
    chat.thread_stream_disconnected = false;
    chat.handle_server_notification(
        ServerNotification::AgentMessageDelta(
            codex_app_server_protocol::AgentMessageDeltaNotification {
                thread_id: chat.thread_id().unwrap().to_string(),
                turn_id: "Current".into(),
                item_id: "pending".into(),
                delta: "Final".into(),
                delta_encoded: None,
            },
        ),
        /*replay_kind*/ None,
    );
    chat.thread_stream_disconnected = true;
    for (id, text) in [
        ("pending", "Final reply"),
        ("pending-silent", "Reply finished offline"),
    ] {
        let entry = page
            .last_mut()
            .unwrap()
            .items
            .iter_mut()
            .find(|item| item.id() == id)
            .unwrap();
        *entry = reply(id, text);
        entry.completed_at_ms = Some(2);
        chat.replay_cloud_recovery(page.clone(), current, &seen, &corrected, current);
        assert_eq!(chat.last_agent_markdown_text(), Some(text));
    }
    chat.handle_key_event(KeyCode::Up.into());
    assert_eq!(chat.bottom_pane.composer_text(), "Remote");

    // The next turn has started without a reply. Copy the last completion in page order.
    let (mut chat, _events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut running = page.last().unwrap().clone();
    running.items = vec![reply("pending", "")];
    chat.replay_backend_thread_turns(vec![running.clone()], replay, cloud);
    assert_eq!(chat.last_agent_markdown_text(), None);
    chat.turn_lifecycle.last_turn_id = Some("Next".into());
    running.status = TurnStatus::Completed;
    running.items = vec![reply("missed", "First"), reply("pending", "Final")];
    for item in &mut running.items {
        item.completed_at_ms = Some(2);
    }
    chat.replay_cloud_recovery(vec![running], current, &seen, &corrected, Some("Next"));
    assert_eq!(chat.last_agent_markdown_text(), Some("Final"));

    // A second turn admitted before its start event pins where to look for the echo.
    for (legacy, received) in [(true, false), (false, false), (true, true)] {
        let (mut chat, mut events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        chat.replay_backend_thread_turns(Vec::new(), replay, cloud);
        chat.submit_user_message("Repeat".into());
        let local = chat.last_rendered_user_message_client_id.clone().unwrap();
        let mut turns = page[..2].to_vec();
        turns[0].items = vec![same("server-only")];
        turns[1].status = TurnStatus::InProgress;
        turns[1].items = vec![
            same(if legacy { "legacy-echo" } else { &local }),
            ThreadItem::untimed(prompt("remote", "Other")),
        ];
        chat.turn_lifecycle.admitted_turn_id = Some(turns[1].id.clone());
        if received {
            chat.handle_thread_item(prompt("legacy-echo", "Repeat"), turns[1].id.clone(), live);
        }
        let _ = drain_insert_history(&mut events);
        chat.replay_cloud_recovery(
            turns,
            Some("Outside"),
            &seen,
            &corrected,
            legacy.then_some("Outside"),
        );
        if legacy && !received {
            assert_eq!(chat.transcript.legacy_prompt_ids[&local], "legacy-echo");
        }
        chat.handle_thread_item(prompt("live", "Repeat"), "Old".into(), live);
        let prompts =
            std::iter::from_fn(|| events.try_recv().ok()).filter_map(|event| match event {
                AppEvent::InsertRecoveredHistoryCell { cell, .. }
                | AppEvent::InsertHistoryCell(cell) => cell
                    .as_any()
                    .downcast_ref::<UserHistoryCell>()
                    .map(|cell| cell.message.clone()),
                _ => None,
            });
        assert!(prompts.eq(["Repeat", "Other", "Repeat"]));
    }
}

#[tokio::test]
async fn cloud_recovery_settles_an_admitted_turn_before_its_stream_start() {
    for (status, interrupted) in [
        (TurnStatus::Completed, false),
        (TurnStatus::InProgress, false),
        (TurnStatus::InProgress, true),
    ] {
        let running = status == TurnStatus::InProgress;
        let (mut chat, _events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
        let id = ThreadId::new();
        chat.thread_id = Some(id);
        chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
        chat.thread_stream_disconnected = true;
        chat.turn_lifecycle.admitted_turn_id = Some("admitted".into());
        let saved = chat.capture_thread_input_state().unwrap();
        assert_eq!(saved.input_turn_id.as_deref(), Some("admitted"));
        chat.update_task_running_state();
        chat.queue_user_message("next prompt".to_owned().into());
        let mut turn = app_server_turn(
            "admitted", status, /*duration_ms*/ None, /*error*/ None,
        );
        turn.items_view = codex_app_server_protocol::TurnItemsView::NotLoaded;
        chat.replay_cloud_recovery(
            vec![turn],
            Some("admitted"),
            &Default::default(),
            &Default::default(),
            /*active_turn*/ None,
        );
        assert!(!chat.maybe_send_next_queued_input());
        chat.thread_stream_disconnected = false;
        if interrupted {
            chat.pending_cloud_status = Some(crate::chatwidget::PendingCloudStatus::CheckingIdle(
                "admitted".into(),
                tokio_util::task::AbortOnDropHandle::new(tokio::spawn(std::future::pending())),
            ));
            chat.apply_external_edit("Queued behind the live turn".into());
            chat.handle_key_event(KeyCode::Tab.into());
            assert_eq!(
                chat.queued_user_message_texts(),
                ["next prompt", "Queued behind the live turn"]
            );
            chat.thread_stream_disconnected = true;
            chat.pending_cloud_status = None;
            let turn = app_server_turn(
                "admitted",
                TurnStatus::Interrupted,
                /*duration_ms*/ None,
                /*error*/ None,
            );
            chat.replay_cloud_recovery(
                vec![turn],
                Some("admitted"),
                &Default::default(),
                &Default::default(),
                Some("admitted"),
            );
            assert_eq!(chat.queued_user_message_texts(), ["next prompt"]);
            insta::assert_snapshot!(chat.composer_text_with_pending(), @"Queued behind the live turn");
            chat.thread_stream_disconnected = false;
        } else if running {
            assert!(!chat.maybe_send_next_queued_input());
            let idle = codex_app_server_protocol::ThreadStatusChangedNotification {
                thread_id: id.to_string(),
                status: codex_app_server_protocol::ThreadStatus::Idle,
            };
            chat.handle_server_notification(
                ServerNotification::ThreadStatusChanged(idle),
                /*replay_kind*/ None,
            );
        }
        assert!(chat.maybe_send_next_queued_input());
        assert!(chat.queued_user_message_texts().is_empty());
    }
}

#[tokio::test]
async fn cloud_connection_keeps_the_editable_draft_until_its_session_arrives() {
    let (mut chat, _events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    let id = ThreadId::new();
    chat.begin_cloud_connection(id, /*thread_name*/ None);
    let alt_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT);
    assert_matches!(chat.handle_key_event(alt_v), KeyEventAction::None);
    chat.handle_paste("abc".into());
    chat.handle_key_event(KeyCode::Enter.into());
    let popup = render_bottom_popup(&chat, /*width*/ 80);
    let hint = popup.lines().find(|line| line.contains("Cloud")).unwrap();
    insta::assert_snapshot!(hint.trim(), @"Connecting to Cloud…");
    chat.fail_cloud_connection();
    chat.handle_key_event(KeyCode::Tab.into());
    chat.handle_thread_session_quiet(super::app_server::configured_thread_session(ThreadId::new()));
    chat.bottom_pane.question_editor();
    chat.pause_unavailable_thread();
    chat.handle_thread_session_quiet(super::app_server::configured_thread_session(id));
    chat.handle_key_event(KeyCode::Enter.into());
    chat.finish_cloud_connection(ThreadId::new());
    assert!(chat.cloud_connection_pending());
    assert!(!chat.bottom_pane.question_editor().delivery_enabled);
    chat.finish_cloud_connection(id);
    assert!(chat.bottom_pane.question_editor().delivery_enabled);
    assert!(!chat.cloud_connection_pending());
    assert_eq!(chat.composer_draft_snapshot().text, "abc");
    assert_no_submit_op(&mut ops);
    chat.handle_key_event(KeyCode::Enter.into());
    next_submit_op(&mut ops);
}

#[tokio::test]
async fn disconnected_tab_keeps_exact_exit_out_of_the_queue() {
    let (mut chat, _events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();
    chat.queue_user_message("already queued".to_string().into());
    chat.pause_for_disconnect();
    assert!(chat.bottom_pane.is_task_running());
    chat.apply_external_edit("/exit".into());
    chat.handle_restricted_key(KeyCode::Tab.into(), RestrictedInputMode::Disconnected);
    assert_eq!(chat.queued_user_message_texts(), ["already queued"]);
    assert_eq!(chat.composer_text_with_pending(), "/exit");
}

#[tokio::test]
async fn reconnect_keeps_a_split_command_unselected_in_the_new_widget() {
    let (mut chat, _events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.apply_external_edit("/exit".into());
    for key in [KeyCode::End, KeyCode::Left, KeyCode::Left, KeyCode::Down] {
        chat.handle_key_event(key.into());
    }
    chat.handle_restricted_key(KeyCode::Null.into(), RestrictedInputMode::Disconnected);
    let mut input = chat.capture_thread_input_state().expect("offline draft");
    input.reconnect_pending = true;

    let (mut restored, _events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    restored.restore_reconnected_input(Some(input), &[]);
    restored.handle_key_event(KeyCode::Enter.into());
    assert_eq!(
        (
            restored.composer_text_with_pending(),
            restored.bottom_pane.composer_cursor()
        ),
        ("/exit".to_owned(), "/ex".len())
    );
}

#[tokio::test]
async fn reconnect_keeps_a_dismissed_command_popup_closed() {
    let (mut chat, _events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.apply_external_edit("/config".into());
    chat.handle_restricted_key(KeyCode::Esc.into(), RestrictedInputMode::Disconnected);
    let mut input = chat.capture_thread_input_state().expect("offline draft");
    input.reconnect_pending = true;

    let (mut restored, _events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    restored.restore_reconnected_input(Some(input), &[]);
    assert!(restored.bottom_pane.no_modal_or_popup_active());
    restored.handle_key_event(KeyCode::Enter.into());
    assert!(restored.has_active_view());
}

#[tokio::test]
async fn reconnect_queues_enter_and_resumes_ordinary_next_turn_submission() {
    let (mut chat, mut events, _operations) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.codex_op_target = CodexOpTarget::AppEvent;
    chat.thread_stream_disconnected = true;
    chat.apply_external_edit("queued prompt".into());
    chat.handle_key_event(KeyCode::Enter.into());
    chat.apply_external_edit("still editing".into());
    assert_eq!(chat.queued_user_message_texts(), ["queued prompt"]);
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::CodexOp(AppCommand::UserTurn { .. })))
    );

    let frame = render_bottom_popup(&chat, /*width*/ 80);
    let visible: Vec<_> = frame
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("queued prompt") || line.contains("still editing"))
        .collect();
    insta::assert_snapshot!(visible.join("\n"), @r"
    ↳ queued prompt
    › still editing
    ");

    chat.thread_stream_disconnected = false;
    assert!(chat.maybe_send_next_queued_input());
    assert_eq!(chat.composer_text_with_pending(), "still editing");
    let mut sequence = Vec::new();
    while let Ok(event) = events.try_recv() {
        match event {
            AppEvent::InsertHistoryCell(cell) if cell.as_any().is::<UserHistoryCell>() => {
                sequence.push("prompt")
            }
            AppEvent::CodexOp(AppCommand::UserTurn {
                cloud_submission,
                items,
                ..
            }) => {
                assert_eq!(
                    cloud_submission,
                    crate::app_command::CloudSubmissionIntent::StartIfIdle
                );
                assert_eq!(
                    items,
                    vec![UserInput::Text {
                        text: "queued prompt".into(),
                        text_elements: vec![]
                    }]
                );
                sequence.push("submit");
            }
            _ => {}
        }
    }
    assert_eq!(sequence, ["prompt", "submit"]);
}

#[tokio::test]
async fn alt_v_pastes_with_a_pager_remap_but_sends_with_a_queue_remap() {
    let (mut chat, _events, mut operations) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    let alt_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT);
    let config = toml::from_str(r#"pager.mark_markdown = "alt-v""#).unwrap();
    let keymap = RuntimeKeymap::from_config(&config).unwrap();
    chat.apply_keymap_update(config, &keymap);
    chat.apply_external_edit("draft".into());
    assert_matches!(
        chat.handle_key_event(alt_v),
        KeyEventAction::PasteImage { .. }
    );

    let config = toml::from_str(r#"composer.queue = "alt-v""#).unwrap();
    let keymap = RuntimeKeymap::from_config(&config).unwrap();
    chat.apply_keymap_update(config, &keymap);
    assert_matches!(chat.handle_key_event(alt_v), KeyEventAction::None);
    let Op::UserTurn { items, .. } = next_submit_op(&mut operations) else {
        panic!("expected the existing draft to be submitted");
    };
    assert_eq!(
        items,
        vec![UserInput::Text {
            text: "draft".into(),
            text_elements: Vec::new(),
        }]
    );

    chat.on_task_started();
    chat.apply_external_edit("next".into());
    assert_matches!(chat.handle_key_event(alt_v), KeyEventAction::None);
    assert_eq!(chat.queued_user_message_texts(), ["next"]);
}

#[tokio::test]
async fn composer_submission_sends_once_and_requests_latest() {
    let (mut chat, mut events, mut operations) =
        make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    let prompt = "**send once**";
    chat.apply_external_edit(prompt.to_string());
    while events.try_recv().is_ok() {}
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    assert_eq!(
        std::iter::from_fn(|| events.try_recv().ok())
            .filter(|event| matches!(event, AppEvent::FollowTranscript))
            .count(),
        1
    );
    let Op::UserTurn { items, .. } = next_submit_op(&mut operations) else {
        panic!("expected submitted user turn");
    };
    assert_eq!(
        items,
        vec![UserInput::Text {
            text: prompt.into(),
            text_elements: Vec::new(),
        }]
    );
    assert!(operations.try_recv().is_err());
    assert_eq!(chat.composer_text_with_pending(), "");
}
#[tokio::test]
async fn dot_composer_sends_expanded_paste_only_to_the_open_room() {
    for key in [KeyCode::Tab, KeyCode::Enter] {
        let (mut chat, mut events, mut operations) =
            make_chatwidget_manual(/*model_override*/ None).await;
        chat.dot_room = Some("review-room".into());
        let text = paste_hidden_shell_payload(&mut chat);
        chat.handle_key_event(KeyEvent::from(key));
        let sends = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|e| match e {
                AppEvent::Dot(crate::dot::Event::Send {
                    room, draft, retry, ..
                }) => Some((room, draft.text, retry.map(|r| r.request))),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(sends, vec![("review-room".into(), text, None)]);
        assert!(operations.try_recv().is_err());
    }
}

#[tokio::test]
async fn dot_reply_accepts_clipboard_and_file_images_with_a_text_only_coding_model() {
    let (mut chat, mut events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut models = chat.model_catalog.try_list_models().unwrap();
    for model in &mut models {
        model
            .input_modalities
            .retain(|m| *m != InputModality::Image);
    }
    set_test_model_catalog(&mut chat, models);
    chat.dot_room = Some("review-room".into());
    chat.sync_image_paste_enabled();
    chat.dot_reply =
        Some(serde_json::from_value(serde_json::json!({"message_id":"original"})).unwrap());
    chat.attach_clipboard_images(
        [image::DynamicImage::new_rgba8(
            /*width*/ 1, /*height*/ 1,
        )],
        crate::chatwidget::ClipboardPasteContext::Composer,
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("diagram.HEIF");
    std::fs::write(&path, b"\0\0\0\x18ftypmif1").unwrap();
    chat.handle_paste(path.display().to_string());
    chat.handle_key_event(KeyCode::Enter.into());
    let (draft, reply) = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::Dot(crate::dot::Event::Send {
                draft, reply_to, ..
            }) => Some((draft, reply_to)),
            _ => None,
        })
        .expect("Dot reply");
    assert_eq!(reply.unwrap().message_id, "original");
    assert_eq!(draft.local_images.len(), 2);
    assert!(!draft.text.contains("diagram.HEIF"));
}

#[tokio::test]
async fn dot_composer_restores_rejected_image_drafts() {
    let mut notices = Vec::new();
    for local_count in [0, crate::dot::transport::MAX_IMAGES + 1] {
        let (mut chat, mut events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.dot_room = Some("review-room".into());
        if local_count == 0 {
            chat.set_remote_image_urls(vec!["https://example.com/image.png".into()]);
        }
        for i in 0..local_count {
            chat.bottom_pane
                .attach_images([format!("photo-{i}.png").into()]);
        }
        chat.handle_paste("Keep this caption.".into());
        let draft = |chat: &ChatWidget| {
            let d = chat.bottom_pane.composer_draft_snapshot();
            (d.text, d.text_elements, d.local_images, d.remote_image_urls)
        };
        let before = draft(&chat);
        drain_insert_history(&mut events);
        chat.handle_key_event(KeyCode::Enter.into());
        assert_eq!(draft(&chat), before);
        notices.extend(
            drain_insert_history(&mut events)
                .into_iter()
                .flatten()
                .map(|line| line.to_string()),
        );
    }
    insta::assert_snapshot!(notices.join("\n"), @"
    • Attach this image from a local file to send it to your Dot.
    • Send up to 10 images in one Dot message.
    ");
}

#[tokio::test]
async fn dot_reply_composer_keeps_the_quote_separate_from_the_draft() {
    let (mut chat, mut events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.dot_room = Some("review-room".into());
    let mut target: crate::dot::transport::ReplyTo = serde_json::from_value(serde_json::json!({
        "message_id": "original",
        "message": {"content": {"text": "Which change should we try first?"}}
    }))
    .unwrap();
    target.composer_author = Some("Review Dot".into());
    chat.dot_reply = Some(target);
    chat.apply_external_edit("Start with the composer.".into());
    let rendered = render_bottom_popup(&chat, /*width*/ 56);
    let quote = rendered
        .lines()
        .filter(|line| line.contains("Replying") || line.contains("Which change"))
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(quote, @r"
    ↪ Replying to Review Dot  Esc cancel
    Which change should we try first?
    ");
    chat.handle_key_event(KeyCode::Enter.into());
    let (draft, target) = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::Dot(crate::dot::Event::Send {
                draft,
                reply_to: Some(target),
                ..
            }) => Some((draft, target)),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        (draft.text.as_str(), target.message_id.as_str()),
        ("Start with the composer.", "original")
    );
    assert!(chat.dot_reply.is_none());
}

fn paste_hidden_shell_payload(chat: &mut ChatWidget) -> String {
    let payload = format!("!echo {}", "x".repeat(1000));
    chat.handle_paste(payload.clone());
    assert_eq!(
        chat.bottom_pane.composer_text(),
        format!("[Pasted Content {} chars]", payload.len())
    );
    payload
}

fn assert_hidden_shell_payload_is_literal(op: Result<Op, TryRecvError>, payload: String) {
    match op {
        Ok(Op::UserTurn { items, .. }) => assert_eq!(
            items,
            vec![UserInput::Text {
                text: payload,
                text_elements: Vec::new(),
            }]
        ),
        other => panic!("expected hidden shell payload as literal input, got {other:?}"),
    }
}

#[tokio::test]
async fn user_submission_does_not_commit_recap_loading_to_history() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.show_recap_loading();
    while rx.try_recv().is_ok() {}

    chat.submit_user_message(UserMessage::from("Continue with the task"));

    let mut saw_user_message = false;
    while let Ok(event) = rx.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = event {
            assert!(!cell.as_any().is::<ThreadRecapLoadingCell>());
            saw_user_message |= cell.as_any().is::<UserHistoryCell>();
        }
    }
    assert!(saw_user_message);
}

#[tokio::test]
async fn hidden_shell_paste_submits_literal_prompt() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    let payload = paste_hidden_shell_payload(&mut chat);

    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    assert_hidden_shell_payload_is_literal(op_rx.try_recv(), payload);
}

#[tokio::test]
async fn hidden_shell_paste_recalled_from_history_submits_literal_prompt() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    let payload = paste_hidden_shell_payload(&mut chat);

    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    assert_hidden_shell_payload_is_literal(op_rx.try_recv(), payload.clone());
    handle_turn_started(&mut chat, "turn-1");
    handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);
    chat.handle_key_event(KeyEvent::from(KeyCode::Up));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    assert_hidden_shell_payload_is_literal(op_rx.try_recv(), payload);
}

#[tokio::test]
async fn hidden_shell_paste_queued_during_turn_submits_literal_prompt() {
    for key in [KeyCode::Tab, KeyCode::Enter] {
        let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        handle_turn_started(&mut chat, "turn-1");
        let payload = paste_hidden_shell_payload(&mut chat);

        chat.handle_key_event(KeyEvent::new(key, KeyModifiers::NONE));
        if key == KeyCode::Tab {
            assert_chatwidget_snapshot!(
                "hidden_shell_paste_queued_preview",
                normalize_snapshot_paths(render_bottom_popup(&chat, /*width*/ 80))
            );
        }
        handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);

        assert_hidden_shell_payload_is_literal(op_rx.try_recv(), payload);
    }
}

#[tokio::test]
async fn hidden_shell_paste_restored_by_queue_edit_submits_literal_prompt() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.chat_keymap.edit_queued_message = vec![crate::key_hint::alt(KeyCode::Up)];
    handle_turn_started(&mut chat, "turn-1");
    let payload = paste_hidden_shell_payload(&mut chat);

    chat.handle_key_event(KeyEvent::from(KeyCode::Tab));
    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);

    assert_hidden_shell_payload_is_literal(op_rx.try_recv(), payload);
}

#[tokio::test]
async fn hidden_shell_paste_restored_by_interrupt_submits_literal_prompt() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    handle_turn_started(&mut chat, "turn-1");
    let payload = paste_hidden_shell_payload(&mut chat);

    chat.handle_key_event(KeyEvent::from(KeyCode::Tab));
    chat.on_interrupted_turn(TurnAbortReason::Interrupted);
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    assert_hidden_shell_payload_is_literal(op_rx.try_recv(), payload);
}

#[tokio::test]
async fn hidden_shell_paste_restored_after_image_rejection_submits_literal_prompt() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    let current_model = chat.current_model().to_string();
    let mut models = chat.model_catalog.try_list_models().expect("model catalog");
    models
        .iter_mut()
        .find(|model| model.model == current_model)
        .expect("current model")
        .input_modalities
        .retain(|modality| *modality != InputModality::Image);
    set_test_model_catalog(&mut chat, models);
    chat.set_remote_image_urls(vec![Arc::from("https://example.com/image.png")]);
    let payload = paste_hidden_shell_payload(&mut chat);

    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    chat.set_remote_image_urls(Vec::new());
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    assert_hidden_shell_payload_is_literal(op_rx.try_recv(), payload);
}

#[tokio::test]
async fn hidden_shell_paste_restored_after_unavailable_model_submits_literal_prompt() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    let model = chat.current_model().to_string();
    chat.set_model("");
    let payload = paste_hidden_shell_payload(&mut chat);

    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    chat.set_model(&model);
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    assert_hidden_shell_payload_is_literal(op_rx.try_recv(), payload);
}

#[tokio::test]
async fn rejected_hidden_shell_paste_preserves_colliding_draft_paste() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    let model = chat.current_model().to_string();
    handle_turn_started(&mut chat, "turn-1");
    let payload = paste_hidden_shell_payload(&mut chat);
    chat.handle_key_event(KeyEvent::from(KeyCode::Tab));
    let draft_payload = format!("draft {}", "y".repeat(1000));
    chat.handle_paste(draft_payload.clone());
    chat.set_model("");
    chat.bottom_pane
        .record_replayed_user_message_history(crate::bottom_pane::HistoryEntry::new(
            "earlier prompt".into(),
        ));
    chat.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    chat.handle_key_event(KeyEvent::from(KeyCode::Char('e')));

    handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);
    chat.set_model(&model);
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    assert_hidden_shell_payload_is_literal(op_rx.try_recv(), format!("{payload}\n{draft_payload}"));
}

#[tokio::test]
async fn hidden_shell_paste_queued_before_session_submits_literal_prompt() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_queue_submissions_until_session_configured(/*queue*/ true);
    let payload = paste_hidden_shell_payload(&mut chat);

    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    chat.thread_id = Some(ThreadId::new());
    chat.maybe_send_next_queued_input();

    assert_hidden_shell_payload_is_literal(op_rx.try_recv(), payload);
}

#[tokio::test]
async fn parent_owned_thread_blocks_all_direct_input_entry_points() {
    let (mut chat, mut rx, mut op_rx) =
        make_chatwidget_manual(/*model_override*/ Some("gpt-5")).await;
    chat.thread_id = Some(ThreadId::new());
    drain_insert_history(&mut rx);
    chat.set_feature_enabled(Feature::CollaborationModes, /*enabled*/ true);
    chat.set_parent_owned_thread();
    chat.set_side_conversation_active(/*active*/ false);
    chat.bottom_pane
        .set_composer_text("keep this draft".to_string(), Vec::new(), Vec::new());
    let before = chat.bottom_pane.composer_draft_snapshot();

    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let mut after = chat.bottom_pane.composer_draft_snapshot();
    after.last_composer_activity_at = before.last_composer_activity_at;
    assert_eq!(after, before);
    assert_no_submit_op(&mut op_rx);
    let rendered = drain_insert_history(&mut rx)
        .into_iter()
        .flatten()
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert_chatwidget_snapshot!("parent_owned_thread_rejects_input", rendered);

    let collaboration_mode_before = chat.active_collaboration_mask.clone();
    let plan_mode = collaboration_modes::mask_for_kind(chat.model_catalog.as_ref(), ModeKind::Plan)
        .expect("expected plan collaboration mode");
    chat.submit_user_message_with_mode("Implement the plan.".to_string(), plan_mode);
    assert_eq!(chat.active_collaboration_mask, collaboration_mode_before);
    assert_no_submit_op(&mut op_rx);

    for command in [
        "/init",
        "/review check this",
        "/side inspect this",
        "/archive",
        "/rename",
        "/subagents parent",
        "/diff now",
        "!echo blocked",
        " !echo blocked",
    ] {
        chat.bottom_pane
            .set_composer_text(command.to_string(), Vec::new(), Vec::new());
        let before = chat.bottom_pane.composer_draft_snapshot();
        chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let mut after = chat.bottom_pane.composer_draft_snapshot();
        after.last_composer_activity_at = before.last_composer_activity_at;
        assert_eq!(after, before);
        assert_no_submit_op(&mut op_rx);
    }

    assert!(!chat.submit_op(AppCommand::compact()));
    assert_no_submit_op(&mut op_rx);
}

#[tokio::test]
async fn parent_owned_thread_blocks_settings_shortcuts() {
    let (mut chat, mut rx, _op_rx) =
        make_chatwidget_manual(/*model_override*/ Some("gpt-5.4")).await;
    chat.thread_id = Some(ThreadId::new());
    chat.set_feature_enabled(Feature::CollaborationModes, /*enabled*/ true);
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::Medium));
    chat.set_parent_owned_thread();
    drain_insert_history(&mut rx);

    let collaboration_mode_before = chat.active_collaboration_mask.clone();
    let reasoning_effort_before = chat.current_reasoning_effort();

    for key_event in [
        KeyEvent::from(KeyCode::BackTab),
        KeyEvent::new(KeyCode::Char('.'), KeyModifiers::ALT),
        KeyEvent::new(KeyCode::Char(','), KeyModifiers::ALT),
    ] {
        chat.handle_key_event(key_event);
    }

    assert_eq!(chat.active_collaboration_mask, collaboration_mode_before);
    assert_eq!(chat.current_reasoning_effort(), reasoning_effort_before);
    let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
    assert!(events.iter().all(|event| !matches!(
        event,
        AppEvent::SubmitThreadOp { .. }
            | AppEvent::UpdateModel(_)
            | AppEvent::ApplyModelSelection { .. }
            | AppEvent::UpdateReasoningEffort(_)
            | AppEvent::UpdatePlanModeReasoningEffort(_)
    )));

    let rendered = events
        .into_iter()
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => Some(cell.display_lines(/*width*/ 80)),
            _ => None,
        })
        .flatten()
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert_chatwidget_snapshot!("parent_owned_thread_rejects_settings_shortcuts", rendered);
}

#[tokio::test]
async fn disconnect_restores_initial_prompt_without_submitting_it() {
    let (mut chat, _events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.initial_user_message = Some("CLI prompt".into());
    chat.restore_user_message_to_composer("typed draft".into());
    chat.pause_for_disconnect();
    chat.submit_initial_user_message_if_pending();
    assert_eq!(chat.composer_text_with_pending(), "CLI prompt\ntyped draft");
    assert_no_submit_op(&mut ops);
}

#[tokio::test]
async fn parent_owned_thread_restores_pending_initial_prompt() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ Some("gpt-5")).await;
    let pending_prompt = "keep this startup prompt".to_string();
    chat.initial_user_message = Some(pending_prompt.clone().into());
    chat.set_parent_owned_thread();

    chat.submit_initial_user_message_if_pending();

    assert_eq!(chat.bottom_pane.composer_text(), pending_prompt);
    assert!(chat.initial_user_message.is_none());

    let (mut startup_chat, _startup_rx, _startup_op_rx) =
        make_chatwidget_manual(/*model_override*/ None).await;
    startup_chat.bottom_pane.set_composer_text(
        "typed during startup".to_string(),
        Vec::new(),
        Vec::new(),
    );
    let mut pending_draft = Some(startup_chat.bottom_pane.composer_draft_snapshot());
    chat.restore_startup_draft_when_ready(&mut pending_draft);

    assert!(pending_draft.is_none());
    assert_eq!(
        chat.bottom_pane.composer_text(),
        format!("{pending_prompt}\ntyped during startup")
    );
    assert_no_submit_op(&mut op_rx);
}

#[tokio::test]
async fn parent_owned_thread_preserves_queued_input_before_draining() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ Some("gpt-5")).await;
    let queued_message = QueuedUserMessage {
        user_message: UserMessage::from("keep this queued prompt"),
        prepared_images: None,
        action: QueuedInputAction::Plain,
        delivery: MessageDelivery::Unsent,
        protect_draft_on_recall: false,
        legacy_steer_turn: None,
        pending_pastes: vec![("[Image 1]".to_string(), "pasted contents".to_string())],
        source: UserMessageSource::Prompt,
    };
    let history_record = UserMessageHistoryRecord::UserMessageText;
    chat.input_queue
        .queued_user_messages
        .push_back(queued_message.clone());
    chat.input_queue
        .queued_user_message_history_records
        .push_back(history_record.clone());
    chat.set_parent_owned_thread();

    assert!(!chat.maybe_send_next_queued_input());
    assert_eq!(
        chat.input_queue.queued_user_messages,
        VecDeque::from([queued_message])
    );
    assert_eq!(
        chat.input_queue.queued_user_message_history_records,
        VecDeque::from([history_record])
    );
    assert_no_submit_op(&mut op_rx);
}

#[tokio::test]
async fn handoff_image_survives_model_rejection_and_submission_failure() {
    let (mut source, _events, mut source_ops) =
        make_chatwidget_manual(/*model_override*/ None).await;
    source.thread_id = Some(ThreadId::new());
    let mut models = source.model_catalog.try_list_models().unwrap();
    for model in &mut models {
        model
            .input_modalities
            .retain(|modality| *modality != InputModality::Image);
    }
    set_test_model_catalog(&mut source, models);
    source.sync_image_paste_enabled();
    source
        .attach_clipboard_images(
            std::iter::once_with(|| panic!("a rejected paste should not process the batch")),
            crate::chatwidget::ClipboardPasteContext::Composer,
        )
        .unwrap();
    assert!(source.composer_draft_snapshot().local_images.is_empty());
    let path = PathBuf::from("image.png");
    let action = source.handle_restricted_key(
        KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT),
        RestrictedInputMode::DraftHandoff,
    );
    let KeyEventAction::PasteImage { context, .. } = action else {
        panic!("expected handoff image paste");
    };
    source.attach_images([path.clone()], context);
    let draft = source.composer_draft_snapshot();
    assert_eq!(
        draft.local_images,
        vec![LocalImageAttachment {
            placeholder: "[Image #1]".into(),
            path,
        }],
    );
    insta::assert_snapshot!(source.bottom_pane.composer_text(), @"[Image #1]");
    source.handle_restricted_key(KeyCode::Enter.into(), RestrictedInputMode::CloudHandoff);
    assert!(source.cloud_submission_pending());
    source.handle_key_event(KeyCode::Esc.into());
    assert!(!source.cloud_submission_pending());
    assert_no_submit_op(&mut source_ops);

    // A failed switch leaves the source active: submission must reject but retain the image.
    source.handle_key_event(KeyCode::Enter.into());
    assert_no_submit_op(&mut source_ops);
    assert_eq!(
        source.bottom_pane.composer_draft_snapshot().local_images,
        draft.local_images
    );

    let (mut destination, _events, mut destination_ops) =
        make_chatwidget_manual(/*model_override*/ None).await;
    destination.thread_id = Some(ThreadId::new());
    destination.restore_startup_draft(draft.clone());
    let mut supported_models = destination.model_catalog.try_list_models().unwrap();
    let current_model = destination.current_model().to_string();
    let model = supported_models
        .iter_mut()
        .find(|model| model.model == current_model)
        .expect("current model");
    if !model.input_modalities.contains(&InputModality::Image) {
        model.input_modalities.push(InputModality::Image);
    }
    let mut unsupported_models = supported_models.clone();
    for model in &mut unsupported_models {
        model
            .input_modalities
            .retain(|modality| *modality != InputModality::Image);
    }
    set_test_model_catalog(&mut destination, unsupported_models);
    destination.handle_key_event(KeyCode::Enter.into());
    assert_no_submit_op(&mut destination_ops);
    assert_eq!(
        destination
            .bottom_pane
            .composer_draft_snapshot()
            .local_images,
        draft.local_images
    );

    // A capable destination admits the image; a subsequent submission failure restores it.
    set_test_model_catalog(&mut destination, supported_models);
    destination.handle_key_event(KeyCode::Enter.into());
    assert_matches!(next_submit_op(&mut destination_ops), Op::UserTurn { .. });
    let client_id = destination
        .input_queue
        .pending_user_message_client_id
        .clone()
        .expect("pending submission");
    destination.restore_rejected_user_message(&client_id, "submission failed".into());
    assert_eq!(
        destination
            .bottom_pane
            .composer_draft_snapshot()
            .local_images,
        draft.local_images
    );
    insta::assert_snapshot!(destination.bottom_pane.composer_text(), @"[Image #1]");
    assert_no_submit_op(&mut destination_ops);
}

#[tokio::test(start_paused = true)]
async fn local_clipboard_image_does_not_turn_a_held_bang_into_a_shell_command() {
    let (mut chat, _events, mut operations) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.bottom_pane.set_disable_paste_burst(/*disabled*/ false);
    chat.handle_key_event(KeyCode::Char('!').into());
    assert_eq!(chat.bottom_pane.composer_text(), "");
    assert_eq!(chat.bottom_pane.composer_recovery_snapshot().text, "!");

    let paste = chat.handle_key_event(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT));
    let KeyEventAction::PasteImage { context, .. } = paste else {
        panic!("expected a clipboard image request");
    };
    let image = image::DynamicImage::new_rgba8(/*width*/ 1, /*height*/ 1);
    chat.attach_clipboard_images([image.clone()], context)
        .unwrap();
    let image_path = chat.bottom_pane.composer_local_image_paths()[0].clone();
    chat.handle_key_event(KeyCode::Enter.into());

    let draft = chat.bottom_pane.composer_recovery_snapshot();
    assert_eq!(draft.text, "[Image #1]!\n");
    assert_eq!(draft.command_prefix, Some(CommandPrefixHandling::NO_SHELL));
    while let Ok(op) = operations.try_recv() {
        assert!(
            !matches!(op, Op::RunUserShellCommand { .. } | Op::UserTurn { .. }),
            "{op:?}"
        );
    }

    tokio::time::advance(Duration::from_secs(/*secs*/ 1)).await;
    chat.handle_paste_burst_tick(FrameRequester::test_dummy());
    chat.handle_key_event(KeyCode::Enter.into());

    let Op::UserTurn { items, .. } = next_submit_op(&mut operations) else {
        panic!("expected submitted user turn");
    };
    assert_eq!(image::open(&image_path).unwrap(), image);
    // Queueing the operation alone must not make the copy permanent.
    chat.app_event_tx.pasted_images.clear();
    assert!(!image_path.exists());
    let placeholder = "[Image #1]";
    assert_eq!(
        items,
        vec![
            UserInput::LocalImage {
                path: image_path,
                detail: None,
            },
            UserInput::Text {
                text: format!("{placeholder}!"),
                text_elements: vec![
                    TextElement::new((0..placeholder.len()).into(), Some(placeholder.to_string()))
                        .into(),
                ],
            },
        ]
    );
}

#[tokio::test]
async fn submission_preserves_text_elements_and_local_images() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let thread_id = ThreadId::new();
    let rollout_file = NamedTempFile::new().unwrap();
    let configured = crate::session_state::ThreadSessionState {
        read_only_history: false,
        thread_settings_confirmed: true,
        confirmed_permissions: None,
        default_environment_cwd: None,
        daybreak_enabled: false,
        windows_sandbox_host: crate::app::WindowsSandboxHost::Local,
        thread_id,
        forked_from_id: None,
        fork_parent_title: None,
        thread_name: None,
        model: "test-model".to_string(),
        model_provider_id: "test-provider".to_string(),
        service_tier: None,
        approval_policy: AskForApproval::Never,
        approvals_reviewer: ApprovalsReviewer::User,
        permission_profile: PermissionProfile::read_only(),
        active_permission_profile: None,
        cwd: test_path_buf("/home/user/project").abs().into(),
        runtime_workspace_roots: Vec::new(),
        instruction_source_paths: Vec::new(),
        reasoning_effort: Some(ReasoningEffortConfig::default()),
        collaboration_mode: None,
        message_history: None,
        network_proxy: None,
        rollout_path: Some(rollout_file.path().to_path_buf()),
    };
    chat.handle_thread_session(configured);
    drain_insert_history(&mut rx);

    let placeholder = "[Image #1]";
    let text = format!("{placeholder} submit");
    let text_elements = vec![TextElement::new(
        (0..placeholder.len()).into(),
        Some(placeholder.to_string()),
    )];
    let local_images = vec![PathBuf::from("/tmp/submitted.png")];

    chat.bottom_pane
        .set_composer_text(text.clone(), text_elements.clone(), local_images.clone());
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let items = match next_submit_op(&mut op_rx) {
        Op::UserTurn { items, summary, .. } => {
            assert_eq!(summary, None);
            items
        }
        other => panic!("expected Op::UserTurn, got {other:?}"),
    };
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0],
        UserInput::LocalImage {
            path: local_images[0].clone(),
            detail: None,
        }
    );
    assert_eq!(
        items[1],
        UserInput::Text {
            text: text.clone(),
            text_elements: text_elements.clone().into_iter().map(Into::into).collect(),
        }
    );

    let mut user_cell = None;
    while let Ok(ev) = rx.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = ev
            && let Some(cell) = cell.as_any().downcast_ref::<UserHistoryCell>()
        {
            user_cell = Some((
                cell.message.clone(),
                cell.text_elements.clone(),
                cell.local_image_paths.clone(),
                cell.remote_image_urls.clone(),
            ));
            break;
        }
    }

    let (stored_message, stored_elements, stored_images, stored_remote_image_urls) =
        user_cell.expect("expected submitted user history cell");
    assert_eq!(stored_message, text);
    assert_eq!(stored_elements, text_elements);
    assert_eq!(stored_images, local_images);
    assert!(stored_remote_image_urls.is_empty());
}

#[tokio::test]
async fn submission_includes_configured_active_permission_profile() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let thread_id = ThreadId::new();
    let rollout_file = NamedTempFile::new().unwrap();
    let expected_permission_profile: PermissionProfile = PermissionProfile::Managed {
        network: NetworkSandboxPolicy::Restricted,
        file_system: ManagedFileSystemPermissions::Restricted {
            entries: vec![
                FileSystemSandboxEntry {
                    path: FileSystemPath::Special {
                        value: FileSystemSpecialPath::Root,
                    },
                    access: FileSystemAccessMode::Read,
                    missing_path_behavior: None,
                },
                FileSystemSandboxEntry {
                    path: FileSystemPath::GlobPattern {
                        pattern: "/home/user/project/secrets/**".to_string(),
                    },
                    access: FileSystemAccessMode::Deny,
                    missing_path_behavior: None,
                },
            ],
            glob_scan_max_depth: None,
        },
    };
    let expected_active_permission_profile = ActivePermissionProfile::new("custom");
    let configured = crate::session_state::ThreadSessionState {
        read_only_history: false,
        thread_settings_confirmed: true,
        confirmed_permissions: None,
        default_environment_cwd: None,
        daybreak_enabled: false,
        windows_sandbox_host: crate::app::WindowsSandboxHost::Local,
        thread_id,
        forked_from_id: None,
        fork_parent_title: None,
        thread_name: None,
        model: "test-model".to_string(),
        model_provider_id: "test-provider".to_string(),
        service_tier: None,
        approval_policy: AskForApproval::Never,
        approvals_reviewer: ApprovalsReviewer::User,
        permission_profile: expected_permission_profile,
        active_permission_profile: Some(expected_active_permission_profile.clone()),
        cwd: test_path_buf("/home/user/project").abs().into(),
        runtime_workspace_roots: Vec::new(),
        instruction_source_paths: Vec::new(),
        reasoning_effort: Some(ReasoningEffortConfig::default()),
        collaboration_mode: None,
        message_history: None,
        network_proxy: None,
        rollout_path: Some(rollout_file.path().to_path_buf()),
    };
    chat.handle_thread_session(configured);
    drain_insert_history(&mut rx);

    chat.bottom_pane.set_composer_text(
        "submit with configured permissions".to_string(),
        Vec::new(),
        Vec::new(),
    );
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let active_permission_profile = match next_submit_op(&mut op_rx) {
        Op::UserTurn {
            active_permission_profile,
            ..
        } => active_permission_profile,
        other => panic!("expected Op::UserTurn, got {other:?}"),
    };
    assert_eq!(
        active_permission_profile,
        Some(expected_active_permission_profile)
    );
}

#[tokio::test]
async fn submission_omits_active_permission_profile_for_legacy_snapshot() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let thread_id = ThreadId::new();
    let rollout_file = NamedTempFile::new().unwrap();
    let expected_permission_profile: PermissionProfile = PermissionProfile::Managed {
        network: NetworkSandboxPolicy::Restricted,
        file_system: ManagedFileSystemPermissions::Unrestricted,
    };
    let configured = crate::session_state::ThreadSessionState {
        read_only_history: false,
        thread_settings_confirmed: true,
        confirmed_permissions: None,
        default_environment_cwd: None,
        daybreak_enabled: false,
        windows_sandbox_host: crate::app::WindowsSandboxHost::Local,
        thread_id,
        forked_from_id: None,
        fork_parent_title: None,
        thread_name: None,
        model: "test-model".to_string(),
        model_provider_id: "test-provider".to_string(),
        service_tier: None,
        approval_policy: AskForApproval::Never,
        approvals_reviewer: ApprovalsReviewer::User,
        permission_profile: expected_permission_profile,
        active_permission_profile: None,
        cwd: test_path_buf("/home/user/project").abs().into(),
        runtime_workspace_roots: Vec::new(),
        instruction_source_paths: Vec::new(),
        reasoning_effort: Some(ReasoningEffortConfig::default()),
        collaboration_mode: None,
        message_history: None,
        network_proxy: None,
        rollout_path: Some(rollout_file.path().to_path_buf()),
    };
    chat.handle_thread_session(configured);
    drain_insert_history(&mut rx);

    chat.bottom_pane
        .set_composer_text("submit".to_string(), Vec::new(), Vec::new());
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let active_permission_profile = match next_submit_op(&mut op_rx) {
        Op::UserTurn {
            active_permission_profile,
            ..
        } => active_permission_profile,
        other => panic!("expected Op::UserTurn, got {other:?}"),
    };
    assert_eq!(active_permission_profile, None);
}

#[tokio::test]
async fn submission_with_remote_and_local_images_keeps_local_placeholder_numbering() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let thread_id = ThreadId::new();
    let rollout_file = NamedTempFile::new().unwrap();
    let configured = crate::session_state::ThreadSessionState {
        read_only_history: false,
        thread_settings_confirmed: true,
        confirmed_permissions: None,
        default_environment_cwd: None,
        daybreak_enabled: false,
        windows_sandbox_host: crate::app::WindowsSandboxHost::Local,
        thread_id,
        forked_from_id: None,
        fork_parent_title: None,
        thread_name: None,
        model: "test-model".to_string(),
        model_provider_id: "test-provider".to_string(),
        service_tier: None,
        approval_policy: AskForApproval::Never,
        approvals_reviewer: ApprovalsReviewer::User,
        permission_profile: PermissionProfile::read_only(),
        active_permission_profile: None,
        cwd: test_path_buf("/home/user/project").abs().into(),
        runtime_workspace_roots: Vec::new(),
        instruction_source_paths: Vec::new(),
        reasoning_effort: Some(ReasoningEffortConfig::default()),
        collaboration_mode: None,
        message_history: None,
        network_proxy: None,
        rollout_path: Some(rollout_file.path().to_path_buf()),
    };
    chat.handle_thread_session(configured);
    drain_insert_history(&mut rx);

    let remote_url = Arc::from("https://example.com/remote.png");
    chat.set_remote_image_urls(vec![Arc::clone(&remote_url)]);

    let placeholder = "[Image #2]";
    let text = format!("{placeholder} submit mixed");
    let text_elements = vec![TextElement::new(
        (0..placeholder.len()).into(),
        Some(placeholder.to_string()),
    )];
    let local_images = vec![PathBuf::from("/tmp/submitted-mixed.png")];

    chat.bottom_pane
        .set_composer_text(text.clone(), text_elements.clone(), local_images.clone());
    assert_eq!(chat.bottom_pane.composer_text(), "[Image #2] submit mixed");
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let items = match next_submit_op(&mut op_rx) {
        Op::UserTurn { items, .. } => items,
        other => panic!("expected Op::UserTurn, got {other:?}"),
    };
    assert_eq!(items.len(), 3);
    assert_eq!(
        items[0],
        UserInput::Image {
            image: ImageReference::Inline {
                url: Arc::clone(&remote_url),
            },
            detail: None,
        }
    );
    assert_eq!(
        items[1],
        UserInput::LocalImage {
            path: local_images[0].clone(),
            detail: None,
        }
    );
    assert_eq!(
        items[2],
        UserInput::Text {
            text: text.clone(),
            text_elements: text_elements.clone().into_iter().map(Into::into).collect(),
        }
    );
    assert_eq!(text_elements[0].placeholder(&text), Some("[Image #2]"));

    let mut user_cell = None;
    while let Ok(ev) = rx.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = ev
            && let Some(cell) = cell.as_any().downcast_ref::<UserHistoryCell>()
        {
            user_cell = Some((
                cell.message.clone(),
                cell.text_elements.clone(),
                cell.local_image_paths.clone(),
                cell.remote_image_urls.clone(),
            ));
            break;
        }
    }

    let (stored_message, stored_elements, stored_images, stored_remote_image_urls) =
        user_cell.expect("expected submitted user history cell");
    assert_eq!(stored_message, text);
    assert_eq!(stored_elements, text_elements);
    assert_eq!(stored_images, local_images);
    assert_eq!(stored_remote_image_urls, vec![remote_url]);
}

#[tokio::test]
async fn enter_with_only_remote_images_submits_user_turn() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let thread_id = ThreadId::new();
    let rollout_file = NamedTempFile::new().unwrap();
    let configured = crate::session_state::ThreadSessionState {
        read_only_history: false,
        thread_settings_confirmed: true,
        confirmed_permissions: None,
        default_environment_cwd: None,
        daybreak_enabled: false,
        windows_sandbox_host: crate::app::WindowsSandboxHost::Local,
        thread_id,
        forked_from_id: None,
        fork_parent_title: None,
        thread_name: None,
        model: "test-model".to_string(),
        model_provider_id: "openai".to_string(),
        service_tier: None,
        approval_policy: AskForApproval::Never,
        approvals_reviewer: ApprovalsReviewer::User,
        permission_profile: PermissionProfile::read_only(),
        active_permission_profile: None,
        cwd: test_path_buf("/home/user/project").abs().into(),
        runtime_workspace_roots: Vec::new(),
        instruction_source_paths: Vec::new(),
        reasoning_effort: Some(ReasoningEffortConfig::default()),
        collaboration_mode: None,
        message_history: None,
        network_proxy: None,
        rollout_path: Some(rollout_file.path().to_path_buf()),
    };
    chat.handle_thread_session(configured);
    drain_insert_history(&mut rx);

    let remote_url = Arc::from("https://example.com/remote-only.png");
    chat.set_remote_image_urls(vec![Arc::clone(&remote_url)]);
    assert_eq!(chat.bottom_pane.composer_text(), "");

    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let (items, summary) = match next_submit_op(&mut op_rx) {
        Op::UserTurn { items, summary, .. } => (items, summary),
        other => panic!("expected Op::UserTurn, got {other:?}"),
    };
    assert_eq!(
        items,
        vec![UserInput::Image {
            image: ImageReference::Inline {
                url: Arc::clone(&remote_url),
            },
            detail: None,
        }]
    );
    assert_eq!(
        summary,
        Some(codex_protocol::config_types::ReasoningSummary::Auto)
    );
    assert!(chat.remote_image_urls().is_empty());

    let mut user_cell = None;
    while let Ok(ev) = rx.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = ev
            && let Some(cell) = cell.as_any().downcast_ref::<UserHistoryCell>()
        {
            user_cell = Some((cell.message.clone(), cell.remote_image_urls.clone()));
            break;
        }
    }

    let (stored_message, stored_remote_image_urls) =
        user_cell.expect("expected submitted user history cell");
    assert_eq!(stored_message, String::new());
    assert_eq!(stored_remote_image_urls, vec![remote_url]);
}

#[tokio::test]
async fn shift_enter_with_only_remote_images_does_not_submit_user_turn() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let thread_id = ThreadId::new();
    let rollout_file = NamedTempFile::new().unwrap();
    let configured = crate::session_state::ThreadSessionState {
        read_only_history: false,
        thread_settings_confirmed: true,
        confirmed_permissions: None,
        default_environment_cwd: None,
        daybreak_enabled: false,
        windows_sandbox_host: crate::app::WindowsSandboxHost::Local,
        thread_id,
        forked_from_id: None,
        fork_parent_title: None,
        thread_name: None,
        model: "test-model".to_string(),
        model_provider_id: "test-provider".to_string(),
        service_tier: None,
        approval_policy: AskForApproval::Never,
        approvals_reviewer: ApprovalsReviewer::User,
        permission_profile: PermissionProfile::read_only(),
        active_permission_profile: None,
        cwd: test_path_buf("/home/user/project").abs().into(),
        runtime_workspace_roots: Vec::new(),
        instruction_source_paths: Vec::new(),
        reasoning_effort: Some(ReasoningEffortConfig::default()),
        collaboration_mode: None,
        message_history: None,
        network_proxy: None,
        rollout_path: Some(rollout_file.path().to_path_buf()),
    };
    chat.handle_thread_session(configured);
    drain_insert_history(&mut rx);

    let remote_url = Arc::from("https://example.com/remote-only.png");
    chat.set_remote_image_urls(vec![Arc::clone(&remote_url)]);
    assert_eq!(chat.bottom_pane.composer_text(), "");

    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));

    assert_no_submit_op(&mut op_rx);
    assert_eq!(chat.remote_image_urls(), vec![remote_url]);
}

#[tokio::test]
async fn enter_with_only_remote_images_does_not_submit_when_modal_is_active() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let thread_id = ThreadId::new();
    let rollout_file = NamedTempFile::new().unwrap();
    let configured = crate::session_state::ThreadSessionState {
        read_only_history: false,
        thread_settings_confirmed: true,
        confirmed_permissions: None,
        default_environment_cwd: None,
        daybreak_enabled: false,
        windows_sandbox_host: crate::app::WindowsSandboxHost::Local,
        thread_id,
        forked_from_id: None,
        fork_parent_title: None,
        thread_name: None,
        model: "test-model".to_string(),
        model_provider_id: "test-provider".to_string(),
        service_tier: None,
        approval_policy: AskForApproval::Never,
        approvals_reviewer: ApprovalsReviewer::User,
        permission_profile: PermissionProfile::read_only(),
        active_permission_profile: None,
        cwd: test_path_buf("/home/user/project").abs().into(),
        runtime_workspace_roots: Vec::new(),
        instruction_source_paths: Vec::new(),
        reasoning_effort: Some(ReasoningEffortConfig::default()),
        collaboration_mode: None,
        message_history: None,
        network_proxy: None,
        rollout_path: Some(rollout_file.path().to_path_buf()),
    };
    chat.handle_thread_session(configured);
    drain_insert_history(&mut rx);

    let remote_url = Arc::from("https://example.com/remote-only.png");
    chat.set_remote_image_urls(vec![Arc::clone(&remote_url)]);

    chat.open_review_popup();
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert_eq!(chat.remote_image_urls(), vec![remote_url]);
    assert_no_submit_op(&mut op_rx);
}

#[tokio::test]
async fn enter_with_only_remote_images_does_not_submit_when_input_disabled() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let thread_id = ThreadId::new();
    let rollout_file = NamedTempFile::new().unwrap();
    let configured = crate::session_state::ThreadSessionState {
        read_only_history: false,
        thread_settings_confirmed: true,
        confirmed_permissions: None,
        default_environment_cwd: None,
        daybreak_enabled: false,
        windows_sandbox_host: crate::app::WindowsSandboxHost::Local,
        thread_id,
        forked_from_id: None,
        fork_parent_title: None,
        thread_name: None,
        model: "test-model".to_string(),
        model_provider_id: "test-provider".to_string(),
        service_tier: None,
        approval_policy: AskForApproval::Never,
        approvals_reviewer: ApprovalsReviewer::User,
        permission_profile: PermissionProfile::read_only(),
        active_permission_profile: None,
        cwd: test_path_buf("/home/user/project").abs().into(),
        runtime_workspace_roots: Vec::new(),
        instruction_source_paths: Vec::new(),
        reasoning_effort: Some(ReasoningEffortConfig::default()),
        collaboration_mode: None,
        message_history: None,
        network_proxy: None,
        rollout_path: Some(rollout_file.path().to_path_buf()),
    };
    chat.handle_thread_session(configured);
    drain_insert_history(&mut rx);

    let remote_url = Arc::from("https://example.com/remote-only.png");
    chat.set_remote_image_urls(vec![Arc::clone(&remote_url)]);
    chat.bottom_pane.set_composer_input_enabled(
        /*enabled*/ false,
        Some("Input disabled for test.".to_string()),
    );

    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert_eq!(chat.remote_image_urls(), vec![remote_url]);
    assert_no_submit_op(&mut op_rx);
}

#[tokio::test]
async fn submission_prefers_selected_duplicate_skill_path() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let thread_id = ThreadId::new();
    let rollout_file = NamedTempFile::new().unwrap();
    let configured = crate::session_state::ThreadSessionState {
        read_only_history: false,
        thread_settings_confirmed: true,
        confirmed_permissions: None,
        default_environment_cwd: None,
        daybreak_enabled: false,
        windows_sandbox_host: crate::app::WindowsSandboxHost::Local,
        thread_id,
        forked_from_id: None,
        fork_parent_title: None,
        thread_name: None,
        model: "test-model".to_string(),
        model_provider_id: "test-provider".to_string(),
        service_tier: None,
        approval_policy: AskForApproval::Never,
        approvals_reviewer: ApprovalsReviewer::User,
        permission_profile: PermissionProfile::read_only(),
        active_permission_profile: None,
        cwd: test_path_buf("/home/user/project").abs().into(),
        runtime_workspace_roots: Vec::new(),
        instruction_source_paths: Vec::new(),
        reasoning_effort: Some(ReasoningEffortConfig::default()),
        collaboration_mode: None,
        message_history: None,
        network_proxy: None,
        rollout_path: Some(rollout_file.path().to_path_buf()),
    };
    chat.handle_thread_session(configured);
    drain_insert_history(&mut rx);

    let repo_skill_path = test_path_buf("/tmp/repo/figma/SKILL.md").abs();
    let user_skill_path = test_path_buf("/tmp/user/figma/SKILL.md").abs();
    chat.set_skills(Some(vec![
        SkillMetadata {
            name: "figma".to_string(),
            description: "Repo skill".to_string(),
            short_description: None,
            interface: None,
            dependencies: None,
            path: repo_skill_path.into(),
            scope: crate::test_support::skill_scope_repo(),
            enabled: true,
            plugin_id: None,
        },
        SkillMetadata {
            name: "figma".to_string(),
            description: "User skill".to_string(),
            short_description: None,
            interface: None,
            dependencies: None,
            path: user_skill_path.clone().into(),
            scope: crate::test_support::skill_scope_user(),
            enabled: true,
            plugin_id: None,
        },
    ]));

    chat.bottom_pane.set_composer_text_with_mention_bindings(
        "please use $figma now".to_string(),
        Vec::new(),
        Vec::new(),
        vec![MentionBinding {
            sigil: '$',
            mention: "figma".to_string(),
            path: user_skill_path.to_string_lossy().into_owned(),
        }],
        CommandPrefixHandling::default(),
    );
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let items = match next_submit_op(&mut op_rx) {
        Op::UserTurn { items, .. } => items,
        other => panic!("expected Op::UserTurn, got {other:?}"),
    };
    let selected_skill_paths = items
        .iter()
        .filter_map(|item| match item {
            UserInput::Skill { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(selected_skill_paths, vec![user_skill_path.to_path_buf()]);
}

#[tokio::test]
async fn plugin_mention_does_not_suppress_same_name_skill() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);
    chat.bottom_pane
        .set_plugin_mentions(Some(vec![PluginCapabilitySummary {
            config_name: "app-0123456789abcdef0123456789abcdef@test".to_string(),
            display_name: "foo".to_string(),
            plugin_namespace: None,
            description: None,
            has_skills: true,
            mcp_server_names: Vec::new(),
            app_connector_ids: Vec::new(),
        }]));
    let skill_path = test_path_buf("/tmp/foo/SKILL.md").abs();
    chat.set_skills(Some(vec![SkillMetadata {
        name: "foo".to_string(),
        description: "Foo skill".to_string(),
        short_description: None,
        interface: None,
        dependencies: None,
        path: skill_path.clone().into(),
        scope: crate::test_support::skill_scope_user(),
        enabled: true,
        plugin_id: None,
    }]));

    chat.submit_user_message(UserMessage {
        text: "@foo $foo".to_string(),
        local_images: Vec::new(),
        remote_image_urls: Vec::new(),
        text_elements: vec![TextElement::new((0..4).into(), Some("@foo".into()))],
        mention_bindings: vec![MentionBinding {
            sigil: '@',
            mention: "foo".to_string(),
            path: "plugin://app-0123456789abcdef0123456789abcdef@test".to_string(),
        }],
    });

    let Op::UserTurn { items, .. } = next_submit_op(&mut op_rx) else {
        panic!("expected Op::UserTurn");
    };
    let plugin = "plugin://app-0123456789abcdef0123456789abcdef@test";
    let link = format!("[@foo]({plugin})");
    assert_eq!(
        items,
        vec![
            UserInput::Text {
                text: format!("{link} $foo"),
                text_elements: vec![
                    TextElement::new((0..link.len()).into(), Some("@foo".into())).into(),
                ],
            },
            UserInput::Skill {
                name: "foo".to_string(),
                path: skill_path.to_path_buf(),
            },
        ]
    );

    // Surplus spans are ambiguous only when multiple native targets share the label.
    let skill = skill_path.to_string_lossy();
    for connector in [false, true] {
        let mut repeated = items.clone();
        repeated[0] = UserInput::Text {
            text: format!("$foo $foo $foo $foo {link}"),
            text_elements: [5..9, 10..14, 15..19, 20..20 + link.len()]
                .map(|range| TextElement::new(range.into(), Some("$foo".into())).into())
                .into(),
        };
        let mut expected = vec![(5, skill.as_ref())];
        if connector {
            repeated.push(UserInput::Mention {
                name: "foo".into(),
                path: "app://foo".into(),
            });
            expected.push((10, "app://foo"));
        } else {
            expected.extend([(10, skill.as_ref()), (15, skill.as_ref())]);
        }
        expected.push((20, plugin));
        let (mut chat, _events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        let replay = ReplayKind::ResumeInitialMessages;
        replay_user_message_inputs(&mut chat, "user-2", repeated, replay);
        chat.handle_key_event(KeyCode::Up.into());
        let draft = chat.bottom_pane.composer_draft_snapshot();
        assert_eq!(draft.text_elements.len(), draft.mention_bindings.len());
        let selected = draft
            .text_elements
            .iter()
            .zip(&draft.mention_bindings)
            .map(|(e, b)| (e.byte_range.start, b.path.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(selected, expected);
    }
}

#[tokio::test]
async fn blocked_image_restore_preserves_mention_bindings() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let placeholder = "[Image #1]";
    let text = format!("{placeholder} check $file");
    let text_elements = vec![TextElement::new(
        (0..placeholder.len()).into(),
        Some(placeholder.to_string()),
    )];
    let local_images = vec![LocalImageAttachment {
        placeholder: placeholder.to_string(),
        path: PathBuf::from("/tmp/blocked.png"),
    }];
    let mention_bindings = vec![MentionBinding {
        sigil: '$',
        mention: "file".to_string(),
        path: "/tmp/skills/file/SKILL.md".to_string(),
    }];

    chat.restore_blocked_image_submission(
        text.clone(),
        text_elements,
        local_images.clone(),
        mention_bindings.clone(),
        Vec::new(),
    );

    let mention_start = text.find("$file").expect("mention token exists");
    let expected_elements = vec![
        TextElement::new((0..placeholder.len()).into(), Some(placeholder.to_string())),
        TextElement::new(
            (mention_start..mention_start + "$file".len()).into(),
            Some("$file".to_string()),
        ),
    ];
    assert_eq!(chat.bottom_pane.composer_text(), text);
    assert_eq!(chat.bottom_pane.composer_text_elements(), expected_elements);
    assert_eq!(
        chat.bottom_pane.composer_local_image_paths(),
        vec![local_images[0].path.clone()],
    );
    assert_eq!(chat.bottom_pane.take_mention_bindings(), mention_bindings);

    let cells = drain_insert_history_transcript(&mut rx);
    let warning = cells
        .last()
        .map(|lines| lines_to_single_string(lines))
        .expect("expected warning cell");
    assert!(
        warning.contains("does not support image inputs"),
        "expected image warning, got: {warning:?}"
    );
}

#[tokio::test]
async fn blocked_image_restore_with_remote_images_keeps_local_placeholder_mapping() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let first_placeholder = "[Image #2]";
    let second_placeholder = "[Image #3]";
    let text = format!("{first_placeholder} first\n{second_placeholder} second");
    let second_start = text.find(second_placeholder).expect("second placeholder");
    let text_elements = vec![
        TextElement::new(
            (0..first_placeholder.len()).into(),
            Some(first_placeholder.to_string()),
        ),
        TextElement::new(
            (second_start..second_start + second_placeholder.len()).into(),
            Some(second_placeholder.to_string()),
        ),
    ];
    let local_images = vec![
        LocalImageAttachment {
            placeholder: first_placeholder.to_string(),
            path: PathBuf::from("/tmp/blocked-first.png"),
        },
        LocalImageAttachment {
            placeholder: second_placeholder.to_string(),
            path: PathBuf::from("/tmp/blocked-second.png"),
        },
    ];
    let remote_image_urls = vec![Arc::from("https://example.com/blocked-remote.png")];

    chat.restore_blocked_image_submission(
        text.clone(),
        text_elements.clone(),
        local_images.clone(),
        Vec::new(),
        remote_image_urls.clone(),
    );

    assert_eq!(chat.bottom_pane.composer_text(), text);
    assert_eq!(chat.bottom_pane.composer_text_elements(), text_elements);
    assert_eq!(chat.bottom_pane.composer_local_images(), local_images);
    assert_eq!(chat.remote_image_urls(), remote_image_urls);
}

#[tokio::test]
async fn draft_handoffs_preserve_literal_and_shell_bang() {
    for text in [
        "!echo literal",
        "!echo literal\nsecond line",
        "  !echo literal",
    ] {
        let (mut source, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
        source.bottom_pane.insert_str(&format!("x{text}"));
        source.bottom_pane.set_composer_cursor(/*cursor*/ 0);
        source.handle_key_event(KeyEvent::from(KeyCode::Delete));
        let draft = source.composer_draft_snapshot();
        assert_eq!(draft.text, text);
        assert_eq!(draft.command_prefix, Some(CommandPrefixHandling::NO_SHELL));
        source.handle_restricted_key(KeyCode::Enter.into(), RestrictedInputMode::CloudHandoff);
        assert!(source.cloud_submission_pending());

        let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        chat.restore_startup_draft(draft.clone());
        assert_eq!(chat.bottom_pane.composer_draft_snapshot(), draft);
        let input = chat.capture_thread_input_state();
        chat.restore_thread_input_state(
            input,
            ThreadInputStateRestoreMode {
                preserve_in_flight_turn: false,
            },
        );
        chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
        assert_hidden_shell_payload_is_literal(ops.try_recv(), text.trim().to_string());
    }

    let (mut source, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    source
        .bottom_pane
        .set_composer_text("!pwd".into(), Vec::new(), Vec::new());
    let draft = source.composer_draft_snapshot();
    assert_eq!(draft.command_prefix, Some(CommandPrefixHandling::default()));
    source.handle_restricted_key(KeyCode::Enter.into(), RestrictedInputMode::CloudHandoff);
    assert!(!source.cloud_submission_pending());
    insta::assert_snapshot!(
        render_bottom_popup(&source, /*width*/ 80).lines().last().unwrap().trim(),
        @"Shell commands are unavailable in Cloud                           Shell mode"
    );
    let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.restore_startup_draft(draft);
    let input = chat.capture_thread_input_state();
    chat.restore_thread_input_state(
        input,
        ThreadInputStateRestoreMode {
            preserve_in_flight_turn: false,
        },
    );
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    assert_matches!(ops.try_recv(), Ok(Op::RunUserShellCommand { command }) if command == "pwd");
}

#[tokio::test]
async fn startup_draft_handoff_preserves_cursor_and_large_paste() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let paste = "x".repeat(/*n*/ 1_001);
    chat.bottom_pane.handle_paste(paste);
    chat.bottom_pane.insert_str(" tail");
    chat.bottom_pane.set_composer_cursor(/*cursor*/ 0);
    let startup_draft = chat.bottom_pane.composer_draft_snapshot();
    chat.bottom_pane
        .set_composer_text(String::new(), Vec::new(), Vec::new());

    chat.restore_startup_draft(startup_draft.clone());

    assert_eq!(chat.bottom_pane.composer_draft_snapshot(), startup_draft);
    chat.handle_key_event(KeyEvent::from(KeyCode::F(7)));
    assert!(chat.bottom_pane.composer_is_empty());
    chat.handle_key_event(KeyEvent::new(KeyCode::F(7), KeyModifiers::SHIFT));
    let mut restored = chat.bottom_pane.composer_draft_snapshot();
    restored.last_composer_activity_at = startup_draft.last_composer_activity_at;
    assert_eq!(restored, startup_draft);
}

#[tokio::test]
async fn startup_draft_handoff_merges_existing_prompt_images_and_large_pastes() {
    let (mut startup_chat, _startup_rx, _startup_op_rx) =
        make_chatwidget_manual(/*model_override*/ None).await;
    let startup_paste = "x".repeat(/*n*/ 1_001);
    startup_chat.bottom_pane.handle_paste(startup_paste.clone());
    startup_chat.bottom_pane.insert_str(" startup draft");
    startup_chat.bottom_pane.set_composer_cursor(/*cursor*/ 0);
    let startup_draft = startup_chat.bottom_pane.composer_draft_snapshot();

    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let image_placeholder = "[Image #1]";
    let image_path = PathBuf::from("/tmp/initial-prompt.png");
    chat.bottom_pane.set_composer_text(
        format!("{image_placeholder} initial prompt "),
        vec![TextElement::new(
            (0..image_placeholder.len()).into(),
            Some(image_placeholder.to_string()),
        )],
        vec![image_path.clone()],
    );
    let initial_paste = "y".repeat(/*n*/ 1_001);
    chat.bottom_pane.handle_paste(initial_paste.clone());
    chat.bottom_pane
        .set_composer_cursor(image_placeholder.len() + 1);
    let existing_draft = chat.bottom_pane.composer_draft_snapshot();
    let existing_placeholder = existing_draft.pending_pastes[0].0.clone();

    chat.restore_startup_draft(startup_draft);

    let restored = chat.bottom_pane.composer_draft_snapshot();
    assert_eq!(
        (
            restored.text,
            restored.cursor,
            restored.pending_pastes,
            restored.local_images,
        ),
        (
            format!(
                "{}\n{existing_placeholder} #2 startup draft",
                existing_draft.text
            ),
            existing_draft.text.len() + 1,
            vec![
                (existing_placeholder.clone(), initial_paste),
                (format!("{existing_placeholder} #2"), startup_paste),
            ],
            vec![LocalImageAttachment {
                placeholder: image_placeholder.to_string(),
                path: image_path,
            }],
        )
    );
    let merged = chat.bottom_pane.composer_draft_snapshot();
    chat.handle_key_event(KeyEvent::from(KeyCode::F(7)));
    let mut undone = chat.bottom_pane.composer_draft_snapshot();
    undone.last_composer_activity_at = existing_draft.last_composer_activity_at;
    assert_eq!(undone, existing_draft);
    chat.handle_key_event(KeyEvent::new(KeyCode::F(7), KeyModifiers::SHIFT));
    let mut redone = chat.bottom_pane.composer_draft_snapshot();
    redone.last_composer_activity_at = merged.last_composer_activity_at;
    assert_eq!(redone, merged);
}

#[tokio::test]
async fn startup_draft_handoff_rebases_cursor_around_colliding_large_pastes() {
    for (cursor_marker, expected_added_bytes) in [("é", 0), (" 中 ", 3), (" tail", 6)] {
        let (mut startup_chat, _startup_rx, _startup_op_rx) =
            make_chatwidget_manual(/*model_override*/ None).await;
        startup_chat.bottom_pane.insert_str("é");
        startup_chat
            .bottom_pane
            .handle_paste("x".repeat(/*n*/ 1_001));
        startup_chat.bottom_pane.insert_str(" 中 ");
        startup_chat
            .bottom_pane
            .handle_paste("y".repeat(/*n*/ 1_002));
        startup_chat.bottom_pane.insert_str(" tail");
        let startup_text = startup_chat.bottom_pane.composer_text();
        let startup_cursor = startup_text
            .find(cursor_marker)
            .expect("cursor marker should be present")
            + cursor_marker.len();
        startup_chat.bottom_pane.set_composer_cursor(startup_cursor);
        let startup_draft = startup_chat.bottom_pane.composer_draft_snapshot();

        let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.bottom_pane.handle_paste("a".repeat(/*n*/ 1_001));
        chat.bottom_pane.insert_str(" ");
        chat.bottom_pane.handle_paste("b".repeat(/*n*/ 1_002));
        let existing_text = chat.bottom_pane.composer_text();

        chat.restore_startup_draft(startup_draft);

        let first_placeholder = "[Pasted Content 1001 chars] #2";
        let second_placeholder = "[Pasted Content 1002 chars] #2";
        let expected_text =
            format!("{existing_text}\né{first_placeholder} 中 {second_placeholder} tail");
        let expected_cursor = existing_text.len() + 1 + startup_cursor + expected_added_bytes;
        assert_eq!(chat.bottom_pane.composer_text(), expected_text);
        assert_eq!(chat.bottom_pane.composer_cursor(), expected_cursor);

        chat.bottom_pane.insert_str("✓");
        let mut expected_edited_text = expected_text;
        expected_edited_text.insert(expected_cursor, '✓');
        assert_eq!(chat.bottom_pane.composer_text(), expected_edited_text);
    }
}

#[tokio::test]
async fn startup_draft_handoff_preserves_cleared_history_across_session_configuration() {
    for configure_before_restore in [false, true] {
        let (mut startup_chat, _startup_rx, _startup_op_rx) =
            make_chatwidget_manual(/*model_override*/ None).await;
        for text in ["first startup draft", "second startup draft"] {
            startup_chat
                .bottom_pane
                .set_composer_text(text.to_string(), Vec::new(), Vec::new());
            startup_chat.bottom_pane.on_ctrl_c();
        }
        let paste = "x".repeat(/*n*/ 1_001);
        startup_chat.bottom_pane.handle_paste(paste.clone());
        let placeholder = startup_chat.bottom_pane.composer_text();
        startup_chat.bottom_pane.on_ctrl_c();
        let mut pending_draft = Some(startup_chat.bottom_pane.composer_draft_snapshot());

        let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        if configure_before_restore {
            chat.bottom_pane.set_history_metadata(
                ThreadId::new(),
                /*log_id*/ 1,
                /*entry_count*/ 0,
            );
        }
        chat.restore_startup_draft_when_ready(&mut pending_draft);
        if !configure_before_restore {
            chat.bottom_pane.set_history_metadata(
                ThreadId::new(),
                /*log_id*/ 1,
                /*entry_count*/ 0,
            );
        }

        assert!(pending_draft.is_none());
        assert!(chat.bottom_pane.composer_is_empty());
        chat.bottom_pane
            .handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        let restored = chat.bottom_pane.composer_draft_snapshot();
        assert_eq!(
            (
                restored.text,
                restored.text_elements,
                restored.pending_pastes
            ),
            (
                placeholder.clone(),
                vec![TextElement::new(
                    (0..placeholder.len()).into(),
                    Some(placeholder.clone()),
                )],
                vec![(placeholder, paste)],
            )
        );
        for expected in ["second startup draft", "first startup draft"] {
            chat.bottom_pane
                .handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
            assert_eq!(chat.bottom_pane.composer_text(), expected);
        }
    }
}

#[tokio::test]
async fn startup_draft_handoff_keeps_vim_insert_mode_for_nonempty_drafts() {
    for (text, expected) in [("draft", "draftx"), ("", "")] {
        let (mut startup_chat, _startup_rx, _startup_op_rx) =
            make_chatwidget_manual(/*model_override*/ None).await;
        startup_chat.bottom_pane.insert_str(text);
        let startup_draft = startup_chat.bottom_pane.composer_draft_snapshot();

        let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.local_settings.tui.vim_mode_default = true;
        chat.bottom_pane.set_vim_enabled(/*enabled*/ true);
        chat.restore_startup_draft(startup_draft);
        chat.bottom_pane
            .handle_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        chat.bottom_pane
            .handle_key_event(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));

        assert_eq!(chat.bottom_pane.composer_text(), expected);
    }
}

#[tokio::test]
async fn startup_draft_handoff_syncs_file_search_with_restored_interior_cursor() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let text = "inspect @src before continuing";
    let cursor = text.find(" before").expect("file token has trailing text");
    chat.bottom_pane
        .set_composer_text(text.to_string(), Vec::new(), Vec::new());
    chat.bottom_pane.set_composer_cursor(cursor);
    let startup_draft = chat.bottom_pane.composer_draft_snapshot();
    chat.bottom_pane
        .set_composer_text(String::new(), Vec::new(), Vec::new());
    while rx.try_recv().is_ok() {}

    chat.restore_startup_draft(startup_draft.clone());

    assert_eq!(chat.bottom_pane.composer_draft_snapshot(), startup_draft);
    assert!(!chat.bottom_pane.no_modal_or_popup_active());
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|event| matches!(event, AppEvent::StartFileSearch(query) if query == "src"))
    );
}

#[tokio::test]
async fn startup_draft_file_search_waits_for_protected_view_and_enabled_input() {
    let (mut startup_chat, _startup_rx, _startup_op_rx) =
        make_chatwidget_manual(/*model_override*/ None).await;
    startup_chat
        .bottom_pane
        .set_composer_text("inspect @src".to_string(), Vec::new(), Vec::new());
    let mut pending_draft = Some(startup_chat.bottom_pane.composer_draft_snapshot());

    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.open_approvals_popup();
    while rx.try_recv().is_ok() {}

    chat.restore_startup_draft_when_ready(&mut pending_draft);
    assert!(chat.has_active_view());
    assert!(pending_draft.is_some());
    assert!(rx.try_recv().is_err());

    chat.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!chat.has_active_view());
    chat.bottom_pane
        .set_composer_input_enabled(/*enabled*/ false, /*placeholder*/ None);
    chat.restore_startup_draft_when_ready(&mut pending_draft);
    assert!(pending_draft.is_some());
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .all(|event| !matches!(event, AppEvent::StartFileSearch(_)))
    );

    chat.bottom_pane
        .set_composer_input_enabled(/*enabled*/ true, /*placeholder*/ None);
    chat.restore_startup_draft_when_ready(&mut pending_draft);

    assert!(pending_draft.is_none());
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|event| matches!(event, AppEvent::StartFileSearch(query) if query == "src"))
    );
}

#[tokio::test]
async fn queued_restore_with_remote_images_keeps_local_placeholder_mapping() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let first_placeholder = "[Image #2]";
    let second_placeholder = "[Image #3]";
    let text = format!("{first_placeholder} first\n{second_placeholder} second");
    let second_start = text.find(second_placeholder).expect("second placeholder");
    let text_elements = vec![
        TextElement::new(
            (0..first_placeholder.len()).into(),
            Some(first_placeholder.to_string()),
        ),
        TextElement::new(
            (second_start..second_start + second_placeholder.len()).into(),
            Some(second_placeholder.to_string()),
        ),
    ];
    let local_images = vec![
        LocalImageAttachment {
            placeholder: first_placeholder.to_string(),
            path: PathBuf::from("/tmp/queued-first.png"),
        },
        LocalImageAttachment {
            placeholder: second_placeholder.to_string(),
            path: PathBuf::from("/tmp/queued-second.png"),
        },
    ];
    let remote_image_urls = vec![Arc::from("https://example.com/queued-remote.png")];

    chat.restore_user_message_to_composer(UserMessage {
        text: text.clone(),
        local_images: local_images.clone(),
        remote_image_urls: remote_image_urls.clone(),
        text_elements: text_elements.clone(),
        mention_bindings: Vec::new(),
    });

    assert_eq!(chat.bottom_pane.composer_text(), text);
    assert_eq!(chat.bottom_pane.composer_cursor(), text.len());
    assert_eq!(chat.bottom_pane.composer_text_elements(), text_elements);
    assert_eq!(chat.bottom_pane.composer_local_images(), local_images);
    assert_eq!(chat.remote_image_urls(), remote_image_urls);
}

#[tokio::test]
async fn restored_message_preserves_existing_composer_draft_and_attachments() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let retry_image = PathBuf::from("/tmp/retry.png");
    let draft_image = PathBuf::from("/tmp/draft.png");
    let paste_placeholder = "[Pasted Content 5 chars]";
    let draft_text = format!("[Image #1] {paste_placeholder} draft");
    chat.bottom_pane.set_composer_text(
        draft_text,
        vec![TextElement::new(
            (0.."[Image #1]".len()).into(),
            Some("[Image #1]".to_string()),
        )],
        vec![draft_image.clone()],
    );
    chat.bottom_pane
        .set_composer_pending_pastes(vec![(paste_placeholder.to_string(), "hello".to_string())]);

    chat.restore_user_message_to_composer(UserMessage {
        text: "[Image #1] retry prompt".to_string(),
        local_images: vec![LocalImageAttachment {
            placeholder: "[Image #1]".to_string(),
            path: retry_image.clone(),
        }],
        remote_image_urls: Vec::new(),
        text_elements: vec![TextElement::new(
            (0.."[Image #1]".len()).into(),
            Some("[Image #1]".to_string()),
        )],
        mention_bindings: Vec::new(),
    });

    assert_eq!(
        chat.bottom_pane.composer_text(),
        format!("[Image #1] retry prompt\n[Image #2] {paste_placeholder} draft")
    );
    assert_eq!(
        chat.bottom_pane.composer_local_image_paths(),
        vec![retry_image, draft_image]
    );
    assert_eq!(
        chat.bottom_pane.composer_pending_pastes(),
        vec![(paste_placeholder.to_string(), "hello".to_string())]
    );
}

#[tokio::test]
async fn interrupted_turn_restore_keeps_active_mode_for_resubmission() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.thread_id = Some(ThreadId::new());
    chat.set_feature_enabled(Feature::CollaborationModes, /*enabled*/ true);

    let plan_mask = collaboration_modes::plan_mask(chat.model_catalog.as_ref())
        .expect("expected plan collaboration mode");
    let expected_mode = plan_mask
        .mode
        .expect("expected mode kind on plan collaboration mode");

    chat.set_collaboration_mask(plan_mask);
    chat.on_task_started();
    chat.input_queue.queued_user_messages.push_back(
        UserMessage {
            text: "Implement the plan.".to_string(),
            local_images: Vec::new(),
            remote_image_urls: Vec::new(),
            text_elements: Vec::new(),
            mention_bindings: Vec::new(),
        }
        .into(),
    );
    chat.refresh_pending_input_preview();

    handle_turn_interrupted(&mut chat, "turn-1");

    assert_eq!(chat.bottom_pane.composer_text(), "Implement the plan.");
    assert!(chat.input_queue.queued_user_messages.is_empty());
    assert_eq!(chat.active_collaboration_mode_kind(), expected_mode);

    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    match next_submit_op(&mut op_rx) {
        Op::UserTurn {
            collaboration_mode: Some(CollaborationMode { mode, .. }),
            ..
        } => assert_eq!(mode, expected_mode),
        other => {
            panic!("expected Op::UserTurn with active mode, got {other:?}")
        }
    }
    assert_eq!(chat.active_collaboration_mode_kind(), expected_mode);
}

#[tokio::test]
async fn remap_placeholders_uses_attachment_labels() {
    let placeholder_one = "[Image #1]";
    let placeholder_two = "[Image #2]";
    let text = format!("{placeholder_two} before {placeholder_one}");
    let elements = vec![
        TextElement::new(
            (0..placeholder_two.len()).into(),
            Some(placeholder_two.to_string()),
        ),
        TextElement::new(
            ("[Image #2] before ".len().."[Image #2] before [Image #1]".len()).into(),
            Some(placeholder_one.to_string()),
        ),
    ];

    let attachments = vec![
        LocalImageAttachment {
            placeholder: placeholder_one.to_string(),
            path: PathBuf::from("/tmp/one.png"),
        },
        LocalImageAttachment {
            placeholder: placeholder_two.to_string(),
            path: PathBuf::from("/tmp/two.png"),
        },
    ];
    let message = UserMessage {
        text,
        text_elements: elements,
        local_images: attachments,
        remote_image_urls: vec![Arc::from("https://example.com/a.png")],
        mention_bindings: Vec::new(),
    };
    let mut next_label = 3usize;
    let remapped = remap_placeholders_for_message(message, &mut next_label);

    assert_eq!(remapped.text, "[Image #4] before [Image #3]");
    assert_eq!(
        remapped.text_elements,
        vec![
            TextElement::new(
                (0.."[Image #4]".len()).into(),
                Some("[Image #4]".to_string()),
            ),
            TextElement::new(
                ("[Image #4] before ".len().."[Image #4] before [Image #3]".len()).into(),
                Some("[Image #3]".to_string()),
            ),
        ]
    );
    assert_eq!(
        remapped.local_images,
        vec![
            LocalImageAttachment {
                placeholder: "[Image #3]".to_string(),
                path: PathBuf::from("/tmp/one.png"),
            },
            LocalImageAttachment {
                placeholder: "[Image #4]".to_string(),
                path: PathBuf::from("/tmp/two.png"),
            },
        ]
    );
    assert_eq!(
        remapped.remote_image_urls,
        vec![Arc::<str>::from("https://example.com/a.png")]
    );
}

#[tokio::test]
async fn remap_placeholders_uses_byte_ranges_when_placeholder_missing() {
    let placeholder_one = "[Image #1]";
    let placeholder_two = "[Image #2]";
    let text = format!("{placeholder_two} before {placeholder_one}");
    let elements = vec![
        TextElement::new((0..placeholder_two.len()).into(), /*placeholder*/ None),
        TextElement::new(
            ("[Image #2] before ".len().."[Image #2] before [Image #1]".len()).into(),
            /*placeholder*/ None,
        ),
    ];

    let attachments = vec![
        LocalImageAttachment {
            placeholder: placeholder_one.to_string(),
            path: PathBuf::from("/tmp/one.png"),
        },
        LocalImageAttachment {
            placeholder: placeholder_two.to_string(),
            path: PathBuf::from("/tmp/two.png"),
        },
    ];
    let message = UserMessage {
        text,
        text_elements: elements,
        local_images: attachments,
        remote_image_urls: Vec::new(),
        mention_bindings: Vec::new(),
    };
    let mut next_label = 3usize;
    let remapped = remap_placeholders_for_message(message, &mut next_label);

    assert_eq!(remapped.text, "[Image #4] before [Image #3]");
    assert_eq!(
        remapped.text_elements,
        vec![
            TextElement::new(
                (0.."[Image #4]".len()).into(),
                Some("[Image #4]".to_string()),
            ),
            TextElement::new(
                ("[Image #4] before ".len().."[Image #4] before [Image #3]".len()).into(),
                Some("[Image #3]".to_string()),
            ),
        ]
    );
    assert_eq!(
        remapped.local_images,
        vec![
            LocalImageAttachment {
                placeholder: "[Image #3]".to_string(),
                path: PathBuf::from("/tmp/one.png"),
            },
            LocalImageAttachment {
                placeholder: "[Image #4]".to_string(),
                path: PathBuf::from("/tmp/two.png"),
            },
        ]
    );
}

#[tokio::test]
async fn empty_enter_during_task_does_not_queue() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    // Simulate running task so submissions would normally be queued.
    chat.bottom_pane.set_task_running(/*running*/ true);

    // Press Enter with an empty composer.
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    // Ensure nothing was queued.
    assert!(chat.input_queue.queued_user_messages.is_empty());
}

fn interrupted_history(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
    prompt: &str,
) -> (bool, String) {
    let mut saw_prompt = false;
    let mut history = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = event {
            if let Some(cell) = cell.as_any().downcast_ref::<UserHistoryCell>() {
                assert_eq!(cell.message, prompt);
                saw_prompt = true;
            }
            history.push(lines_to_single_string(&cell.display_lines(/*width*/ 80)));
        }
    }
    let history = history.join("\n");
    assert!(
        history.contains("Conversation interrupted"),
        "expected normal interruption notice, got {history:?}"
    );
    (saw_prompt, history)
}

#[tokio::test]
async fn output_free_esc_interrupt_keeps_prompt_and_opens_blank_composer() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let prompt = "revise this prompt";
    chat.thread_id = Some(ThreadId::new());
    chat.submit_user_message(UserMessage::from(prompt));
    assert_matches!(next_submit_op(&mut op_rx), Op::UserTurn { .. });
    handle_turn_started(&mut chat, "turn-1");
    chat.bottom_pane.ensure_status_indicator();

    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    assert!(chat.bottom_pane.should_interrupt_running_task(esc));
    chat.handle_key_event(esc);

    let mut saw_prompt = false;
    loop {
        match rx.try_recv() {
            Ok(AppEvent::InsertHistoryCell(cell)) => {
                if let Some(cell) = cell.as_any().downcast_ref::<UserHistoryCell>() {
                    assert_eq!(cell.message, prompt);
                    saw_prompt = true;
                }
            }
            Ok(AppEvent::CodexOp(Op::Interrupt)) => break,
            Ok(_) => {}
            Err(error) => panic!("expected Esc interrupt command, got {error:?}"),
        }
    }

    handle_turn_interrupted(&mut chat, "turn-1");

    let (prompt_after_interrupt, _) = interrupted_history(&mut rx, prompt);
    assert!(saw_prompt || prompt_after_interrupt);
    assert!(chat.bottom_pane.composer_is_empty());
}

#[tokio::test]
async fn output_free_ctrl_c_interrupt_keeps_prompt_and_opens_blank_composer() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let prompt = "revise this prompt";
    chat.thread_id = Some(ThreadId::new());
    chat.submit_user_message(UserMessage::from(prompt));
    assert_matches!(next_submit_op(&mut op_rx), Op::UserTurn { .. });
    handle_turn_started(&mut chat, "turn-1");

    chat.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));

    next_interrupt_op(&mut op_rx);
    handle_turn_interrupted(&mut chat, "turn-1");

    let (saw_prompt, interrupted_history) = interrupted_history(&mut rx, prompt);
    assert!(saw_prompt);
    assert!(chat.bottom_pane.composer_is_empty());
    insta::assert_snapshot!(
        "output_free_ctrl_c_interrupt_keeps_prompt_and_blank_composer",
        format!(
            "history:\n{interrupted_history}\ncomposer:\n{}",
            chat.bottom_pane.composer_text()
        )
    );
}

#[tokio::test]
async fn pending_steer_esc_does_not_steal_vim_insert_escape() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);

    chat.bottom_pane.set_task_running(/*running*/ true);
    chat.input_queue
        .pending_steers
        .push_back(pending_steer("queued steer"));
    chat.toggle_vim_mode_and_notify();
    chat.handle_key_event(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));

    assert!(chat.should_handle_vim_insert_escape(esc));
    chat.handle_key_event(esc);

    assert!(!chat.should_handle_vim_insert_escape(esc));
    assert_eq!(chat.input_queue.pending_steers.len(), 1);
    assert!(!chat.input_queue.submit_pending_steers_after_interrupt);
    assert!(op_rx.try_recv().is_err());

    chat.handle_key_event(esc);

    match op_rx.try_recv() {
        Ok(Op::Interrupt) => {}
        other => panic!("expected Op::Interrupt, got {other:?}"),
    }
    assert!(chat.input_queue.submit_pending_steers_after_interrupt);
}

#[tokio::test]
async fn pending_steer_interrupt_uses_remapped_binding() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut keymap = crate::keymap::RuntimeKeymap::defaults();
    keymap.chat.interrupt_turn = vec![crate::key_hint::plain(KeyCode::F(12))];
    chat.chat_keymap = keymap.chat.clone();
    chat.bottom_pane.set_keymap_bindings(&keymap);
    chat.bottom_pane.set_task_running(/*running*/ true);
    chat.input_queue
        .pending_steers
        .push_back(pending_steer("queued steer"));

    chat.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    assert!(!chat.input_queue.submit_pending_steers_after_interrupt);
    assert!(op_rx.try_recv().is_err());

    chat.handle_key_event(KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE));

    match op_rx.try_recv() {
        Ok(Op::Interrupt) => {}
        other => panic!("expected Op::Interrupt, got {other:?}"),
    }
    assert!(chat.input_queue.submit_pending_steers_after_interrupt);
}

#[tokio::test]
async fn interrupted_reopened_steer_keeps_its_receipt_while_parked() {
    for newer in [false, true] {
        let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
        let id = ThreadId::new();
        chat.thread_id = Some(id);
        chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
        handle_turn_started(&mut chat, "turn");
        chat.input_queue.pending_steers.push_back(PendingSteer {
            admitted_turn_id: Some("turn".into()),
            needs_confirmation: true,
            ..pending_steer("uncertain")
        });
        if newer {
            chat.input_queue.pending_steers.push_back(PendingSteer {
                client_id: "fresh".into(),
                admitted_turn_id: Some("turn".into()),
                ..pending_steer("new steer")
            });
        }
        chat.apply_external_edit("draft".into());
        chat.handle_key_event(KeyCode::Esc.into());
        next_interrupt_op(&mut ops);
        assert_eq!(
            chat.input_queue.submit_pending_steers_after_interrupt,
            newer
        );
        chat.record_cloud_interrupt("turn");
        chat.park_view(crate::backend_id::BackendId::new().thread(id));
        handle_turn_interrupted(&mut chat, "turn");
        assert_no_submit_op(&mut ops);
        chat.on_committed_user_message(
            &[],
            Some("test-submission"),
            /*from_replay*/ false,
            "turn",
        );
        chat.view_id().set_parked_key(/*key*/ None);
        assert_eq!(chat.maybe_send_next_queued_input(), newer);
        if newer {
            assert_matches!(next_submit_op(&mut ops), Op::UserTurn { items, .. }
                if matches!(items.as_slice(), [UserInput::Text { text, .. }] if text == "new steer"));
        }
        assert_no_submit_op(&mut ops);
        assert_eq!(chat.composer_text_with_pending(), "draft");
        assert!(chat.queued_user_message_texts().is_empty());
    }
}

#[tokio::test]
async fn cloud_interrupt_retries_only_the_discarded_steer_after_handoff() {
    for receipt in [
        "absent",
        "interrupt after reconnect",
        "remote interrupt after reconnect",
        "saved after reconnect",
        "saved",
        "held",
        "merged",
        "one held",
        "legacy saved",
        "legacy held",
        "other turn",
        "unknown turn",
        "partial",
    ] {
        let (mut chat, _events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        handle_turn_started(&mut chat, "turn-1");
        chat.input_queue.pending_steers.push_back(PendingSteer {
            client_id: "steer-1".into(),
            admitted_turn_id: match receipt {
                "other turn" => Some("turn-2".into()),
                "unknown turn" => None,
                _ => Some("turn-1".into()),
            },
            ..pending_steer("change direction")
        });
        if matches!(receipt, "merged" | "one held") {
            chat.input_queue.pending_steers.push_back(PendingSteer {
                client_id: "steer-2".into(),
                admitted_turn_id: Some("turn-1".into()),
                ..pending_steer("use a map")
            });
        }
        assert!(chat.needs_cloud_receipt_scan());
        let after_reconnect = receipt.ends_with("after reconnect");
        if !after_reconnect {
            chat.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            next_interrupt_op(&mut ops);
            chat.record_cloud_interrupt("turn-1");
        }
        chat.thread_stream_disconnected = true;
        let legacy = || ThreadItemPayload::UserMessage {
            id: "legacy".into(),
            client_id: None,
            content: vec![codex_app_server_protocol::UserInput::Text {
                text: "change direction".into(),
                text_elements: Vec::new(),
            }],
        };
        let saved = ["steer-1".to_owned()];
        for status in [TurnStatus::InProgress, TurnStatus::Interrupted] {
            let running = status == TurnStatus::InProgress;
            let confirmed = receipt == "saved" || (!running && receipt == "saved after reconnect");
            chat.reconcile_cloud_input(if confirmed { &saved } else { &[] });
            let mut turn = app_server_turn(
                "turn-1", status, /*duration_ms*/ None, /*error*/ None,
            );
            if receipt == "legacy saved" {
                turn.items
                    .push(codex_app_server_protocol::ThreadItem::untimed(legacy()));
            }
            let turns = vec![turn];
            let mut corrected = crate::chatwidget::CloudReplayCorrections::default();
            if receipt != "partial" {
                corrected
                    .steer_receipts
                    .checked_turns
                    .insert("turn-1".into());
            }
            chat.replay_cloud_recovery(
                turns,
                Some("turn-1"),
                &Default::default(),
                &corrected,
                Some("turn-1"),
            );
            assert_no_submit_op(&mut ops);
            if running && after_reconnect {
                chat.thread_stream_disconnected = false;
                chat.finish_cloud_handoff(Some("turn-1"), Some("turn-1"));
                assert_eq!(chat.queued_user_message_texts(), ["change direction"]);
                assert_no_submit_op(&mut ops);
                if receipt != "remote interrupt after reconnect" {
                    chat.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                    next_interrupt_op(&mut ops);
                    chat.record_cloud_interrupt("turn-1");
                }
                chat.thread_stream_disconnected = true;
            }
        }
        if receipt == "legacy held" {
            chat.handle_thread_item(legacy(), "turn-1".into(), ThreadItemRenderSource::Live);
        }
        if matches!(receipt, "held" | "one held") {
            chat.handle_thread_item(
                ThreadItemPayload::UserMessage {
                    id: "item-1".into(),
                    client_id: Some("steer-1".into()),
                    content: Vec::new(),
                },
                "turn-1".into(),
                ThreadItemRenderSource::Live,
            );
        }
        chat.thread_stream_disconnected = false;
        chat.finish_cloud_handoff(/*active_turn*/ None, Some("turn-1"));
        let expected = match receipt {
            "absent" | "interrupt after reconnect" => Some("change direction"),
            "merged" => Some("change direction\nuse a map"),
            "one held" => Some("use a map"),
            _ => None,
        };
        if let Some(expected) = expected {
            assert_matches!(next_submit_op(&mut ops), Op::UserTurn { items, .. }
                if matches!(items.as_slice(), [UserInput::Text { text, .. }] if text == expected));
        }
        assert_no_submit_op(&mut ops);
        if matches!(
            receipt,
            "other turn"
                | "unknown turn"
                | "partial"
                | "legacy saved"
                | "legacy held"
                | "remote interrupt after reconnect"
        ) {
            assert_eq!(chat.queued_user_message_texts(), ["change direction"]);
        } else {
            assert!(chat.queued_user_message_texts().is_empty(), "{receipt}");
        }
    }
}

#[tokio::test]
async fn cloud_follow_up_returns_to_draft_when_either_interrupt_succeeds() {
    for interrupted in ["first", "second"] {
        let (mut chat, _events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        chat.thread_stream_disconnected = true;
        chat.queue_user_message("before both interrupts".to_owned().into());
        let mut turns = Vec::new();
        for id in ["first", "second"] {
            chat.record_cloud_interrupt(id);
            let status = if id == interrupted {
                TurnStatus::Interrupted
            } else {
                TurnStatus::Completed
            };
            turns.push(app_server_turn(
                id, status, /*duration_ms*/ None, /*error*/ None,
            ));
        }
        chat.queue_user_message("after both interrupts".to_owned().into());
        chat.input_queue.recovered_queue = true;
        chat.replay_cloud_recovery(
            turns,
            Some("second"),
            &Default::default(),
            &Default::default(),
            Some("second"),
        );
        assert_eq!(chat.composer_text_with_pending(), "before both interrupts");
        assert_eq!(chat.queued_user_message_texts(), ["after both interrupts"]);
        assert!(chat.input_queue.recovered_queue);
        assert_no_submit_op(&mut ops);
    }
}

#[tokio::test]
async fn rejected_cloud_follow_up_keeps_the_new_draft_separate() {
    let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
    chat.input_queue.pending_user_message_client_id = Some("A".into());
    chat.safety_buffering_prompt = Some("!first".to_string().into());
    chat.handle_paste("unfinished".into());
    chat.handle_key_event(KeyCode::Left.into());
    let before = chat.composer_draft_snapshot();

    chat.restore_rejected_user_message("A", "Prompt not sent.".into());

    assert_eq!(chat.composer_draft_snapshot(), before);
    assert_eq!(chat.queued_user_message_texts(), ["!first"]);
    let queued = &chat.input_queue.queued_user_messages[0];
    assert_eq!(queued.delivery, MessageDelivery::Unsent);
    assert!(queued.has_literal_prefix_on_recall());
    assert!(chat.input_queue.recovered_queue);
    assert!(!chat.maybe_send_next_queued_input());
    assert_no_submit_op(&mut ops);

    // A later stream loss must preserve the rejection's independent review requirement.
    chat.hold_cloud_input();
    chat.pause_unavailable_thread();
    assert!(chat.capture_thread_input_state().unwrap().recovered_queue);
}

#[tokio::test]
async fn resumed_steers_reconcile_by_client_id_and_hold_unmatched_admissions() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    // Both messages have the same text; only one has a receipt in the resumed history.
    chat.input_queue.pending_steers = VecDeque::from([
        PendingSteer {
            client_id: "confirmed".into(),
            admitted_turn_id: Some("finished".into()),
            ..pending_steer("same text")
        },
        PendingSteer {
            client_id: "unmatched".into(),
            admitted_turn_id: Some("finished".into()),
            ..pending_steer("same text")
        },
    ]);
    chat.input_queue
        .queued_user_messages
        .push_back(UserMessage::from("next draft").into());
    chat.input_queue
        .queued_user_message_history_records
        .push_back(UserMessageHistoryRecord::UserMessageText);
    let pending = chat.input_queue.pending_steers.clone();
    let mut input = chat
        .capture_thread_input_state()
        .expect("saved session input");
    input.reconcile_confirmed_messages(&["confirmed".into()]);
    chat.restore_thread_input_state(
        Some(input),
        ThreadInputStateRestoreMode {
            preserve_in_flight_turn: false,
        },
    );
    assert_eq!(
        chat.queued_user_message_texts(),
        vec!["same text", "next draft"]
    );
    assert_eq!(
        chat.input_queue.queued_user_messages[0].delivery,
        MessageDelivery::Unconfirmed(Some("unmatched".into()))
    );
    assert!(!chat.maybe_send_next_queued_input());
    assert_no_submit_op(&mut op_rx);

    let id = chat.thread_id.unwrap();
    chat.begin_cloud_connection(id, /*thread_name*/ None);
    chat.input_queue.pending_steers = pending;
    chat.handle_paste("editing".into());
    let draft = chat.composer_draft_snapshot();
    let status = AppServerTurnStatus::Interrupted;
    let earlier = app_server_turn(
        "old", status, /*duration_ms*/ None, /*error*/ None,
    );
    chat.replay_thread_turns(vec![earlier], ReplayKind::ThreadSnapshot);
    assert_eq!(chat.input_queue.pending_steers.len(), 2);
    chat.thread_stream_disconnected = true;
    // The user pressed Esc, but both steers can still commit.
    chat.input_queue.submit_pending_steers_after_interrupt = true;
    chat.record_cloud_interrupt("finished");
    chat.reconcile_cloud_input(&["unmatched".into()]);
    chat.restore_interrupted_cloud_queue(&[]);
    chat.finish_cloud_connection(id);
    let queued = chat.queued_user_message_texts();
    assert_eq!(queued, ["same text", "next draft"]);
    assert!(chat.input_queue.has_unconfirmed_messages());
    chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
    let recall = KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT);
    chat.input_queue.recovered_queue = false;
    chat.thread_stream_disconnected = true;
    chat.handle_key_event(recall);
    assert_eq!(chat.composer_draft_snapshot(), draft);
    assert_eq!(chat.queued_user_message_texts(), queued);
    chat.thread_stream_disconnected = false;
    chat.input_queue.recovered_queue = true;
    chat.reconcile_recovered_messages(&["confirmed".into()]);
    assert_eq!(chat.queued_user_message_texts(), ["next draft"]);
    assert!(chat.input_queue.recovered_queue);
    assert_eq!(chat.composer_draft_snapshot(), draft);
    assert!(!chat.maybe_send_next_queued_input());

    for recovered_answers in [false, true] {
        chat.input_queue.recovered_queue = !recovered_answers;
        chat.input_queue.recovered_answers = recovered_answers;
        chat.handle_key_event(recall);
        assert_eq!(chat.composer_draft_snapshot(), draft);
        assert_eq!(chat.queued_user_message_texts(), ["next draft"]);
    }
    chat.bottom_pane
        .set_composer_text(String::new(), Vec::new(), Vec::new());
    chat.handle_key_event(recall);
    assert_eq!(chat.composer_text_with_pending(), "next draft");
}

#[tokio::test]
async fn restore_thread_input_state_applies_running_state_policy() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.set_feature_enabled(Feature::PreventIdleSleep, /*enabled*/ true);

    let pending_history = UserMessageHistoryRecord::Override(UserMessageHistoryOverride {
        text: "submitted history".to_string(),
        text_elements: Vec::new(),
    });
    let queued_history = UserMessageHistoryRecord::Override(UserMessageHistoryOverride {
        text: "queued history".to_string(),
        text_elements: Vec::new(),
    });
    let input_state = ThreadInputState {
        provider_error: None,
        questions: None,
        pending_thread_settings: None,
        initial_user_message: None,
        startup_submission: None,
        composer: Some(ThreadComposerState {
            text: "composer draft".to_string(),
            ..Default::default()
        }),
        safety_buffering_prompt: Some(UserMessage::from("buffered prompt")),
        safety_buffering_source: UserMessageSource::Prompt,
        pending_steers: VecDeque::from([PendingSteer {
            history_record: pending_history.clone(),
            ..pending_steer("submitted to the interrupted turn")
        }]),
        rejected_steers_queue: VecDeque::new(),
        rejected_steer_sources: VecDeque::new(),
        rejected_steer_history_records: VecDeque::new(),
        queued_user_messages: VecDeque::from([UserMessage::from("already queued").into()]),
        queued_user_message_history_records: VecDeque::from([queued_history.clone()]),
        recovered_queue: false,
        recovered_answers: false,
        reconnect_pending: false,
        user_turn_pending_start: true,
        pending_user_message_client_id: None,
        submit_pending_steers_after_interrupt: true,
        current_collaboration_mode: chat.current_collaboration_mode.clone(),
        active_collaboration_mask: chat.active_collaboration_mask.clone(),
        effort_before_persistent: chat.effort_before_persistent.clone(),
        plan_mode_reasoning_effort: chat.config.plan_mode_reasoning_effort.clone(),
        status_surface_overrides: StatusSurfaceOverrides::default(),
        task_running: true,
        agent_turn_running: true,
        input_turn_id: None,
    };
    chat.restore_thread_input_state(
        Some(input_state.clone()),
        ThreadInputStateRestoreMode {
            preserve_in_flight_turn: true,
        },
    );

    assert!(chat.turn_lifecycle.agent_turn_running);
    assert!(chat.turn_lifecycle.sleep_inhibitor.is_turn_running());
    assert!(chat.bottom_pane.is_task_running());
    assert!(chat.input_queue.user_turn_pending_start);
    assert!(chat.input_queue.submit_pending_steers_after_interrupt);
    let captured_input_state = chat
        .capture_thread_input_state()
        .expect("thread input state");
    assert!(captured_input_state.submit_pending_steers_after_interrupt);
    assert_eq!(
        captured_input_state.safety_buffering_prompt,
        Some(UserMessage::from("buffered prompt"))
    );
    assert_eq!(chat.input_queue.pending_steers.len(), 1);
    assert_eq!(
        chat.safety_buffering_prompt,
        Some(UserMessage::from("buffered prompt"))
    );

    chat.pause_for_disconnect();
    chat.handle_restricted_key(
        KeyEvent::new(KeyCode::Up, KeyModifiers::ALT),
        RestrictedInputMode::Disconnected,
    );
    assert!(!chat.has_queued_follow_up_messages());
    // Editing the last queued draft must not release the uncertain steer for replay.
    assert_eq!(chat.input_queue.pending_steers.len(), 1);
    assert!(chat.input_queue.suppress_queue_autosend);
    chat.handle_restricted_key(
        KeyEvent::new(KeyCode::Up, KeyModifiers::ALT),
        RestrictedInputMode::Disconnected,
    );
    assert_eq!(
        chat.composer_text_with_pending(),
        "submitted history\nqueued history"
    );
    assert!(chat.input_queue.pending_steers.is_empty());
    assert!(!chat.capture_thread_input_state().unwrap().recovered_queue);
    assert_no_submit_op(&mut op_rx);
    chat.set_queue_autosend_suppressed(/*suppressed*/ false);

    chat.restore_thread_input_state(
        Some(input_state),
        ThreadInputStateRestoreMode {
            preserve_in_flight_turn: false,
        },
    );

    assert!(!chat.turn_lifecycle.agent_turn_running);
    assert!(!chat.turn_lifecycle.sleep_inhibitor.is_turn_running());
    assert!(!chat.bottom_pane.is_task_running());
    assert!(!chat.input_queue.user_turn_pending_start);
    assert!(!chat.input_queue.submit_pending_steers_after_interrupt);
    assert!(chat.input_queue.pending_steers.is_empty());
    assert_eq!(chat.bottom_pane.composer_text(), "composer draft");
    assert_eq!(
        chat.safety_buffering_prompt,
        Some(UserMessage::from("buffered prompt"))
    );
    assert_eq!(
        chat.queued_user_message_texts(),
        vec!["submitted to the interrupted turn", "already queued"]
    );
    assert_eq!(
        chat.input_queue.queued_user_message_history_records,
        VecDeque::from([pending_history, queued_history])
    );
    assert!(chat.maybe_send_next_queued_input());
    assert_matches!(next_submit_op(&mut op_rx), Op::UserTurn { .. });
    assert_eq!(chat.queued_user_message_texts(), vec!["already queued"]);

    chat.restore_thread_input_state(
        /*input_state*/ None,
        ThreadInputStateRestoreMode {
            preserve_in_flight_turn: true,
        },
    );

    assert!(!chat.turn_lifecycle.agent_turn_running);
    assert!(!chat.turn_lifecycle.sleep_inhibitor.is_turn_running());
    assert!(!chat.bottom_pane.is_task_running());
    assert_eq!(chat.safety_buffering_prompt, None);
}

#[tokio::test]
async fn default_shortcuts_edit_most_recent_queued_message() {
    for key in [
        KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
        KeyEvent::new(KeyCode::Up, KeyModifiers::ALT),
    ] {
        let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.bottom_pane.set_task_running(/*running*/ true);
        for message in ["first queued", "second queued"] {
            chat.input_queue
                .queued_user_messages
                .push_back(UserMessage::from(message.to_string()).into());
        }
        chat.refresh_pending_input_preview();

        chat.handle_key_event(key);

        assert_eq!(chat.bottom_pane.composer_text(), "second queued");
        assert_eq!(chat.queued_user_message_texts(), vec!["first queued"]);
    }
}

#[tokio::test]
async fn unbound_queued_message_edit_does_not_fall_back_to_alt_up() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut config = codex_config::types::TuiKeymap::default();
    config.chat.edit_queued_message = Some(codex_config::types::KeybindingsSpec::Many(Vec::new()));
    let keymap = RuntimeKeymap::from_config(&config).expect("valid unbound queued edit");
    chat.apply_keymap_update(config, &keymap);
    chat.bottom_pane.set_task_running(/*running*/ true);
    chat.input_queue
        .queued_user_messages
        .push_back(UserMessage::from("queued".to_string()).into());
    chat.refresh_pending_input_preview();

    assert!(!render_bottom_popup(&chat, /*width*/ 100).contains("edit last queued message"));
    chat.handle_key_event(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
    chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));

    assert!(chat.bottom_pane.composer_text().is_empty());
    assert_eq!(chat.input_queue.queued_user_messages.len(), 1);
}

#[tokio::test]
async fn queued_message_edit_hint_displays_configured_chords() {
    use codex_config::types::KeybindingSpec;
    use codex_config::types::KeybindingsSpec;
    use codex_config::types::TuiKeymap;

    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut config = TuiKeymap::default();
    config.chat.edit_queued_message = Some(KeybindingsSpec::One(KeybindingSpec(
        "ctrl-x up".to_string(),
    )));
    let keymap = RuntimeKeymap::from_config(&config).expect("valid queued edit chord");
    chat.apply_keymap_update(config, &keymap);
    chat.input_queue
        .queued_user_messages
        .push_back(UserMessage::from("queued".to_string()).into());
    chat.refresh_pending_input_preview();

    let hint = crate::key_hint::ShortcutHint::Chord {
        prefix: crate::key_hint::ctrl(KeyCode::Char('x')),
        completion: crate::key_hint::plain(KeyCode::Up),
    };
    assert!(render_bottom_popup(&chat, /*width*/ 100).contains(&format!(
        "{} edit last queued message",
        hint.display_label()
    )));
}

/// Pressing Up to recall the most recent history entry and immediately queuing
/// it while a task is running should always enqueue the same text, even when it
/// is queued repeatedly.
#[tokio::test]
async fn enqueueing_history_prompt_multiple_times_is_stable() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());

    // Submit an initial prompt to seed history.
    chat.bottom_pane
        .set_composer_text("repeat me".to_string(), Vec::new(), Vec::new());
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    // Simulate an active task so further submissions are queued.
    chat.bottom_pane.set_task_running(/*running*/ true);

    for _ in 0..3 {
        // Recall the prompt from history and ensure it is what we expect.
        chat.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(chat.bottom_pane.composer_text(), "repeat me");

        // Queue the prompt while the task is running.
        chat.handle_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    }

    assert_eq!(chat.input_queue.queued_user_messages.len(), 3);
    for message in chat.input_queue.queued_user_messages.iter() {
        assert_eq!(message.text, "repeat me");
    }
}

#[tokio::test]
async fn submit_user_message_ignores_inaccessible_app_mentions_from_bindings() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    set_chatgpt_auth(&mut chat);
    chat.config
        .features
        .enable(Feature::Apps)
        .expect("test config should allow feature update");

    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: vec![AppInfo {
                id: "arabica_uae".to_string(),
                name: "% Arabica UAE".to_string(),
                description: Some("Directory-only app".to_string()),
                logo_url: None,
                logo_url_dark: None,
                icon_assets: None,
                icon_dark_assets: None,
                distribution_channel: None,
                branding: None,
                app_metadata: None,
                labels: None,
                install_url: Some("https://example.test/arabica".to_string()),
                is_accessible: false,
                is_enabled: true,
                plugin_display_names: Vec::new(),
            }],
        }),
        /*is_final*/ false,
    );

    chat.submit_user_message(UserMessage {
        text: "$arabica-uae".to_string(),
        local_images: Vec::new(),
        remote_image_urls: Vec::new(),
        text_elements: Vec::new(),
        mention_bindings: vec![MentionBinding {
            sigil: '$',
            mention: "arabica-uae".to_string(),
            path: "app://arabica_uae".to_string(),
        }],
    });

    let items = match next_submit_op(&mut op_rx) {
        Op::UserTurn { items, .. } => items,
        other => panic!("expected Op::UserTurn, got {other:?}"),
    };
    assert_eq!(
        items,
        vec![UserInput::Text {
            text: "$arabica-uae".to_string(),
            text_elements: Vec::new(),
        }]
    );
}

#[test]
fn user_message_display_from_inputs_matches_flattened_user_message_shape() {
    let local_image = PathBuf::from("/tmp/local.png");
    let rendered = ChatWidget::user_message_display_from_inputs(&[
        UserInput::Text {
            text: "hello ".to_string(),
            text_elements: vec![TextElement::new((0..5).into(), /*placeholder*/ None).into()],
        },
        UserInput::Image {
            image: ImageReference::Inline {
                url: Arc::from("https://example.com/remote.png"),
            },
            detail: None,
        },
        UserInput::LocalImage {
            path: local_image.clone(),
            detail: None,
        },
        UserInput::Skill {
            name: "demo".to_string(),
            path: PathBuf::from("/tmp/skill/SKILL.md"),
        },
        UserInput::Mention {
            name: "repo".to_string(),
            path: "app://repo".to_string(),
        },
        UserInput::Text {
            text: "world".to_string(),
            text_elements: vec![TextElement::new((0..5).into(), Some("planet".to_string())).into()],
        },
    ]);

    assert_eq!(
        rendered,
        ChatWidget::user_message_display_from_parts(
            "hello world".to_string(),
            vec![
                TextElement::new((0..5).into(), Some("hello".to_string())),
                TextElement::new((6..11).into(), Some("planet".to_string())),
            ],
            vec![local_image],
            vec![Arc::from("https://example.com/remote.png")],
        )
    );
}

#[test]
fn user_message_display_from_inputs_hides_prompt_context() {
    let raw_message = "# Context from my IDE setup:\n\n## Active file: src/lib.rs\n\n## My request for Codex:\nAsk $figma";
    let mention_start = raw_message.find("$figma").expect("mention in raw message");
    let rendered = ChatWidget::user_message_display_from_inputs(&[UserInput::Text {
        text: raw_message.to_string(),
        text_elements: vec![
            TextElement::new(
                (mention_start..mention_start + "$figma".len()).into(),
                Some("$figma".to_string()),
            )
            .into(),
        ],
    }]);

    assert_eq!(
        rendered,
        ChatWidget::user_message_display_from_parts(
            "Ask $figma".to_string(),
            vec![TextElement::new((4..10).into(), Some("$figma".to_string()))],
            Vec::new(),
            Vec::new(),
        )
    );
}

#[test]
fn task_and_plugin_mentions_with_same_name_keep_prompt_order() {
    let task = "[@same](thread://task-123)";
    let items = [
        UserInput::Text {
            text: format!("{task} @same"),
            text_elements: [0..task.len(), task.len() + 1..task.len() + 6]
                .into_iter()
                .map(|range| TextElement::new(range.into(), Some("@same".to_string())).into())
                .collect(),
        },
        UserInput::Mention {
            name: "same".to_string(),
            path: "plugin://same@test".to_string(),
        },
    ];

    assert_eq!(
        mention_bindings_from_user_inputs(&items),
        ["thread://task-123", "plugin://same@test"].map(|path| MentionBinding {
            sigil: '@',
            mention: "same".to_string(),
            path: path.to_string(),
        })
    );

    let split_items = [
        UserInput::Text {
            text: format!("Task {task} "),
            text_elements: vec![
                TextElement::new((5..5 + task.len()).into(), Some("@same".to_string())).into(),
            ],
        },
        UserInput::Text {
            text: "@same".to_string(),
            text_elements: vec![TextElement::new((0..5).into(), Some("@same".to_string())).into()],
        },
        items[1].clone(),
    ];
    assert_eq!(
        mention_bindings_from_user_inputs(&split_items),
        mention_bindings_from_user_inputs(&items)
    );

    // A recalled Cloud link is plain text, even alongside an identical local label.
    let cloud = "[@same](thread://cloud/task-456)";
    let replay = [UserInput::Text {
        text: format!("{cloud} {task}"),
        text_elements: [
            0..cloud.len(),
            cloud.len() + 1..cloud.len() + 1 + task.len(),
        ]
        .map(|range| TextElement::new(range.into(), Some("@same".into())).into())
        .into(),
    }];
    assert_eq!(
        ChatWidget::user_message_display_from_inputs(&replay).message,
        "@same @same"
    );
    assert_eq!(
        recalled_mentions(&replay),
        (
            vec![MentionBinding {
                sigil: '@',
                mention: "same".into(),
                path: "thread://task-123".into(),
            }],
            vec![TextElement::new((6..11).into(), Some("@same".into()))],
        )
    );

    // Either old selection could have lost its ID. Only the explicit link is unambiguous.
    let linked = "[@same](plugin://other@test)";
    let ambiguous = [
        UserInput::Text {
            text: format!("@same @same {linked}"),
            text_elements: [0..5, 6..11, 12..12 + linked.len()]
                .map(|range| TextElement::new(range.into(), Some("@same".into())).into())
                .into(),
        },
        items[1].clone(),
    ];
    assert_eq!(
        recalled_mentions(&ambiguous),
        (
            vec![MentionBinding {
                sigil: '@',
                mention: "same".into(),
                path: "plugin://other@test".into(),
            }],
            vec![TextElement::new((12..17).into(), Some("@same".into()))],
        )
    );

    let prefix = "Context mentions @second.\n## My request for Codex:\n";
    let task2 = "[@same](thread://task-456)";
    let plugin = "[@same](plugin://plugins~Plugin_same)";
    let task_start = prefix.len();
    let task2_start = task_start + task.len() + 1;
    let plugin_start = task2_start + task2.len() + 1;
    let mut linked_items = vec![UserInput::Text {
        text: format!("{prefix}{task} {task2} {plugin} $same @second"),
        text_elements: [
            task_start..task_start + task.len(),
            task2_start..task2_start + task2.len(),
            plugin_start..plugin_start + plugin.len(),
        ]
        .into_iter()
        .map(|range| TextElement::new(range.into(), Some("@same".into())).into())
        .collect(),
    }];
    linked_items.extend(["same", "second"].map(|name| UserInput::Mention {
        name: name.into(),
        path: format!("plugin://plugins~Plugin_{name}"),
    }));
    assert_eq!(
        mention_bindings_from_user_inputs(&linked_items),
        [
            ('@', "same", "thread://task-123"),
            ('@', "same", "thread://task-456"),
            ('@', "same", "plugin://plugins~Plugin_same"),
            ('$', "same", "plugin://plugins~Plugin_same"),
            ('@', "second", "plugin://plugins~Plugin_second"),
        ]
        .map(|(sigil, mention, path)| MentionBinding {
            sigil,
            mention: mention.into(),
            path: path.into()
        })
    );
}

#[tokio::test]
async fn task_mention_submission_and_transcript_preserve_the_visible_title() {
    use crate::ThreadParamsMode;
    let mut local_transcript = None;
    let local = "thread://task-123";
    let cloud = "thread://cloud/task-123";
    for (mode, local_tools, provider, path, supported) in [
        (ThreadParamsMode::Embedded, false, "openai", local, false),
        (ThreadParamsMode::Embedded, true, "ollama", local, true),
        (ThreadParamsMode::Embedded, true, "openai", cloud, true),
        (ThreadParamsMode::Embedded, true, "ollama", cloud, false),
        (ThreadParamsMode::Cloud, false, "hosted", cloud, true),
        (ThreadParamsMode::Cloud, false, "hosted", local, false),
        (ThreadParamsMode::Remote, true, "openai", cloud, false),
    ] {
        let (mut chat, mut events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        chat.thread_params_mode = mode;
        chat.config.model_provider_id = provider.into();
        chat.set_task_mentions_enabled(local_tools);
        let title = "Review database migration";
        chat.submit_user_message(UserMessage {
            text: format!("Inspect @{title}"),
            local_images: Vec::new(),
            remote_image_urls: Vec::new(),
            text_elements: vec![TextElement::new(
                ("Inspect ".len().."Inspect @".len() + title.len()).into(),
                Some(format!("@{title}")),
            )],
            mention_bindings: vec![MentionBinding {
                sigil: '@',
                mention: title.to_string(),
                path: path.to_string(),
            }],
        });

        let Op::UserTurn { items, .. } = next_submit_op(&mut ops) else {
            panic!("expected user turn");
        };
        if !supported {
            assert!(matches!(items.as_slice(), [UserInput::Text { text, .. }]
                if text == "Inspect @Review database migration"));
            continue;
        }
        assert!(matches!(items.as_slice(), [UserInput::Text { text, .. }]
            if text.contains("MUST call `read_thread`")
                && text.contains("\"threadId\":\"task-123\"")
                && text.ends_with(&format!("Inspect [@Review database migration]({path})"))));
        assert_eq!(
            mention_bindings_from_user_inputs(&items),
            if path == cloud {
                Vec::new()
            } else {
                vec![MentionBinding {
                    sigil: '@',
                    mention: title.to_string(),
                    path: path.to_string(),
                }]
            }
        );
        complete_user_message_for_inputs(&mut chat, "user-task-reference", items);
        let rendered = drain_insert_history(&mut events)
            .into_iter()
            .flatten()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        if path == cloud {
            assert_eq!(Some(rendered), local_transcript);
        } else {
            assert_chatwidget_snapshot!("task_mention_transcript", rendered);
            local_transcript = Some(rendered);
        }
    }
}

#[tokio::test]
async fn switching_task_hosts_keeps_only_the_supported_reference_at_its_original_position() {
    use crate::ThreadParamsMode;
    let cloud_id = ThreadId::new();
    let cloud = format!("thread://cloud/{cloud_id}");
    let local = "thread://selected";
    let nested = "Review [@Match](plugin://match@local) and [@Plan](thread://plan)";
    for (mode, title, first, second, expected) in [
        (
            ThreadParamsMode::Cloud,
            "Match",
            local,
            cloud.as_str(),
            format!("Ignore @Match and summarize [@Match]({cloud})"),
        ),
        (
            ThreadParamsMode::Embedded,
            "Match",
            cloud.as_str(),
            local,
            format!("Ignore @Match and summarize [@Match]({local})"),
        ),
        (
            ThreadParamsMode::Embedded,
            nested,
            cloud.as_str(),
            local,
            format!(
                "Ignore @Review ［@Match]（plugin://match@local) and ［@Plan]（thread://plan) and summarize [@Match]({local})"
            ),
        ),
    ] {
        let (mut chat, mut events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        chat.thread_params_mode = mode;
        chat.config.model_provider_id = "ollama".into();
        chat.set_task_mentions_enabled(/*task_tools_available*/ true);
        let text = format!("Ignore @{title} and summarize @Match");
        let last = text.len() - "@Match".len();
        chat.submit_user_message(UserMessage {
            text_elements: vec![
                TextElement::new(
                    ("Ignore ".len().."Ignore @".len() + title.len()).into(),
                    Some(format!("@{title}")),
                ),
                TextElement::new((last..text.len()).into(), Some("@Match".into())),
            ],
            mention_bindings: [(title, first), ("Match", second)]
                .into_iter()
                .map(|(name, path)| MentionBinding {
                    sigil: '@',
                    mention: name.into(),
                    path: path.into(),
                })
                .collect(),
            ..UserMessage::from(text.clone())
        });
        let Op::UserTurn {
            items,
            selected_cloud_threads,
            ..
        } = next_submit_op(&mut ops)
        else {
            panic!("expected user turn");
        };
        let [
            UserInput::Text {
                text: wire,
                text_elements,
            },
        ] = items.as_slice()
        else {
            panic!("expected only a text input");
        };
        assert!(wire.ends_with(&expected), "{wire}");
        assert!(
            codex_skills::extract_tool_mentions_with_sigil(wire, '@')
                .paths()
                .all(|path| !path.starts_with("plugin://"))
        );
        let [element] = text_elements.as_slice() else {
            panic!("expected only the supported reference");
        };
        assert_eq!(
            &wire[element.byte_range.start..element.byte_range.end],
            format!("[@Match]({second})")
        );
        let saved = std::iter::from_fn(|| events.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::AppendMessageHistoryEntry { text, .. } => Some(text),
                _ => None,
            })
            .unwrap();
        let history = crate::mention_codec::decode_history_mentions_with_at_mentions(
            &saved, /*at_mentions_enabled*/ true,
        );
        if mode == ThreadParamsMode::Cloud {
            assert_eq!(selected_cloud_threads, [cloud_id]);
            assert_eq!(saved, text);
            assert!(history.mentions.is_empty());
        } else {
            assert!(selected_cloud_threads.is_empty());
            assert_eq!(saved, expected);
            assert_eq!(
                history.mentions,
                [LinkedMention {
                    sigil: '@',
                    mention: "Match".into(),
                    path: local.into()
                }]
            );
        }
    }
}

#[tokio::test]
async fn committed_user_message_with_hidden_prompt_context_renders_local_images() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let local_image = PathBuf::from("/tmp/context-image.png");
    let raw_message =
        "# Context from my IDE setup:\n\n## Active file: src/lib.rs\n\n## My request for Codex:\n";

    complete_user_message_for_inputs(
        &mut chat,
        "user-1",
        vec![
            UserInput::Text {
                text: raw_message.to_string(),
                text_elements: Vec::new(),
            },
            UserInput::LocalImage {
                path: local_image.clone(),
                detail: None,
            },
        ],
    );

    let mut user_cell = None;
    while let Ok(event) = rx.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = event
            && let Some(cell) = cell.as_any().downcast_ref::<UserHistoryCell>()
        {
            user_cell = Some((cell.message.clone(), cell.local_image_paths.clone()));
            break;
        }
    }

    let (message, local_images) = user_cell.expect("expected user history cell");
    assert_eq!(message, "");
    assert_eq!(local_images, vec![local_image]);
}

#[tokio::test]
async fn interrupt_restores_queued_messages_into_composer() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    // Simulate a running task to enable queuing of user inputs.
    chat.bottom_pane.set_task_running(/*running*/ true);

    // Queue two user messages while the task is running.
    chat.input_queue
        .queued_user_messages
        .push_back(UserMessage::from("first queued".to_string()).into());
    chat.input_queue
        .queued_user_messages
        .push_back(UserMessage::from("second queued".to_string()).into());
    chat.input_queue.recovered_queue = true;
    chat.refresh_pending_input_preview();

    // Deliver an interrupted turn notification as if Esc was pressed.
    handle_turn_interrupted(&mut chat, "turn-1");

    // Composer should now contain the queued messages joined by newlines, in order.
    assert_eq!(
        chat.bottom_pane.composer_text(),
        "first queued\nsecond queued"
    );

    // Queue should be cleared and no new user input should have been auto-submitted.
    assert!(chat.input_queue.queued_user_messages.is_empty());
    assert!(!chat.input_queue.recovered_queue);
    assert!(
        op_rx.try_recv().is_err(),
        "unexpected outbound op after interrupt"
    );

    // Drain rx to avoid unused warnings.
    let _ = drain_insert_history(&mut rx);
}

#[tokio::test]
async fn interrupt_prepends_queued_messages_before_existing_composer_text() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.bottom_pane.set_task_running(/*running*/ true);
    chat.bottom_pane
        .set_composer_text("current draft".to_string(), Vec::new(), Vec::new());

    chat.input_queue
        .queued_user_messages
        .push_back(UserMessage::from("first queued".to_string()).into());
    chat.input_queue
        .queued_user_messages
        .push_back(UserMessage::from("second queued".to_string()).into());
    chat.refresh_pending_input_preview();

    handle_turn_interrupted(&mut chat, "turn-1");

    assert_eq!(
        chat.bottom_pane.composer_text(),
        "first queued\nsecond queued\ncurrent draft"
    );
    assert!(chat.input_queue.queued_user_messages.is_empty());
    assert!(
        op_rx.try_recv().is_err(),
        "unexpected outbound op after interrupt"
    );

    let _ = drain_insert_history(&mut rx);
}

#[tokio::test]
async fn reconnect_resumes_unsent_input_and_reconciles_confirmed_submissions() {
    for pending_start in [false, true] {
        let (mut chat, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        if pending_start {
            chat.prepare_safety_recourse_rewrite("first message")
                .unwrap();
        } else {
            handle_turn_started(&mut chat, "turn-1");
            chat.submit_user_message("first message".into());
        }
        let client_id = if pending_start {
            chat.input_queue
                .pending_user_message_client_id
                .clone()
                .unwrap()
        } else {
            chat.input_queue.pending_steers[0].client_id.clone()
        };
        chat.input_queue
            .queued_user_messages
            .push_back(UserMessage::from("follow-up").into());
        chat.pause_for_disconnect();
        let mut input = chat.capture_thread_input_state();
        let saved_source = input.as_ref().unwrap().safety_buffering_source;
        assert_eq!(saved_source, UserMessageSource::Prompt);
        if !pending_start {
            let mut running_input = input.clone().unwrap();
            running_input.reconcile_confirmed_messages(std::slice::from_ref(&client_id));
            let (mut restored, _rx, mut ops) =
                make_chatwidget_manual(/*model_override*/ None).await;
            restored.restore_thread_input_state(
                Some(running_input),
                ThreadInputStateRestoreMode {
                    preserve_in_flight_turn: true,
                },
            );
            assert!(restored.turn_lifecycle.agent_turn_running);
            assert!(restored.input_queue.pending_steers.is_empty());
            assert!(!restored.input_queue.submit_pending_steers_after_interrupt);
            restored.on_interrupted_turn(TurnAbortReason::Interrupted);
            assert_no_submit_op(&mut ops);
        }
        // Missing history and unrelated receipts never authorize resubmitting uncertain input.
        // Each pass restores state captured from the prior pass, so an exact receipt discovered
        // on a later resume still releases the ordinary follow-up exactly once.
        for ids in [
            vec![],
            vec!["different-submission".into()],
            vec![client_id.clone()],
        ] {
            let confirmed = ids.contains(&client_id);
            input.as_mut().unwrap().reconnect_pending = true;
            let (mut restored, mut rx, mut ops) =
                make_chatwidget_manual(/*model_override*/ None).await;
            restored.thread_id = Some(ThreadId::new());
            if confirmed && pending_start {
                // A fresh steer submitted during recovery must remain uncertain after navigation.
                let steer = pending_steer("later steer");
                let later_id = steer.client_id.clone();
                input.as_mut().unwrap().pending_steers.push_back(steer);
                input.as_mut().unwrap().reconnect_pending = false;
                restored.restore_reconnected_input(input, &[]);
                for (text, id) in [("first message", &client_id), ("later steer", &later_id)] {
                    assert_no_submit_op(&mut ops);
                    restored.on_committed_user_message(
                        &[UserInput::Text {
                            text: text.into(),
                            text_elements: Vec::new(),
                        }],
                        Some(id),
                        /*from_replay*/ false,
                        "turn-1",
                    );
                }
            } else {
                restored.restore_reconnected_input(input, &ids);
                assert_eq!(restored.maybe_send_next_queued_input(), confirmed);
            }
            if confirmed {
                assert_matches!(next_submit_op(&mut ops), Op::UserTurn { items, .. }
                if items == vec![UserInput::Text {
                    text: "follow-up".into(),
                    text_elements: Vec::new(),
                }]);
                assert!(!restored.has_queued_follow_up_messages());
            } else {
                assert_eq!(
                    restored.queued_user_message_texts(),
                    vec!["first message", "follow-up"]
                );
                assert_no_submit_op(&mut ops);
                let notice = drain_insert_history(&mut rx)
                    .into_iter()
                    .flatten()
                    .map(|line| line.to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                insta::allow_duplicates! {
                    assert_snapshot!(notice, @"• Couldn't confirm whether “first message” was sent. It hasn't been resent.");
                }
            }
            input = restored.capture_thread_input_state();
        }
    }
}

#[tokio::test]
async fn reconnect_keeps_queue_paused_after_pending_compact() {
    let (mut chat, _rx, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.prepare_local_op_submission(&AppCommand::Compact);
    chat.queue_user_message("follow-up".into());
    chat.pause_for_disconnect();
    let mut input = chat.capture_thread_input_state();
    input.as_mut().unwrap().reconnect_pending = true;
    chat.restore_reconnected_input(input, &[]);
    chat.set_queue_autosend_suppressed(/*suppressed*/ false);

    assert!(!chat.maybe_send_next_queued_input());
    assert_eq!(chat.queued_user_message_texts(), vec!["follow-up"]);
    assert_no_submit_op(&mut ops);
}

#[tokio::test(flavor = "multi_thread")]
async fn image_submission_is_portable_for_new_turns_and_steers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("image.png");
    // Transport must not apply the helper's default 2048-pixel resize policy.
    let pixels = image::RgbImage::from_pixel(
        /*width*/ 3000,
        /*height*/ 2,
        image::Rgb([12, 34, 56]),
    );
    pixels.save(&path).unwrap();
    let placeholder = "[Image #1]";
    let message = UserMessage {
        local_images: vec![LocalImageAttachment {
            placeholder: placeholder.into(),
            path,
        }],
        text_elements: vec![TextElement::new(
            (0..placeholder.len()).into(),
            Some(placeholder.into()),
        )],
        ..UserMessage::from("[Image #1] describe")
    };
    for running in [false, true] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        chat.replay_backend_thread_turns(
            Vec::new(),
            ReplayKind::ThreadSnapshot,
            &crate::AppServerTarget::Cloud,
        );
        chat.snapshot_local_images = true;
        chat.codex_op_target = CodexOpTarget::AppEvent;
        // Repeated identical submissions each render once, across supported receipt shapes.
        for (echo_client_id, omit_media) in [(false, false), (true, false), (true, true)] {
            let mut message = message.clone();
            if omit_media {
                message.text.push_str("\u{1b}[31m");
            }
            if running {
                handle_turn_started(&mut chat, "turn");
            }
            assert!(
                chat.submit_user_message_with_shell_escape_policy(
                    message,
                    ShellEscapePolicy::Disallow
                )
                .is_none()
            );
            let mut rendered = Vec::new();
            let (items, client_user_message_id) = loop {
                match rx.recv().await.unwrap() {
                    AppEvent::ImagesPrepared(id) => chat.on_images_prepared(id),
                    AppEvent::InsertHistoryCell(cell) => {
                        rendered.push(cell.display_lines(/*width*/ 80))
                    }
                    AppEvent::CodexOp(AppCommand::UserTurn {
                        items,
                        client_user_message_id,
                        ..
                    }) => {
                        break (items, client_user_message_id);
                    }
                    _ => {}
                }
            };
            let [
                UserInput::Image {
                    image: ImageReference::Inline { url },
                    detail,
                },
                UserInput::Text { .. },
            ] = items.as_slice()
            else {
                panic!("local image must be portable on the wire");
            };
            let (_, encoded) = url.split_once(";base64,").unwrap();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap();
            assert_eq!(
                (image::load_from_memory(&bytes).unwrap().to_rgb8(), detail),
                (pixels.clone(), &None)
            );
            let mut receipt = items.clone();
            if omit_media {
                receipt.retain(|item| !matches!(item, UserInput::Image { .. }));
            }
            chat.replay_cloud_recovery(
                vec![Turn {
                    id: "turn".into(),
                    client_turn_id: None,
                    root_turn_id: None,
                    items_view: codex_app_server_protocol::TurnItemsView::Full,
                    items: vec![codex_app_server_protocol::ThreadItem::untimed(
                        ThreadItemPayload::UserMessage {
                            id: format!("recovered-{client_user_message_id}"),
                            client_id: echo_client_id.then(|| client_user_message_id.clone()),
                            content: receipt.clone(),
                        },
                    )],
                    status: TurnStatus::Completed,
                    error: None,
                    started_at: None,
                    completed_at: None,
                    duration_ms: None,
                }],
                Some("turn"),
                &Default::default(),
                &Default::default(),
                /*active_turn*/ None,
            );
            for _ in 0..2 {
                chat.on_committed_user_message(
                    &receipt,
                    echo_client_id.then_some(client_user_message_id.as_str()),
                    /*from_replay*/ false,
                    "turn",
                );
            }
            while let Ok(event) = rx.try_recv() {
                if let AppEvent::InsertHistoryCell(cell)
                | AppEvent::InsertRecoveredHistoryCell { cell, .. } = event
                {
                    rendered.push(cell.display_lines(/*width*/ 80));
                }
            }
            assert_eq!(rendered.len(), 1);
            assert_chatwidget_snapshot!(
                "portable_image_echo_renders_once",
                lines_to_single_string(&rendered[0])
            );
            assert!(chat.input_queue.pending_steers.is_empty());
            chat.on_committed_user_message(
                &items,
                Some(&client_user_message_id),
                /*from_replay*/ true,
                "turn",
            );
            let replayed = drain_insert_history(&mut rx);
            assert_eq!(replayed, rendered);
            handle_turn_completed(&mut chat, "turn", /*duration_ms*/ None);
            drain_insert_history(&mut rx);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn image_preparation_failure_restores_full_input_without_submitting() {
    for (running, oversized) in [(false, false), (true, false), (false, true)] {
        let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        chat.snapshot_local_images = true;
        if running {
            handle_turn_started(&mut chat, "turn");
            chat.input_queue
                .pending_steers
                .push_back(pending_steer("already sent"));
            chat.input_queue
                .queued_user_messages
                .push_back(UserMessage::from("follow-up").into());
        }
        let pending_steers = chat.input_queue.pending_steers.clone();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("removed.png");
        let pixels = image::RgbImage::new(/*width*/ 2, /*height*/ 2);
        pixels.save(&path).unwrap();
        chat.set_remote_image_urls(vec!["https://example.com/remote.png".into()]);
        chat.bottom_pane.attach_images([path.clone()]);
        chat.handle_paste(" describe $file".into());
        chat.bottom_pane.set_composer_text_with_mention_bindings(
            chat.bottom_pane.composer_text(),
            chat.bottom_pane.composer_text_elements(),
            vec![path.clone()],
            vec![MentionBinding {
                sigil: '$',
                mention: "file".into(),
                path: "/tmp/skills/file/SKILL.md".into(),
            }],
            CommandPrefixHandling::default(),
        );
        let draft = chat.bottom_pane.composer_draft_snapshot();
        if oversized {
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_len(25 * 1024 * 1024)
                .unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
        chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        while let Some(event) = rx.recv().await {
            if let AppEvent::ImagesPrepared(id) = event {
                chat.on_images_prepared(id);
                break;
            }
        }
        assert!(
            op_rx.try_recv().is_err(),
            "preparation failure must not emit an operation"
        );
        let restored = chat.bottom_pane.composer_draft_snapshot();
        assert_eq!(
            (
                restored.text,
                restored.text_elements,
                restored.local_images,
                restored.remote_image_urls,
                restored.mention_bindings
            ),
            (
                draft.text,
                draft.text_elements,
                draft.local_images,
                draft.remote_image_urls,
                draft.mention_bindings
            ),
        );
        assert_eq!(chat.turn_lifecycle.agent_turn_running, running);
        assert!(!chat.input_queue.user_turn_pending_start);
        assert_eq!(chat.input_queue.pending_steers, pending_steers);
        assert!(drain_insert_history(&mut rx).iter().flatten().any(|line| {
            line.to_string().contains(if oversized {
                "32 MiB"
            } else {
                "Failed to prepare image:"
            })
        }));
        if !running {
            assert_chatwidget_snapshot!(
                "image_preparation_restored_input",
                normalize_snapshot_paths(render_bottom_popup(&chat, /*width*/ 80))
            );
        }
        if running {
            // A transport recovery must preserve the pause for the failed image draft.
            chat.pause_for_disconnect();
            let mut input = chat.capture_thread_input_state();
            input.as_mut().unwrap().reconnect_pending = true;
            chat.restore_reconnected_input(input, &[pending_steers[0].client_id.clone()]);
            chat.on_committed_user_message(
                &[UserInput::Text {
                    text: "already sent".into(),
                    text_elements: Vec::new(),
                }],
                Some(&pending_steers[0].client_id),
                /*from_replay*/ false,
                "turn",
            );
            chat.input_queue.suppress_queue_autosend = false;
            handle_turn_completed(&mut chat, "turn", /*duration_ms*/ None);
            assert_eq!(chat.queued_user_message_texts(), vec!["follow-up"]);
            assert_no_submit_op(&mut op_rx);
        }
        pixels.save(&path).unwrap();
        chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        while let Some(event) = rx.recv().await {
            if let AppEvent::ImagesPrepared(id) = event {
                chat.on_images_prepared(id);
                break;
            }
        }
        assert_matches!(next_submit_op(&mut op_rx), Op::UserTurn { .. });
    }
}

#[test]
fn image_preparation_keeps_input_responsive_and_preserves_pending_input() {
    for scenario in [
        "thread_switch",
        "rate_limit_recovery",
        "cloud_loss",
        "model_change",
        "disconnect",
        "interrupt",
        "parent_owned",
        "external_writer",
        "escape",
        "ctrl_c",
    ] {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(/*val*/ 1)
            .build()
            .unwrap()
            .block_on(async {
                let (mut chat, mut rx, mut ops) =
                    make_chatwidget_manual(/*model_override*/ None).await;
                chat.thread_id = Some(ThreadId::new());
                chat.snapshot_local_images = true;
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("image.png");
                image::RgbImage::new(/*width*/ 2, /*height*/ 2)
                    .save(&path)
                    .unwrap();
                let message = UserMessage {
                    local_images: vec![LocalImageAttachment {
                        placeholder: "[Image #1]".into(),
                        path,
                    }],
                    ..UserMessage::from("describe")
                };
                // Occupy the worker so submission and input handling must return before decoding starts.
                let (release, held) = std::sync::mpsc::channel::<()>();
                let (started, ready) = tokio::sync::oneshot::channel();
                let worker = tokio::task::spawn_blocking(move || {
                    started.send(()).unwrap();
                    let _ = held.recv();
                });
                ready.await.unwrap();
                chat.submit_user_message(message.clone());
                chat.handle_key_event(KeyEvent::from(KeyCode::Char('x')));
                chat.handle_key_event(KeyEvent::from(KeyCode::Right));
                chat.pre_draw_tick();
                assert_eq!(chat.bottom_pane.composer_text(), "x");
                assert_no_submit_op(&mut ops);
                assert_chatwidget_snapshot!(
                    "image_preparation_in_progress",
                    normalize_snapshot_paths(render_bottom_popup(&chat, /*width*/ 80))
                );
                chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
                assert_eq!(chat.input_queue.queued_user_messages.len(), 1);
                assert_no_submit_op(&mut ops);
                drop(release);
                worker.await.unwrap();
                let id = loop {
                    if let AppEvent::ImagesPrepared(id) = rx.recv().await.unwrap() {
                        break id;
                    }
                };
                if matches!(scenario, "rate_limit_recovery" | "cloud_loss") {
                    if scenario == "cloud_loss" {
                        chat.hold_cloud_input();
                    } else {
                        chat.input_queue.rate_limit_recovery_pending = true;
                    }
                    chat.on_images_prepared(id);
                    assert!(!chat.maybe_send_next_queued_input());
                    assert_no_submit_op(&mut ops);
                    std::fs::remove_file(&message.local_images[0].path).unwrap();
                    assert_eq!(
                        chat.input_queue
                            .queued_user_messages
                            .iter()
                            .map(|queued| queued.user_message.clone())
                            .collect::<Vec<_>>(),
                        vec![message, UserMessage::from("x")],
                    );
                    chat.input_queue.rate_limit_recovery_pending = false;
                    chat.thread_stream_disconnected = false;
                    assert!(chat.maybe_send_next_queued_input());
                    assert_matches!(next_submit_op(&mut ops), Op::UserTurn { items, .. }
                        if matches!(items.first(), Some(UserInput::Image { .. })));
                } else if scenario == "model_change" {
                    chat.handle_paste("new draft".into());
                    let mut models = chat.model_catalog.try_list_models().unwrap();
                    for model in &mut models {
                        model
                            .input_modalities
                            .retain(|modality| *modality != InputModality::Image);
                    }
                    set_test_model_catalog(&mut chat, models);
                    chat.on_images_prepared(id);
                    assert_eq!(chat.bottom_pane.composer_text(), "describe\nnew draft");
                } else if scenario == "escape" || scenario == "ctrl_c" {
                    chat.on_task_started();
                    chat.handle_key_event(if scenario == "escape" {
                        KeyEvent::from(KeyCode::Esc)
                    } else {
                        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
                    });
                    next_interrupt_op(&mut ops);
                    if scenario == "escape" {
                        chat.on_interrupted_turn(TurnAbortReason::Interrupted);
                        assert_eq!(chat.bottom_pane.composer_text(), "describe\nx");
                    } else {
                        chat.on_task_complete(
                            /*last_agent_message*/ None, /*completion*/ None,
                            /*from_replay*/ false,
                        );
                        assert_eq!(chat.input_queue.queued_user_messages.len(), 2);
                    }
                    chat.on_images_prepared(id);
                } else if scenario == "parent_owned" || scenario == "external_writer" {
                    chat.codex_op_target = CodexOpTarget::AppEvent;
                    if scenario == "parent_owned" {
                        chat.set_parent_owned_thread();
                    } else {
                        chat.show_external_writer_thread();
                    }
                    assert_eq!(chat.bottom_pane.composer_text(), "describe");
                    chat.on_images_prepared(id);
                    assert!(drain_insert_history(&mut rx).is_empty());
                } else if scenario == "interrupt" {
                    chat.input_queue
                        .pending_steers
                        .push_back(pending_steer("earlier"));
                    chat.on_interrupted_turn(TurnAbortReason::Interrupted);
                    assert_eq!(chat.bottom_pane.composer_text(), "earlier\ndescribe\nx");
                    chat.on_images_prepared(id);
                } else if scenario == "disconnect" {
                    chat.bottom_pane
                        .reset_status_timer(std::time::Duration::from_secs(/*secs*/ 3600));
                    chat.pause_for_disconnect();
                    let reconnecting = render_bottom_popup(&chat, /*width*/ 80);
                    assert!(reconnecting.contains("Reconnecting to server…"));
                    assert!(!reconnecting.contains("1h"));
                    chat.reconnect_failed(/*can_retry*/ true);
                    chat.handle_disconnected_view_key(
                        KeyCode::Esc.into(),
                        /*activation_key*/ None,
                    );
                    assert_eq!(chat.bottom_pane.composer_text(), "describe");
                    assert_eq!(
                        chat.bottom_pane.composer_draft_snapshot().local_images,
                        message.local_images,
                    );
                    assert_chatwidget_snapshot!(
                        "image_preparation_disconnected",
                        normalize_snapshot_paths(render_bottom_popup(&chat, /*width*/ 80))
                            .replace('◦', "•")
                    );
                    chat.on_images_prepared(id);
                } else {
                    // A completion already in flight must not submit to a replacement widget/thread.
                    let saved = chat.capture_thread_input_state().unwrap();
                    assert_eq!(saved.composer.as_ref().unwrap().text, "describe");
                    assert_eq!(saved.composer.as_ref().unwrap().local_images.len(), 1);
                    chat.on_images_prepared(id);
                }
                assert_no_submit_op(&mut ops);
                assert!(chat.pending_image_submission.is_none());
            });
    }
}

#[tokio::test]
async fn archived_view_preserves_pending_steer_when_interrupt_arrives() {
    let (mut chat, _events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");
    let mut steer = pending_steer("pending steer");
    steer.admitted_turn_id = Some("turn-1".into());
    chat.input_queue.pending_steers.push_back(steer.clone());
    chat.input_queue.submit_pending_steers_after_interrupt = true;
    chat.restore_user_message_to_composer("retained draft".into());

    chat.show_read_only_thread(ReadOnlyThread::Archived);
    handle_turn_interrupted(&mut chat, "turn-1");

    let saved = chat.capture_thread_input_state().unwrap();
    assert_eq!(saved.pending_steers, VecDeque::from([steer]));
    assert_eq!(chat.bottom_pane.composer_text(), "retained draft");
    assert_no_submit_op(&mut ops);
}

#[tokio::test]
async fn archived_view_preserves_initial_prompt_and_dismisses_search() {
    for vim in [false, true] {
        let (mut chat, _events, mut ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.initial_user_message = Some("CLI prompt".into());
        chat.restore_user_message_to_composer("typed draft".into());
        chat.bottom_pane.set_vim_enabled(vim);
        chat.handle_key_event(if vim {
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)
        } else {
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)
        });
        assert!(!chat.no_modal_or_popup_active());
        chat.show_read_only_thread(ReadOnlyThread::Archived);
        chat.submit_initial_user_message_if_pending();
        assert!(chat.no_modal_or_popup_active());
        assert_eq!(chat.composer_text_with_pending(), "CLI prompt\ntyped draft");
        assert_no_submit_op(&mut ops);
    }
}

#[tokio::test]
async fn provider_error_recovers_only_the_rejected_steer() {
    let (mut chat, _events, mut operations) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut accepted = pending_steer("Focus on the backend");
    accepted.client_id = "accepted".into();
    let mut rejected = pending_steer("Also add tests");
    rejected.client_id = "rejected".into();
    chat.input_queue
        .pending_steers
        .extend([accepted.clone(), rejected.clone()]);

    chat.show_provider_error(
        codex_app_server_protocol::ModelProviderError::ModelProviderPolicyConflict {
            model_provider: "old-provider".into(),
            required_model_provider: "required-provider".into(),
        },
        Some("rejected"),
    );

    assert_eq!(chat.input_queue.pending_steers, VecDeque::from([accepted]));
    assert_eq!(
        chat.input_queue.rejected_steers_queue,
        VecDeque::from([rejected.user_message])
    );
    assert!(chat.input_queue.suppress_queue_autosend);
    assert!(operations.try_recv().is_err());
}

#[tokio::test]
async fn provider_error_recovers_the_rejected_initial_prompt() {
    let (mut chat, _events, mut operations) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.submit_user_message(UserMessage::from("Keep this prompt"));
    let Op::UserTurn {
        client_user_message_id,
        ..
    } = next_submit_op(&mut operations)
    else {
        panic!("expected user turn");
    };
    chat.show_provider_error(
        codex_app_server_protocol::ModelProviderError::ModelProviderNotConfigured {
            model_provider: "old-provider".into(),
        },
        Some(&client_user_message_id),
    );
    assert_eq!(chat.queued_user_message_texts(), vec!["Keep this prompt"]);
    assert!(!chat.input_queue.user_turn_pending_start);
    assert!(operations.try_recv().is_err());
}
