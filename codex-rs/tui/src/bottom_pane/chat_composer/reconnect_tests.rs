//! Offline edits retain the same attachment bookkeeping as ordinary text edits.

use super::super::tests::new_test_composer;
use super::*;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind;
use pretty_assertions::assert_eq;

#[tokio::test(start_paused = true)]
async fn draft_handoff_preserves_newline_after_short_unicode_prefix() {
    let (mut composer, _) = new_test_composer();
    for key in [KeyCode::Char('猫'), KeyCode::Enter, KeyCode::Char('犬')] {
        assert_eq!(
            composer.handle_restricted_key(key.into(), RestrictedInputMode::DraftHandoff),
            InputResult::None,
        );
    }
    tokio::time::advance(Duration::from_millis(/*millis*/ 100)).await;
    composer.flush_paste_burst_if_due();
    composer.handle_restricted_key(KeyCode::Enter.into(), RestrictedInputMode::DraftHandoff);
    insta::assert_snapshot!(composer.current_text(), @"猫
犬");

    let (mut composer, _) = new_test_composer();
    composer.handle_key_event(KeyCode::Char('猫').into());
    let (result, _) = composer.handle_key_event(KeyCode::Enter.into());
    assert!(matches!(result, InputResult::Submitted { text, .. } if text == "猫"));
}

#[tokio::test(start_paused = true)]
async fn handoff_edit_discards_stale_command_before_ordinary_enter() {
    for bracketed_paste in [true, false] {
        let (mut composer, _) = new_test_composer();
        if bracketed_paste {
            composer.handle_paste("/quit".into());
            assert!(matches!(composer.popups.active, ActivePopup::Command(_)));
        } else {
            for ch in "/quit".chars() {
                composer.handle_restricted_key(
                    KeyCode::Char(ch).into(),
                    RestrictedInputMode::DraftHandoff,
                );
            }
            assert!(composer.draft.paste_burst.is_active());
        }

        composer.handle_restricted_key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            RestrictedInputMode::DraftHandoff,
        );
        assert_eq!(composer.current_text(), "");

        // A failed handoff can return to ordinary input before a redraw.
        let (result, _) = composer.handle_key_event(KeyCode::Enter.into());
        assert_eq!(result, InputResult::None);
    }
}

#[test]
fn offline_delete_reveals_the_edited_row_without_moving_the_caret() {
    let (mut composer, _) = new_test_composer();
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 40, /*height*/ 8,
    );
    let options = ComposerRenderOptions {
        max_height: Some(area.height),
        ..ComposerRenderOptions::default()
    };
    let text = (1..=20)
        .map(|n| format!("line {n:02} abc"))
        .collect::<Vec<_>>()
        .join("\n");
    composer.set_text_content(text.clone(), Vec::new(), Vec::new());
    let cursor = text.len() - 2;
    composer.draft.textarea.set_cursor(cursor);
    let mut buffer = Buffer::empty(area);
    composer.render_with_options(area, &mut buffer, /*mask_char*/ None, options);
    let (x, y) = composer.cursor_pos_with_options(area, options).unwrap();
    for _ in 0..3 {
        assert!(composer.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }));
    }
    // Disconnect cleanup and blocked submits must not count as edits.
    for key in [KeyCode::Null, KeyCode::Enter, KeyCode::Tab] {
        composer.handle_restricted_key(key.into(), RestrictedInputMode::Disconnected);
        let mut buffer = Buffer::empty(area);
        composer.render_with_options(area, &mut buffer, /*mask_char*/ None, options);
        assert_eq!(composer.cursor_pos_with_options(area, options), None);
    }
    composer.handle_restricted_key(KeyCode::Delete.into(), RestrictedInputMode::Disconnected);
    let mut buffer = Buffer::empty(area);
    composer.render_with_options(area, &mut buffer, /*mask_char*/ None, options);
    assert_eq!(
        (composer.current_text(), composer.draft.textarea.cursor()),
        (text.replace("line 20 abc", "line 20 ac"), cursor)
    );
    assert!(composer.cursor_pos_with_options(area, options).is_some());
    let rows = buffer
        .content
        .chunks(usize::from(area.width))
        .map(|row| {
            row.iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("offline_delete_after_wheel", rows);
}

#[test]
fn reconnect_expands_pastes_preserving_images_and_cursor() {
    let (mut composer, _) = new_test_composer();
    let paste = "x".repeat(LARGE_PASTE_CHAR_THRESHOLD + 1);
    composer.handle_paste(paste.clone());
    composer.attach_image(PathBuf::from("local.png"));
    composer.handle_paste(paste);
    let expanded = composer.current_text_with_pending();
    let images = composer.draft_snapshot().local_images;
    composer.handle_restricted_key(
        KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE),
        RestrictedInputMode::Disconnected,
    );
    let draft = composer.draft_snapshot();
    assert_eq!(
        (
            draft.text,
            draft.cursor,
            draft.local_images,
            draft.pending_pastes
        ),
        (
            format!("{expanded}!"),
            expanded.len() + 1,
            images,
            Vec::new()
        )
    );
    assert_eq!(draft.text_elements.len(), 1);
}

#[test]
fn reconnect_edit_removes_deleted_attachment_and_paste_metadata() {
    let (mut composer, _) = new_test_composer();
    composer.attach_image(PathBuf::from("local.png"));
    composer.handle_paste("x".repeat(LARGE_PASTE_CHAR_THRESHOLD + 1));
    composer.handle_restricted_key(
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        RestrictedInputMode::Disconnected,
    );
    let draft = composer.draft_snapshot();
    assert_eq!(
        (draft.text, draft.local_images, draft.pending_pastes),
        (String::new(), Vec::new(), Vec::new())
    );
}

#[test]
fn reconnect_edit_cancels_history_preview_without_losing_original_draft() {
    let (mut composer, _) = new_test_composer();
    composer.set_text_content("original draft".into(), Vec::new(), Vec::new());
    composer.draft.textarea.set_cursor(/*pos*/ 14);
    composer.begin_history_search();
    composer.apply_history_search_result(HistorySearchResult::Found(HistoryEntry::new(
        "history preview".into(),
    )));
    composer.handle_restricted_key(
        KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE),
        RestrictedInputMode::Disconnected,
    );
    assert_eq!(composer.current_text(), "original draft!");
    assert!(!composer.history_search_active());
}

#[test]
fn unavailable_thread_dispatches_recovery_and_local_commands() {
    for command in [
        SlashCommand::New,
        SlashCommand::Clear,
        SlashCommand::Resume,
        SlashCommand::Agents,
        SlashCommand::MultiAgents,
        SlashCommand::Quit,
        SlashCommand::Exit,
        SlashCommand::Status,
        SlashCommand::DebugConfig,
        SlashCommand::Pwd,
        SlashCommand::Rollout,
        SlashCommand::Copy,
        SlashCommand::Raw,
    ] {
        let (mut composer, _) = new_test_composer();
        composer.blocks_direct_input = true;
        let text = format!("/{}", command.command());
        if command == SlashCommand::Status {
            for ch in text.chars() {
                composer.handle_restricted_key(
                    KeyCode::Char(ch).into(),
                    RestrictedInputMode::UnavailableThread,
                );
            }
        } else {
            composer.set_text_content(text, Vec::new(), Vec::new());
        }
        assert_eq!(
            composer.handle_restricted_key(
                KeyEvent::from(KeyCode::Enter),
                RestrictedInputMode::UnavailableThread,
            ),
            InputResult::Command(command),
        );
        let draft = match command {
            SlashCommand::New | SlashCommand::Clear | SlashCommand::Resume => {
                format!("/{}", command.command())
            }
            _ => String::new(),
        };
        assert_eq!(composer.current_text(), draft);
        if command == SlashCommand::Status {
            composer.handle_restricted_key(
                KeyCode::F(7).into(),
                RestrictedInputMode::UnavailableThread,
            );
            assert_eq!(composer.current_text(), "");
        }
    }
}

#[test]
fn unavailable_thread_accepts_highlighted_recovery_completion() {
    let (mut composer, _) = new_test_composer();
    for ch in "/sub".chars() {
        composer.handle_restricted_key(
            KeyCode::Char(ch).into(),
            RestrictedInputMode::UnavailableThread,
        );
    }
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 10)).unwrap();
    terminal
        .draw(|frame| composer.render(frame.area(), frame.buffer_mut()))
        .unwrap();
    insta::assert_snapshot!("unavailable_thread_recovery_completion", terminal.backend());
    assert_eq!(
        composer.handle_restricted_key(
            KeyCode::Enter.into(),
            RestrictedInputMode::UnavailableThread
        ),
        InputResult::Command(SlashCommand::MultiAgents),
    );
    assert_eq!(composer.current_text(), "");

    composer.set_text_content("/comp".into(), Vec::new(), Vec::new());
    assert_eq!(
        composer.handle_restricted_key(
            KeyCode::Enter.into(),
            RestrictedInputMode::UnavailableThread
        ),
        InputResult::None,
    );
    assert_eq!(composer.current_text(), "/comp");

    composer.set_text_content("/status ".into(), Vec::new(), Vec::new());
    composer.handle_restricted_key(KeyCode::Left.into(), RestrictedInputMode::UnavailableThread);
    composer.handle_restricted_key(KeyCode::Down.into(), RestrictedInputMode::UnavailableThread);
    assert_eq!(
        composer.handle_restricted_key(
            KeyCode::Enter.into(),
            RestrictedInputMode::UnavailableThread
        ),
        InputResult::None,
    );
    assert_eq!(composer.current_text(), "/status ");

    composer.set_text_content("/".into(), Vec::new(), Vec::new());
    composer.blocks_direct_input = true;
    let ActivePopup::Command(popup) = &composer.popups.active else {
        panic!("expected command popup");
    };
    for _ in 0..popup.filtered_items().len() {
        if matches!(&composer.popups.active, ActivePopup::Command(popup)
            if popup.selected_item() == Some(CommandItem::Builtin(SlashCommand::MultiAgents)))
        {
            break;
        }
        composer
            .handle_restricted_key(KeyCode::Down.into(), RestrictedInputMode::UnavailableThread);
    }
    let key = KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL | KeyModifiers::ALT);
    composer.keymap.composer.submit = vec![key_hint::KeyBinding::from_event(key)];
    assert_eq!(
        composer.handle_restricted_key(key, RestrictedInputMode::UnavailableThread),
        InputResult::Command(SlashCommand::MultiAgents),
    );
}

#[test]
fn unavailable_thread_vim_escape_and_search_keep_popup_closed() {
    for text in ["/sub", "/raw "] {
        let (mut composer, _) = new_test_composer();
        composer.enable_vim_in_insert_mode();
        for ch in text.chars() {
            composer.handle_restricted_key(
                KeyCode::Char(ch).into(),
                RestrictedInputMode::UnavailableThread,
            );
        }
        assert!(matches!(
            composer.popups.active,
            ActivePopup::Command(_) | ActivePopup::Argument(_)
        ));
        composer.handle_restricted_key(KeyCode::Esc.into(), RestrictedInputMode::UnavailableThread);
        assert!(composer.draft.textarea.is_vim_normal_mode());
        composer.sync_popups();
        assert!(matches!(composer.popups.active, ActivePopup::None));
        assert_eq!(composer.current_text(), text);
        composer.handle_restricted_key(
            KeyCode::Char('/').into(),
            RestrictedInputMode::UnavailableThread,
        );
        assert!(composer.draft.textarea.vim_query().is_some());
        assert!(matches!(composer.popups.active, ActivePopup::None));
    }
}

#[test]
fn disconnected_vim_submit_after_escape_dispatches_the_complete_command() {
    let (mut composer, _) = new_test_composer();
    composer.enable_vim_in_insert_mode();
    let mode = RestrictedInputMode::Disconnected;
    for ch in "/feedback".chars() {
        composer.handle_restricted_key(KeyCode::Char(ch).into(), mode);
    }
    composer.handle_restricted_key(KeyCode::Esc.into(), mode);
    composer.sync_popups();
    assert!(composer.draft.textarea.is_vim_normal_mode());
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Enter.into(), mode),
        InputResult::Command(SlashCommand::Feedback)
    );
}

#[test]
fn disconnected_menu_keeps_its_selection_across_redraws_and_restores_the_catalog() {
    let (mut composer, _) = new_test_composer();
    let mode = RestrictedInputMode::Disconnected;
    composer.handle_restricted_key(KeyCode::Char('/').into(), mode);
    for key in [KeyCode::Down, KeyCode::Down, KeyCode::Up] {
        composer.handle_restricted_key(key.into(), mode);
        composer.set_restricted_input_mode(Some(mode));
        composer.sync_popups();
    }
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 10)).unwrap();
    terminal
        .draw(|frame| composer.render(frame.area(), frame.buffer_mut()))
        .unwrap();
    insta::assert_snapshot!("disconnected_command_menu", terminal.backend());
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Tab.into(), mode),
        InputResult::None
    );
    assert_eq!(composer.current_text(), "/rc ");

    composer.set_text_content("/model".into(), Vec::new(), Vec::new());
    terminal
        .draw(|frame| composer.render(frame.area(), frame.buffer_mut()))
        .unwrap();
    insta::assert_snapshot!("disconnected_server_command", terminal.backend());
    for key in [KeyCode::Enter, KeyCode::Tab] {
        assert_eq!(
            composer.handle_restricted_key(key.into(), mode),
            InputResult::None
        );
        assert_eq!(composer.current_text(), "/model");
    }

    composer.set_text_content("/".into(), Vec::new(), Vec::new());
    composer.set_restricted_input_mode(/*mode*/ None);
    composer.sync_popups();
    let ActivePopup::Command(popup) = &composer.popups.active else {
        panic!("expected command popup after reconnect");
    };
    assert!(
        popup
            .filtered_items()
            .contains(&CommandItem::Builtin(SlashCommand::Model))
    );
}

#[test]
fn disconnected_popup_never_retargets_export_to_exit() {
    let (mut composer, _) = new_test_composer();
    composer.set_text_content("/ex".into(), Vec::new(), Vec::new());
    composer.handle_key_event(KeyCode::Down.into());
    let ActivePopup::Command(popup) = &composer.popups.active else {
        panic!("expected command popup");
    };
    assert_eq!(
        popup.selected_item(),
        Some(CommandItem::Builtin(SlashCommand::Export))
    );

    let mode = RestrictedInputMode::Disconnected;
    // Enter can arrive before the first offline frame.
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Enter.into(), mode),
        InputResult::None
    );
    composer.sync_popups();
    composer.handle_restricted_key(KeyCode::Tab.into(), mode);
    assert_eq!(composer.current_text(), "/ex");
    composer.handle_restricted_key(KeyCode::Down.into(), mode);
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Enter.into(), mode),
        InputResult::Command(SlashCommand::Exit)
    );
}

#[test]
fn disconnected_popup_does_not_submit_the_draft_when_the_cursor_splits_the_name() {
    let (mut composer, _) = new_test_composer();
    composer.set_text_content("/exit".into(), Vec::new(), Vec::new());
    // Filter on the prefix before the cursor, while the full draft is a valid command.
    for key in [KeyCode::End, KeyCode::Left, KeyCode::Left, KeyCode::Down] {
        composer.handle_key_event(key.into());
    }
    let ActivePopup::Command(popup) = &composer.popups.active else {
        panic!("expected command popup");
    };
    assert_eq!(
        popup.selected_item(),
        Some(CommandItem::Builtin(SlashCommand::Export))
    );
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Enter.into(), RestrictedInputMode::Disconnected),
        InputResult::None
    );
    assert_eq!(composer.current_text(), "/exit");
    composer.handle_restricted_key(KeyCode::End.into(), RestrictedInputMode::Disconnected);
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Enter.into(), RestrictedInputMode::Disconnected),
        InputResult::Command(SlashCommand::Exit)
    );
}

#[test]
fn disconnected_popup_requires_navigation_when_the_selection_disappears() {
    let (mut composer, _) = new_test_composer();
    composer.set_text_content("/".into(), Vec::new(), Vec::new());
    let mode = RestrictedInputMode::Disconnected;
    composer.handle_restricted_key(KeyCode::Null.into(), mode);
    composer.sync_popups();
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Enter.into(), mode),
        InputResult::None
    );
    assert_eq!(
        composer.handle_key_event(KeyCode::Enter.into()).0,
        InputResult::None
    );
    composer.handle_restricted_key(KeyCode::Down.into(), mode);
    composer.set_restricted_input_mode(/*mode*/ None);
    composer.sync_popups();
    assert_eq!(
        composer.handle_key_event(KeyCode::Enter.into()).0,
        InputResult::Command(SlashCommand::Config)
    );
}

#[test]
fn disconnected_input_dispatches_local_config_command() {
    let (mut composer, _) = new_test_composer();
    composer.set_text_content("/config".into(), Vec::new(), Vec::new());

    assert_eq!(
        composer.handle_restricted_key(
            KeyEvent::from(KeyCode::Enter),
            RestrictedInputMode::Disconnected,
        ),
        InputResult::Command(SlashCommand::Config),
    );
    assert_eq!(composer.current_text(), "");
    composer.set_text_content("/rc".into(), Vec::new(), Vec::new());
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Enter.into(), RestrictedInputMode::Disconnected),
        InputResult::Command(SlashCommand::Rc),
    );
}

#[test]
fn unavailable_thread_dispatches_inline_commands_with_configured_submit_key() {
    for (text, command, args) in [
        ("/new recovery", SlashCommand::New, "recovery"),
        ("/clear recovery", SlashCommand::Clear, "recovery"),
        ("/resume saved", SlashCommand::Resume, "saved"),
        ("/raw on", SlashCommand::Raw, "on"),
    ] {
        let (mut composer, _) = new_test_composer();
        let key = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        composer.keymap.composer.submit = vec![key_hint::ctrl(KeyCode::Char('s'))];
        composer.set_text_content(text.into(), Vec::new(), Vec::new());
        assert_eq!(
            composer.handle_restricted_key(
                KeyEvent::from(KeyCode::Enter),
                RestrictedInputMode::UnavailableThread
            ),
            InputResult::None,
        );
        assert_eq!(composer.current_text(), text);
        assert_eq!(
            composer.handle_restricted_key(key, RestrictedInputMode::UnavailableThread),
            InputResult::CommandWithArgs(command, args.into(), Vec::new()),
        );
    }
}

#[test]
fn restricted_input_preserves_blocked_drafts_and_attachments() {
    for mode in [
        RestrictedInputMode::Disconnected,
        RestrictedInputMode::UnavailableThread,
    ] {
        for text in [
            "keep my draft",
            "!echo hello",
            "/review",
            "/rename changed",
            "/compact",
            "/voice",
            "/unknown",
            "/q extra",
            "/q\nkeep my draft",
            "/status extra",
            "/status\nkeep my draft",
            "/clear recovery\nkeep my draft",
            "/new recovery\nkeep my draft",
            "/resume saved\nkeep my draft",
        ] {
            let (mut composer, _) = new_test_composer();
            composer.set_text_content(text.into(), Vec::new(), Vec::new());
            composer.attach_image(PathBuf::from("local.png"));
            let before = composer.draft_snapshot();
            for key in [KeyCode::Enter, KeyCode::Tab] {
                assert_eq!(
                    composer.handle_restricted_key(key.into(), mode),
                    InputResult::None
                );
                assert_eq!(composer.draft_snapshot(), before);
            }
        }
    }
    for text in ["/status", "/new", "/clear", "/raw on"] {
        let (mut composer, _) = new_test_composer();
        composer.set_text_content(text.into(), Vec::new(), Vec::new());
        assert_eq!(
            composer
                .handle_restricted_key(KeyCode::Enter.into(), RestrictedInputMode::Disconnected),
            InputResult::None
        );
        assert_eq!(composer.current_text(), text);
    }

    let (mut composer, _) = new_test_composer();
    composer.set_text_content("/question".into(), Vec::new(), Vec::new());
    composer.draft.textarea.set_cursor("/q".len());
    composer.sync_popups();
    for key in [KeyCode::Tab, KeyCode::Enter] {
        assert_eq!(
            composer.handle_restricted_key(key.into(), RestrictedInputMode::Disconnected),
            InputResult::None
        );
        assert_eq!(composer.current_text(), "/question");
    }
}

#[test]
fn unavailable_thread_expands_pasted_commands_without_dispatching() {
    let (mut composer, _) = new_test_composer();
    let text = format!("/clear {}", "x".repeat(LARGE_PASTE_CHAR_THRESHOLD + 1));
    composer.handle_paste(text.clone());
    assert_ne!(composer.current_text(), text);
    assert_eq!(
        composer.handle_restricted_key(
            KeyCode::Enter.into(),
            RestrictedInputMode::UnavailableThread,
        ),
        InputResult::None
    );
    assert_eq!(composer.current_text(), text);
}

#[test]
fn disconnected_edit_invalidates_ordinary_redo() {
    let (mut composer, _) = new_test_composer();
    composer.set_disable_paste_burst(/*disabled*/ true);
    composer.handle_key_event(KeyCode::Char('a').into());
    let undo = KeyEvent::new(KeyCode::F(7), KeyModifiers::NONE);
    composer.handle_restricted_key(undo, RestrictedInputMode::Disconnected);
    assert_eq!(composer.current_text(), "");
    composer.handle_restricted_key(KeyCode::Char('b').into(), RestrictedInputMode::Disconnected);
    composer.handle_key_event(KeyEvent::new(KeyCode::F(7), KeyModifiers::SHIFT));
    assert_eq!(composer.current_text(), "b");
}

#[test]
fn disconnected_completion_checks_the_full_command_and_task_state() {
    let (mut composer, _) = new_test_composer();
    let mode = RestrictedInputMode::Disconnected;
    composer.handle_paste("/warnings".into());
    composer.handle_restricted_key(KeyCode::Left.into(), mode);
    composer.handle_restricted_key(KeyCode::End.into(), mode);
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Enter.into(), mode),
        InputResult::Command(SlashCommand::Warnings)
    );

    composer.set_task_running(/*running*/ true);
    composer.handle_paste("/config".into());
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Enter.into(), mode),
        InputResult::Command(SlashCommand::Config)
    );
    assert_eq!(composer.current_text(), "");
}

#[test]
fn disconnected_mid_token_keeps_arguments_and_dispatches_literal_aliases() {
    let (mut composer, _) = new_test_composer();
    let mode = RestrictedInputMode::Disconnected;
    composer.set_text_content("/rc stop".into(), Vec::new(), Vec::new());
    composer.draft.textarea.set_cursor(/*pos*/ 2);
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Tab.into(), mode),
        InputResult::None
    );
    assert_eq!(composer.current_text(), "/rc stop");
    composer.set_text_content("/remote".into(), Vec::new(), Vec::new());
    composer.draft.textarea.set_cursor(/*pos*/ 2);
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Tab.into(), mode),
        InputResult::None
    );
    assert_eq!(composer.current_text(), "/remote");
    composer.handle_restricted_key(KeyCode::End.into(), mode);
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Enter.into(), mode),
        InputResult::Command(SlashCommand::Rc)
    );
}

#[test]
fn disconnected_shutdown_prefix_requires_completion_before_submit() {
    let (mut composer, _) = new_test_composer();
    let mode = RestrictedInputMode::Disconnected;
    for ch in "/q".chars() {
        composer.handle_restricted_key(KeyCode::Char(ch).into(), mode);
    }
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Enter.into(), mode),
        InputResult::None
    );
    assert_eq!(composer.current_text(), "/q");
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Tab.into(), mode),
        InputResult::None
    );
    assert_eq!(composer.current_text(), "/quit ");
    assert_eq!(
        composer.handle_restricted_key(KeyCode::Enter.into(), mode),
        InputResult::Command(SlashCommand::Quit)
    );
}
