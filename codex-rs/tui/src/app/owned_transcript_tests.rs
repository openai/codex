//! Owned transcript integration preserves composer spacing/input, prompt editing, and gestures.

use super::*;
use crate::app::tests::make_test_app_with_channels;
use crate::app_command::AppCommand;
use crate::app_event::ConsolidationScrollbackReflow;
use crate::chatwidget::tests::helpers::normalize_snapshot_paths;
use crate::history_cell::HistoryCell;
use crate::history_cell::UserHistoryCell;
use crate::markdown_render::preferences;
use crate::session_state::ThreadSessionState;
use crate::test_support::test_path_buf;
use codex_app_server_protocol::AskForApproval;
use codex_config::types::ApprovalsReviewer;
use codex_config::types::CopyOnSelect;
use codex_protocol::models::PermissionProfile;
use crossterm::event::MouseButton::Left;
use crossterm::event::MouseButton::Right;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind;
use crossterm::event::MouseEventKind::Down;
use crossterm::event::MouseEventKind::Drag;
use crossterm::event::MouseEventKind::Up;
use pretty_assertions::assert_eq;
use ratatui::buffer::Buffer;

pub(in crate::app) fn user_cell(message: &str) -> Arc<dyn HistoryCell> {
    Arc::new(UserHistoryCell {
        presentation: Default::default(),
        message: message.to_string(),
        text_elements: Vec::new(),
        local_image_paths: Vec::new(),
        remote_image_urls: Vec::new(),
    })
}

pub(in crate::app) fn attach_thread(app: &mut App, thread_id: ThreadId) {
    app.configure_test_session(ThreadSessionState {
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
        model: "gpt-test".to_string(),
        model_provider_id: "test-provider".to_string(),
        service_tier: None,
        approval_policy: AskForApproval::Never,
        approvals_reviewer: ApprovalsReviewer::User,
        permission_profile: PermissionProfile::read_only(),
        active_permission_profile: None,
        cwd: test_path_buf("/tmp/project").abs().into(),
        runtime_workspace_roots: Vec::new(),
        instruction_source_paths: Vec::new(),
        reasoning_effort: None,
        collaboration_mode: None,
        message_history: None,
        network_proxy: None,
        rollout_path: None,
    });
}

pub(in crate::app) fn buffer_text(buffer: &Buffer) -> String {
    buffer
        .content()
        .chunks(usize::from(buffer.area.width))
        .map(|row| {
            row.iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn terminal_file_links_require_current_local_thread_metadata() {
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let id = ThreadId::new();
    app.right_click_paste_environment.wsl = false;
    let mut session = crate::app::tests::test_thread_session(id, app.config.cwd.to_path_buf());
    let local = codex_app_server_protocol::ThreadEnvironment {
        environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.into(),
        cwd: session.cwd.clone().into(),
        runtime_workspace_roots: vec![],
    };
    let mut remote = local.clone();
    remote.environment_id = "other".into();
    for (environments, expected) in [
        (vec![], None),
        (vec![remote.clone()], None),
        (vec![local.clone(), remote], None),
        (vec![local], Some(session.cwd.clone())),
    ] {
        session.default_environment_cwd =
            crate::session_state::default_environment_cwd(&environments);
        app.configure_test_session(session.clone());
        app.ensure_thread_channel(id);
        assert_eq!(app.terminal_file_link_workspace(id), expected);
        assert_eq!(app.chat_widget.has_preview_workspace(), expected.is_some());
    }
    app.right_click_paste_environment.wsl = true;
    assert_eq!(app.terminal_file_link_workspace(id), None);
}

#[tokio::test]
async fn terminal_file_links_recover_on_live_settings_without_recovering_history() -> Result<()> {
    use crate::app::app_server_event_targets::tests::test_thread_settings;
    use codex_app_server_client::AppServerEvent;
    use codex_app_server_protocol::ServerNotification;
    use codex_app_server_protocol::ThreadSettingsUpdatedNotification;

    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    app.right_click_paste_environment.wsl = false;
    let server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let owner = server.backend_id();
    app.bind_test_backend(owner);
    let id = ThreadId::new();
    let mut settings = test_thread_settings();
    settings.environments = Some(vec![codex_app_server_protocol::ThreadEnvironment {
        environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.into(),
        cwd: settings.cwd.clone(),
        runtime_workspace_roots: vec![],
    }]);
    let cwd = settings.cwd.to_inferred_path_uri().unwrap();
    app.configure_test_session(crate::app::tests::test_thread_session(
        id,
        cwd.to_path_buf(),
    ));
    app.ensure_thread_channel(id);
    let update = ThreadSettingsUpdatedNotification {
        thread_id: id.to_string(),
        thread_settings: settings,
    };
    app.chat_widget.on_thread_settings_updated(update.clone());
    assert_eq!(app.terminal_file_link_workspace(id), Some(cwd.clone()));
    let event = |update| {
        AppServerEvent::ServerNotification(Box::new(ServerNotification::ThreadSettingsUpdated(
            update,
        )))
    };

    app.note_backend_stream_gap(owner);
    app.chat_widget.on_thread_settings_updated(update.clone());
    assert_eq!(app.terminal_file_link_workspace(id), None);
    let mut partial = update.clone();
    partial.thread_settings.environments = None;
    Box::pin(app.handle_app_server_event(&server, event(partial))).await;
    assert_eq!(app.terminal_file_link_workspace(id), None);

    Box::pin(app.handle_app_server_event(&server, event(update.clone()))).await;
    assert_eq!(app.terminal_file_link_workspace(id), Some(cwd));
    assert!(app.ensure_thread_channel(id).history_may_be_incomplete);
    let mut removed = update.clone();
    removed.thread_settings.environments = Some(vec![]);
    Box::pin(app.handle_app_server_event(&server, event(removed))).await;
    app.chat_widget.on_thread_settings_updated(update.clone());
    assert_eq!(app.terminal_file_link_workspace(id), None);

    Box::pin(app.handle_app_server_event(&server, event(update))).await;
    app.note_backend_stream_gap(owner);
    assert_eq!(app.terminal_file_link_workspace(id), None);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn external_writer_escape_returns_to_command_center_without_editing() -> Result<()> {
    for (detailed, scrolled, offline) in [
        (false, false, false),
        (false, true, false),
        (true, false, false),
        (false, false, true),
    ] {
        let mut app = crate::app::test_support::make_test_app().await;
        crate::app::test_support::use_modal_agents_overview(&mut app);
        attach_thread(&mut app, ThreadId::new());
        app.transcript_cells = vec![user_cell("First prompt"), user_cell("Second prompt")];
        app.app_server_target = AppServerTarget::Remote {
            endpoint: crate::resolve_remote_addr("ws://127.0.0.1:4500")?,
        };
        app.chat_widget.show_external_writer_thread();
        if offline {
            assert!(app.begin_reconnect());
        }
        let mut app_server =
            Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_owned_screen(/*owned*/ true)?;
        if detailed {
            app.open_transcript_overlay(&mut tui);
        }
        if scrolled {
            app.jump_to_transcript_entry(/*index*/ 0);
        }

        app.handle_tui_event(
            &mut tui,
            &mut app_server,
            TuiEvent::Key(KeyCode::Esc.into()),
        )
        .await?;

        assert!(app.chat_widget.has_active_view());
        assert_eq!(
            (
                app.backtrack.primed,
                app.backtrack.overlay_preview_active,
                app.chat_widget.composer_text_with_pending(),
            ),
            (false, false, String::new()),
        );
        if offline {
            assert!(app.agents_overview.active_refresh.is_none());
            assert!(app.reconnect.presentation == reconnect::ReconnectPresentation::Overview);
            insta::assert_snapshot!(
                "external_writer_escape_offline_command_center",
                crate::chatwidget::tests::helpers::normalize_agent_center_snapshot(
                    crate::chatwidget::tests::helpers::render_bottom_popup(
                        &app.chat_widget,
                        /*width*/ 96,
                    )
                )
            );
        } else if !detailed && !scrolled {
            insta::assert_snapshot!(
                "external_writer_escape_command_center",
                crate::chatwidget::tests::helpers::normalize_agent_center_snapshot(
                    crate::chatwidget::tests::helpers::render_bottom_popup(
                        &app.chat_widget,
                        /*width*/ 96,
                    )
                )
            );
        }
        tui.set_owned_screen(/*owned*/ false)?;
        app_server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn list_spacing_completion_preserves_the_scrolled_reader() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    app.transcript_cells = vec![Arc::new(history_cell::AgentMessageCell::new(
        vec![
            "• First item wraps onto".into(),
            "  a second row".into(),
            "• b".into(),
            "• c".into(),
        ],
        /*is_first_line*/ true,
    ))];
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 26, /*height*/ 1,
    );
    let mut before = Buffer::empty(area);
    app.jump_to_transcript_entry(/*index*/ 0);
    app.render_transcript(area, &mut before);
    app.scroll_transcript(/*rows*/ 3);
    app.render_transcript(area, &mut before);
    assert!(buffer_text(&before).contains("• c"));
    app.handle_consolidate_agent_message(
        &mut tui,
        crate::history_cell::AgentMarkdownCell::new(
            "- First item wraps onto a second row\n- b\n- c".into(),
            &app.config.cwd,
        ),
        /*emitted_cells*/ 1,
        ConsolidationScrollbackReflow::Required,
        /*deferred_history_cell*/ None,
    )?;
    let mut after = Buffer::empty(area);
    let thread_view = app.thread_views.current_mut();
    thread_view.render_transcript(area, &mut after);
    assert_eq!(buffer_text(&after), buffer_text(&before));
    thread_view.transcript_view.jump_to_latest();

    thread_view.render_transcript(area, &mut after);
    assert_eq!(buffer_text(&after), buffer_text(&before));
    Ok(())
}

#[tokio::test]
async fn older_page_loading_uses_the_status_row_without_moving_content_or_cursor() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    attach_thread(&mut app, ThreadId::new());
    app.local_settings.tui.animations = false;
    app.chat_widget.apply_external_edit("draft".to_string());
    app.transcript_cells = vec![Arc::new(crate::history_cell::PlainHistoryCell::new(
        (1..=40)
            .map(|row| format!("Transcript row {row:02}").into())
            .collect(),
    ))];
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let mut snapshots = Vec::new();
    for width in [80, 40, 28] {
        let size = Size::new(width, /*height*/ 12);
        tui.terminal.resize(size)?;
        app.transcript_view.history = TranscriptHistoryState::Partial;
        app.render_owned_transcript(&mut tui, size)?;
        app.scroll_transcript(/*rows*/ -3);
        let bottom = app.render_owned_transcript(&mut tui, size)?;
        let cursor = tui.terminal.last_known_cursor_pos;
        let before =
            crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal).clone();
        for state in [
            TranscriptHistoryState::LoadingOlder,
            TranscriptHistoryState::LoadingBeginning,
            TranscriptHistoryState::Failed,
            TranscriptHistoryState::Complete,
        ] {
            app.transcript_view.history = state;
            let actual_bottom = app.render_owned_transcript(&mut tui, size)?;
            let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
            assert_eq!(
                (actual_bottom, tui.terminal.last_known_cursor_pos),
                (bottom, cursor)
            );
            let status_start = buffer.index_of(/*x*/ 0, size.height - 1);
            assert_eq!(
                &buffer.content()[..status_start],
                &before.content()[..status_start]
            );
            if state == TranscriptHistoryState::Complete {
                assert_eq!(
                    buffer_text(buffer).lines().last().unwrap().trim(),
                    "esc latest",
                );
            }
            if state == TranscriptHistoryState::LoadingOlder {
                assert_eq!(
                    buffer[(2, size.height - 1)].fg,
                    crate::style::accent_color()
                );
            }
            let rendered = buffer_text(buffer);
            let rendered = rendered.lines().last().unwrap();
            snapshots.push(format!("{width} columns · {state:?}\n{rendered}"));
        }
    }
    insta::assert_snapshot!("owned_history_loading_footer", snapshots.join("\n\n"));
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn recap_spacing_belongs_to_the_transcript_tail() -> Result<()> {
    let mut snapshots = Vec::new();
    for (width, height, next_action) in [
        (80, 10, None),
        (80, 12, Some("Review the changes.")),
        (32, 12, Some("Review the changes.")),
        (80, 7, Some("Review the changes.")),
        (32, 6, Some("Review the changes.")),
    ] {
        let mut app = crate::app::test_support::make_test_app().await;
        attach_thread(&mut app, ThreadId::new());
        app.local_settings.tui.show_tooltips = true;
        app.local_settings.tui.animations = false;
        app.transcript_cells = vec![
            Arc::new(crate::history_cell::PlainHistoryCell::new(
                (1..=20)
                    .map(|row| format!("History {row}").into())
                    .collect(),
            )),
            Arc::new(
                crate::history_cell::ThreadRecapHistoryCell::new("The draft is ready.".into())
                    .with_next_action(next_action.map(str::to_owned)),
            ),
        ];
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_owned_screen(/*owned*/ true)?;
        let size = Size::new(width, height);
        tui.terminal.resize(size)?;
        let mut snapshot = |app: &mut App, label: &str| -> Result<()> {
            app.render_owned_transcript(&mut tui, size)?;
            let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
            snapshots.push(format!(
                "{width}x{height}, {label}\n{}",
                buffer_text(buffer)
            ));
            Ok(())
        };
        snapshot(&mut app, "Recap at tail")?;
        app.transcript_cells
            .push(Arc::new(crate::history_cell::AgentMessageCell::new(
                vec!["Follow-up response.".into()],
                /*is_first_line*/ true,
            )));
        snapshot(&mut app, "Message after recap")?;
        app.transcript_cells.pop();
        crate::chatwidget::tests::helpers::set_active_cell(
            &mut app.chat_widget,
            Box::new(crate::history_cell::AgentMessageCell::new(
                vec!["Streaming response.".into()],
                /*is_first_line*/ true,
            )),
        );
        snapshot(&mut app, "Live message after recap")?;
        tui.set_owned_screen(/*owned*/ false)?;
    }
    insta::assert_snapshot!(
        "recap_tail_spacing",
        normalize_snapshot_paths(snapshots.join("\n\n"))
    );
    Ok(())
}

#[tokio::test]
async fn shortcut_action_list_leaves_room_for_the_owned_transcript() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    attach_thread(&mut app, ThreadId::new());
    app.transcript_cells
        .push(Arc::new(crate::history_cell::PlainHistoryCell::new(vec![
            "Conversation remains visible".into(),
        ])));
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let size = Size::new(/*width*/ 60, /*height*/ 24);
    tui.terminal.resize(size)?;

    app.chat_widget.handle_key_event(KeyCode::Char('?').into());
    app.render_owned_transcript(&mut tui, size)?;
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    let screen = buffer_text(buffer);
    let visible_lines = screen
        .lines()
        .filter(|row| {
            row.contains("Conversation remains visible")
                || row.contains("Keyboard shortcuts")
                || row.contains("resize to see all")
                || row.contains("/keymap customize")
                || row.contains("Ask Codex")
                || row.contains("esc close")
        })
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(visible_lines, @"
    Conversation remains visible
      Keyboard shortcuts
      … resize to see all
      /keymap customize
    › Ask Codex to do anything
      ? / esc close
    ");

    assert!(app.chat_widget.handle_shortcut_guide_event(
        &TuiEvent::Key(KeyCode::Tab.into()),
        /*guide_owns_input*/ true,
    ));
    app.render_owned_transcript(&mut tui, size)?;
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    let screen = buffer_text(buffer);
    assert!(screen.contains("Conversation remains visible"));
    assert!(screen.contains("Keyboard unavailable"));

    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn shortcut_keyboard_fits_in_owned_transcript_at_80x24() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    attach_thread(&mut app, ThreadId::new());
    app.chat_widget.handle_key_event(KeyCode::Char('?').into());
    assert!(app.chat_widget.handle_shortcut_guide_event(
        &TuiEvent::Key(KeyCode::Tab.into()),
        /*guide_owns_input*/ true,
    ));

    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let size = Size::new(/*width*/ 80, /*height*/ 24);
    tui.terminal.resize(size)?;
    app.render_owned_transcript(&mut tui, size)?;
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    insta::assert_snapshot!(
        "shortcut_keyboard_owned_transcript",
        normalize_snapshot_paths(buffer_text(buffer))
    );

    app.transcript_cells.push(user_cell("needle"));
    app.transcript_view.begin_search();
    app.transcript_view.paste_search("needle");
    app.render_owned_transcript(&mut tui, size)?;
    assert!(app.transcript_view.is_search_editing());
    assert!(!app.shortcut_guide_owns_input(&tui));

    let thread_view = app.thread_views.current_mut();
    thread_view
        .transcript_view
        .handle_key(KeyCode::Enter.into(), &thread_view.transcript_cells);
    assert!(!app.transcript_view.is_search_editing());
    assert!(app.transcript_view.has_active_interaction());
    assert!(!app.shortcut_guide_owns_input(&tui));

    let thread_view = app.thread_views.current_mut();
    thread_view
        .transcript_view
        .handle_key(KeyCode::Esc.into(), &thread_view.transcript_cells);
    assert!(app.shortcut_guide_owns_input(&tui));
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn owned_transcript_reserves_a_row_above_the_composer() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    attach_thread(&mut app, ThreadId::new());
    app.transcript_cells = vec![Arc::new(crate::history_cell::PlainHistoryCell::new(
        (1..=40)
            .map(|row| format!("Transcript row {row:02}").into())
            .collect(),
    ))];
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let mut snapshots = Vec::new();
    for (label, width, height, draft) in [
        ("Latest", 80, 12, "draft"),
        ("Reading", 80, 12, "draft"),
        (
            "Resized multiline composer",
            40,
            12,
            "draft\nsecond line\nthird line",
        ),
        ("Tiny terminal", 40, 5, "draft"),
        ("Detailed", 80, 12, "preserved draft"),
    ] {
        let size = Size::new(width, height);
        tui.terminal.resize(size)?;
        app.chat_widget.apply_external_edit(draft.to_string());
        if label == "Detailed" {
            app.transcript_cells = vec![Arc::new(crate::history_cell::new_view_image_tool_call(
                "detail-image".to_string(),
                codex_utils_path_uri::LegacyAppPathString::from_string("assets/detail-image.png"),
                /*owner*/ None,
            ))];
            app.open_transcript_overlay(&mut tui);
            assert!(app.overlay.is_none() && app.transcript_view.is_detailed());
        }
        if label == "Reading" {
            let thread_view = app.thread_views.current_mut();
            thread_view.transcript_view.handle_key(
                KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
                &thread_view.transcript_cells,
            );
        }
        let bottom = app.render_owned_transcript(&mut tui, size)?;
        if bottom.y == 0 {
            assert_eq!(label, "Tiny terminal");
            snapshots.push(format!(
                "{label}\n{}",
                normalize_snapshot_paths(buffer_text(
                    crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal)
                ))
            ));
            continue;
        }
        let gap = Rect::new(/*x*/ 0, bottom.y, width, /*height*/ 1);
        let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
        let start = buffer.index_of(gap.x, gap.y);
        // Both scenarios show the current tail, including the paused detailed view.
        if matches!(label, "Latest" | "Detailed") {
            assert_eq!(
                &buffer.content()[start..start + usize::from(width)],
                Buffer::empty(gap).content(),
                "{label}",
            );
        } else {
            assert!(
                buffer_text(buffer)
                    .lines()
                    .nth(usize::from(gap.y))
                    .unwrap()
                    .contains("Back to bottom")
            );
        }
        let rendered = normalize_snapshot_paths(buffer_text(buffer));
        snapshots.push(format!("{label}\n{rendered}"));
        let thread_view = app.thread_views.current_mut();
        assert!(
            thread_view
                .transcript_view
                .handle_mouse(
                    crossterm::event::MouseEvent {
                        kind: crossterm::event::MouseEventKind::Down(
                            crossterm::event::MouseButton::Left
                        ),
                        column: gap.x,
                        row: gap.y,
                        modifiers: KeyModifiers::NONE,
                    },
                    &thread_view.transcript_cells,
                )
                .is_none()
        );
    }
    insta::assert_snapshot!("owned_transcript_composer_gap", snapshots.join("\n\n"));
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn owned_drag_stops_when_focus_or_input_ownership_is_lost() -> Result<()> {
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEvent;
    use crossterm::event::MouseEventKind;

    let mut app = crate::app::test_support::make_test_app().await;
    attach_thread(&mut app, ThreadId::new());
    app.transcript_cells = vec![Arc::new(crate::history_cell::PlainHistoryCell::new(
        (0..40).map(|row| format!("row {row:02}").into()).collect(),
    ))];
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let size = Size::new(/*width*/ 40, /*height*/ 12);
    app.chat_widget
        .apply_external_edit("retained draft 界".into());
    app.chat_widget.handle_key_event(KeyCode::Left.into());
    let draft = app.chat_widget.capture_thread_input_state();
    for owner in ["focus", "resume", "overlay", "popup"] {
        app.transcript_view = Default::default();
        app.overlay = None;
        app.render_owned_transcript(&mut tui, size)?;
        app.scroll_transcript(/*rows*/ -12);
        app.render_owned_transcript(&mut tui, size)?;
        for (kind, row) in [
            (MouseEventKind::Down(MouseButton::Left), 2),
            (MouseEventKind::Drag(MouseButton::Left), 0),
        ] {
            app.handle_owned_transcript_event(
                &mut tui,
                &mut app_server,
                &TuiEvent::Mouse(MouseEvent {
                    kind,
                    column: 3,
                    row,
                    modifiers: KeyModifiers::NONE,
                }),
            )?;
        }
        assert!(app.tick_transcript_selection());
        let selected = app.selected_transcript_text();
        let event = match owner {
            "focus" => TuiEvent::FocusLost,
            "resume" => TuiEvent::Resume,
            "overlay" => {
                app.overlay = Some(Overlay::new_static_with_lines(
                    vec!["overlay".into()],
                    "Overlay".to_string(),
                    app.keymap.pager.clone(),
                ));
                TuiEvent::Draw
            }
            "popup" => {
                app.chat_widget.open_feature_enable_prompt(Feature::Collab);
                TuiEvent::Draw
            }
            _ => unreachable!(),
        };
        if matches!(event, TuiEvent::Resume) {
            app.handle_tui_event(&mut tui, &mut app_server, event)
                .await?;
        } else {
            app.handle_owned_transcript_event(&mut tui, &mut app_server, &event)?;
        }
        assert_eq!(app.chat_widget.capture_thread_input_state(), draft);
        assert!(!app.tick_transcript_selection(), "{owner}");
        assert_eq!(app.selected_transcript_text(), selected);
    }
    tui.set_owned_screen(/*owned*/ false)?;
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn owned_details_keep_the_composer_cursor_and_screen() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    attach_thread(&mut app, ThreadId::new());
    app.chat_widget
        .set_status_line(Some("gpt-test default · /tmp/project".into()));
    app.transcript_cells = vec![user_cell("First prompt"), user_cell("Second prompt")];
    app.chat_widget
        .apply_external_edit("preserved draft".to_string());
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.open_transcript_overlay(&mut tui);
    let bottom_area =
        app.render_owned_transcript(&mut tui, Size::new(/*width*/ 80, /*height*/ 24))?;
    let expected_cursor = app
        .chat_widget
        .bottom_pane_renderable(crate::bottom_pane::ComposerRenderOptions {
            command_popup_placement: crate::bottom_pane::CommandPopupPlacement::Overlay,
            composer_gap: Some(&crate::bottom_pane::ComposerGap::default()),
            ..Default::default()
        })
        .cursor_pos(bottom_area)
        .expect("composer cursor");
    assert_eq!(
        (
            app.overlay.is_none(),
            app.transcript_view.is_detailed(),
            tui.is_owned_screen(),
            tui.is_alt_screen_active()
        ),
        (true, true, true, true),
    );
    assert_eq!(tui.terminal.last_known_cursor_pos, expected_cursor.into());
    let rendered = normalize_snapshot_paths(buffer_text(
        crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal),
    ));
    assert!(rendered.contains("First prompt"));
    assert!(rendered.contains("Second prompt"));
    assert!(rendered.contains("preserved draft"));
    app.thread_views
        .current_mut()
        .transcript_cells
        .push(Arc::new(history_cell::AgentMarkdownCell::new(
            "For the complete instructions see the [manual](https://example.com/docs).".into(),
            app.config.cwd.as_path(),
        )));
    let area = Rect::new(
        /*x*/ 5, /*y*/ 2, /*width*/ 26, /*height*/ 14,
    );
    let outer = Size::new(/*width*/ 36, /*height*/ 18);
    tui.screen_size_for_event(&TuiEvent::Resize(outer))?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("preview.png");
    image::RgbaImage::from_pixel(8, 16, image::Rgba([80, 30, 20, 255])).save(&path)?;
    let protocol = crate::pets::ImageProtocol::KittyLocalFile;
    let image = crate::transcript_image::PreparedImage::load_for_cells(
        &crate::transcript_image::local::ImageFile::at(&path).unwrap(),
        area.width.saturating_sub(2),
        protocol,
        crate::transcript_image::PreviewKind::Inspected,
        /*cell_size*/ None,
    )
    .unwrap()
    .image;
    let neighbor = Rect::new(/*x*/ 4, /*y*/ 9, image.columns, image.rows);
    let presented = |tui: &tui::Tui| {
        tui.retained_images
            .iter()
            .map(|placement| {
                assert!(placement.file.as_ref().unwrap().path().exists());
                placement.area
            })
            .collect::<Vec<_>>()
    };
    let frames = tui.frame_requester();
    let mut painted = Default::default();
    tui.draw(outer.height, |frame| {
        // Paint the side margins before the conversation and the rows below it afterward.
        let viewport = frame.area();
        for pos in viewport.positions().filter(|pos| pos.y < area.bottom()) {
            frame.buffer[pos].set_char('·');
        }
        let prepared = app.prepare_conversation(viewport, Some(area), &frames);
        painted = app.paint_conversation(frame, &prepared);
        for pos in viewport.positions().filter(|pos| pos.y >= area.bottom()) {
            frame.buffer[pos].set_char('·');
        }
        frame
            .image_placements
            .push(crate::transcript_image::ImagePlacement {
                image,
                area: neighbor,
                first_row: 0,
                file: None,
                terminal_id: None,
            });
    })?;
    app.finish_conversation(&mut tui, painted)?;
    assert_eq!(presented(&tui), [neighbor]);
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    let screen = crate::terminal_hyperlinks::strip_osc8(&buffer_text(buffer));
    let caret = tui.terminal.last_known_cursor_pos;
    assert!(area.contains(caret));
    assert_eq!(buffer[(caret.x - 1, caret.y)].symbol(), "t");
    let (column, row) = screen
        .lines()
        .enumerate()
        .find_map(|(row, line)| {
            let prefix = line.split_once("manual")?.0;
            Some((prefix.chars().count() as u16, row as u16))
        })
        .expect("visible wrapped link");
    assert_eq!(
        app.transcript_view.link_at(column, row).as_deref(),
        Some("https://example.com/docs")
    );
    assert_eq!(app.transcript_view.link_at(area.x - 1, row), None);
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    app.local_settings.tui.copy_on_select = CopyOnSelect::Never;
    for (kind, x) in [
        (Down(Left), column),
        (Drag(Left), column + 6),
        (Up(Left), column + 6),
    ] {
        app.handle_tui_event(
            &mut tui,
            &mut server,
            TuiEvent::Mouse(MouseEvent {
                kind,
                column: x,
                row,
                modifiers: KeyModifiers::NONE,
            }),
        )
        .await?;
        assert_eq!(presented(&tui), [neighbor], "after {kind:?}");
    }
    assert_eq!(app.selected_transcript_text().as_deref(), Some("manual"));
    app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into()))
        .await?;
    assert_eq!(presented(&tui), [neighbor]);
    assert_eq!(
        app.transcript_view.link_at(column, row).as_deref(),
        Some("https://example.com/docs")
    );
    let guard = Arc::new(crate::copy_input_guard::CopyInputGuard(
        app.app_event_tx.clone(),
    ));
    app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::SelectTranscriptCopy { guard },
    )
    .await?;
    assert_eq!(presented(&tui), [neighbor]);
    assert_eq!(
        app.transcript_view.link_at(column, row).as_deref(),
        Some("https://example.com/docs")
    );
    assert_eq!(tui.terminal.last_known_cursor_pos, caret);
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    for pos in Rect::from(outer)
        .positions()
        .filter(|pos| !area.contains(*pos))
    {
        assert_eq!(buffer[pos].symbol(), "·");
    }
    app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into()))
        .await?;
    app.chat_widget
        .set_pet_image_support_for_tests(crate::pets::PetImageSupport::Supported(protocol));
    app.transcript_cells
        .push(Arc::new(crate::test_support::image_generation_cell(
            "image-call".to_string(),
            "completed",
            Some("Preview".to_string()),
            Some(AbsolutePathBuf::try_from(path)?),
        )));
    app.bind_test_backend(server.backend_id());
    app.backend_registry.connect(&server);
    let mut requests = crate::tui::test_support::record_frame_requests(&mut tui);
    loop {
        app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)
            .await?;
        if tui.retained_images.len() > 1 {
            break;
        }
        requests.recv().await.unwrap();
    }
    let images = presented(&tui);
    assert_eq!(images.len(), 2);
    assert_eq!(images[0], neighbor);
    assert_eq!(area.intersection(images[1]), images[1]);
    app.chat_widget.open_feature_enable_prompt(Feature::Collab);
    app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)
        .await?;
    assert!(presented(&tui).is_empty());
    app.transcript_cells.pop();
    app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into()))
        .await?;
    app.handle_tui_event(&mut tui, &mut server, TuiEvent::Draw)
        .await?;
    assert_eq!(presented(&tui), [neighbor]);
    server.shutdown().await?;
    insta::assert_snapshot!(
        "conversation_in_offset_rect",
        normalize_snapshot_paths(screen)
    );
    assert!(app.handle_owned_backtrack_event(
        &mut tui,
        &TuiEvent::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL)),
    )?);
    assert_eq!(
        (
            app.transcript_view.is_detailed(),
            tui.is_owned_screen(),
            app.chat_widget.composer_text_with_pending()
        ),
        (false, true, "preserved draft".to_string()),
    );
    // A replacement conversation starts at full width and drops the previous pane's image.
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_with_app_event(init));
    assert_eq!(
        app.render_owned_transcript(&mut tui, outer)?.width,
        outer.width
    );
    assert!(presented(&tui).is_empty());
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn owned_transcript_keeps_text_out_of_the_pet_columns() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    app.transcript_cells = vec![Arc::new(crate::history_cell::PlainHistoryCell::new(vec![
        "x".repeat(/*n*/ 150).into(),
    ]))];
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let size = Size::new(/*width*/ 80, /*height*/ 24);
    app.render_owned_transcript(&mut tui, size)?;
    app.chat_widget
        .set_pet_image_support_for_tests(crate::pets::PetImageSupport::Supported(
            crate::pets::ImageProtocol::Kitty,
        ));
    app.chat_widget
        .install_test_ambient_pet_for_tests(/*animations_enabled*/ false);
    let width = app.chat_widget.history_wrap_width(size.width);
    assert!(width < size.width);
    let bottom = app.render_owned_transcript(&mut tui, size)?;
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    assert!(buffer_text(buffer).contains(&"x".repeat(/*n*/ 60)));
    for y in 0..bottom.y {
        for x in width..size.width {
            assert_eq!(buffer[(x, y)].symbol(), " ");
        }
    }
    let text = buffer_text(buffer);
    tui.terminal.virtual_image_base = Some(0x80_0000);
    app.render_owned_transcript(&mut tui, size)?;
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    assert_eq!(buffer_text(buffer), text);
    let reserved = buffer
        .content
        .chunks(usize::from(size.width))
        .map(|row| {
            row[usize::from(width)..]
                .iter()
                .map(|cell| {
                    if cell.diff_option == ratatui::buffer::CellDiffOption::Skip {
                        '█'
                    } else {
                        ' '
                    }
                })
                .collect::<String>()
        })
        .filter(|row| row.contains('█'))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("virtual_pet_columns", reserved);
    // The fork progress frame paints text without a subsequent pet image pass.
    app.chat_widget.fork_in_progress = true;
    app.render_chat_widget_frame(&mut tui, Size::new(/*width*/ 28, size.height))?;
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    let visible: String = buffer
        .content
        .iter()
        .filter(|cell| cell.diff_option != ratatui::buffer::CellDiffOption::Skip)
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(visible.contains("Forking conversation…"));
    app.chat_widget.fork_in_progress = false;
    app.chat_widget.disable_ambient_pet_for_session();
    app.render_owned_transcript(&mut tui, size)?;
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    assert!(
        buffer
            .content
            .iter()
            .all(|cell| cell.diff_option != ratatui::buffer::CellDiffOption::Skip)
    );
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn owned_details_escape_interrupts_work_without_starting_backtrack() -> Result<()> {
    let (mut app, mut events, _operations) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    attach_thread(&mut app, thread_id);
    app.transcript_cells = vec![user_cell("historical prompt")];
    app.chat_widget
        .apply_external_edit("draft survives interrupt".to_string());
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.open_transcript_overlay(&mut tui);
    app.chat_widget.handle_server_notification(
        ServerNotification::TurnStarted(codex_app_server_protocol::TurnStartedNotification {
            thread_id: thread_id.to_string(),
            turn: codex_app_server_protocol::Turn {
                id: "active-turn".to_string(),
                client_turn_id: None,
                root_turn_id: None,
                items_view: codex_app_server_protocol::TurnItemsView::Full,
                items: Vec::new(),
                status: codex_app_server_protocol::TurnStatus::InProgress,
                error: None,
                started_at: None,
                completed_at: None,
                duration_ms: None,
            },
        }),
        /*replay_kind*/ None,
    );
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
    )
    .await?;
    let interrupts = std::iter::from_fn(|| events.try_recv().ok())
        .filter(|event| matches!(event, AppEvent::CodexOp(AppCommand::Interrupt)))
        .count();
    assert_eq!(
        (
            interrupts,
            app.backtrack.overlay_preview_active,
            app.transcript_view.is_detailed(),
            app.chat_widget.composer_text_with_pending(),
        ),
        (1, false, true, "draft survives interrupt".to_string()),
    );
    tui.set_owned_screen(/*owned*/ false)?;
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn owned_backtrack_keys_edit_the_selected_prompt_and_restore_compact_view() -> Result<()> {
    let (mut app, mut events, _operations) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    attach_thread(&mut app, thread_id);
    app.transcript_cells = vec![user_cell("first"), user_cell("second")];
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.open_transcript_overlay(&mut tui);
    for (code, selected) in [(KeyCode::Esc, 1), (KeyCode::Left, 0), (KeyCode::Right, 1)] {
        assert!(app.handle_owned_backtrack_event(
            &mut tui,
            &TuiEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
        )?);
        assert_eq!(
            (
                app.backtrack.overlay_preview_active,
                app.backtrack.nth_user_message
            ),
            (true, selected)
        );
    }
    assert!(app.handle_owned_backtrack_event(
        &mut tui,
        &TuiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
    )?);
    let selection = std::iter::from_fn(|| events.try_recv().ok()).find_map(|event| match event {
        AppEvent::RevertSessionForPromptEdit {
            thread_id,
            selected_cell,
            prompt,
        } => Some((
            thread_id,
            Arc::ptr_eq(&selected_cell, &app.transcript_cells[1]),
            prompt,
        )),
        _ => None,
    });
    assert_eq!(
        selection,
        Some((
            thread_id,
            true,
            crate::chatwidget::UserMessage::from("second")
        ))
    );
    assert_eq!(
        (
            app.overlay.is_none(),
            app.transcript_view.is_detailed(),
            app.backtrack.overlay_preview_active,
            app.backtrack.base_id,
            tui.is_owned_screen()
        ),
        (true, false, false, None, true),
    );
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn cancelling_owned_backtrack_returns_arrow_keys_to_the_composer() -> Result<()> {
    for input in [
        vec![TuiEvent::Paste("abc".to_string())],
        ['a', 'b', 'c']
            .map(|c| TuiEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)))
            .into(),
    ] {
        let mut app = crate::app::test_support::make_test_app().await;
        attach_thread(&mut app, ThreadId::new());
        app.transcript_cells = vec![user_cell("First prompt"), user_cell("Second prompt")];
        let mut app_server =
            Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_owned_screen(/*owned*/ true)?;
        app.open_transcript_overlay(&mut tui);
        let size = Size::new(/*width*/ 80, /*height*/ 12);
        app.render_owned_transcript(&mut tui, size)?;
        app.handle_tui_event(
            &mut tui,
            &mut app_server,
            TuiEvent::Key(KeyCode::Esc.into()),
        )
        .await?;
        for event in input {
            app.handle_tui_event(&mut tui, &mut app_server, event)
                .await?;
        }
        // An ordinary key cancels preview before reaching the composer. Its arrow-key owner must end
        // with the highlight, without requiring the user to toggle out of detailed presentation.
        // Moving the caret also flushes buffered typing without depending on platform paste timers.
        app.handle_tui_event(
            &mut tui,
            &mut app_server,
            TuiEvent::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        )
        .await?;
        assert_eq!(app.chat_widget.composer_text_with_pending(), "abc");
        for event in [
            TuiEvent::Paste("X".to_string()),
            TuiEvent::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
            TuiEvent::Paste("Y".to_string()),
        ] {
            app.handle_tui_event(&mut tui, &mut app_server, event)
                .await?;
        }
        assert_eq!(app.chat_widget.composer_text_with_pending(), "abXcY");
        assert_eq!(
            (
                app.transcript_view.is_detailed(),
                app.backtrack.primed,
                app.backtrack.overlay_preview_active,
                app.backtrack.base_id,
            ),
            (true, false, false, None),
        );
        assert!(!app.handle_owned_backtrack_event(
            &mut tui,
            &TuiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        )?);
        app.render_owned_transcript(&mut tui, size)?;
        tui.set_owned_screen(/*owned*/ false)?;
        app_server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn owned_search_and_selection_consume_input_before_composer_and_backtrack() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    attach_thread(&mut app, ThreadId::new());
    app.transcript_cells = vec![user_cell("needle in history")];
    app.chat_widget
        .apply_external_edit("composer draft".to_string());
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.open_transcript_overlay(&mut tui);
    app.render_owned_transcript(&mut tui, Size::new(/*width*/ 80, /*height*/ 24))?;
    for event in [
        TuiEvent::Key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)),
        TuiEvent::Paste("needle".to_string()),
    ] {
        assert!(app.handle_owned_transcript_event(&mut tui, &mut app_server, &event)?);
    }
    app.handle_owned_transcript_event(&mut tui, &mut app_server, &TuiEvent::Draw)?;
    app.render_owned_transcript(&mut tui, Size::new(/*width*/ 80, /*height*/ 24))?;
    assert!(
        app.transcript_view
            .search_footer(/*width*/ 80)
            .expect("query footer")
            .0
            .to_string()
            .starts_with("Find: needle")
    );
    let accept = TuiEvent::Key(KeyCode::Enter.into());
    let escape = TuiEvent::Key(KeyCode::Esc.into());
    assert!(app.handle_owned_transcript_event(&mut tui, &mut app_server, &accept)?);
    assert!(!app.transcript_view.is_search_editing());
    assert!(app.transcript_view.has_active_interaction());
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "composer draft"
    );
    assert!(!app.backtrack.overlay_preview_active);
    // Ghostty, iTerm2 and some tmux paths report held keys as Press, not Repeat.
    for kind in [
        crossterm::event::KeyEventKind::Press,
        crossterm::event::KeyEventKind::Repeat,
    ] {
        let repeat = KeyEvent {
            kind,
            ..KeyCode::Enter.into()
        };
        assert!(app.transcript_view.owns_interaction_key(repeat));
        assert!(app.handle_owned_transcript_event(
            &mut tui,
            &mut app_server,
            &TuiEvent::Key(repeat)
        )?);
    }
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "composer draft"
    );
    // Once Find is accepted, modified Enter can still reach configured composer bindings.
    for modifiers in [
        KeyModifiers::SHIFT,
        KeyModifiers::ALT,
        KeyModifiers::CONTROL,
    ] {
        let key = KeyEvent::new(KeyCode::Enter, modifiers);
        assert!(!app.transcript_view.owns_interaction_key(key));
        assert!(!app.handle_owned_transcript_event(
            &mut tui,
            &mut app_server,
            &TuiEvent::Key(key)
        )?);
    }
    // Start and extend a selection through the app, then inspect its copy action without touching
    // the host clipboard. The app's existing clipboard handler is tested with an injected writer.
    for key in [
        KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
    ] {
        assert!(app.handle_owned_transcript_event(
            &mut tui,
            &mut app_server,
            &TuiEvent::Key(key)
        )?);
    }
    let copy_key = KeyEvent::new(KeyCode::Insert, KeyModifiers::CONTROL);
    assert!(app.transcript_view.owns_interaction_key(copy_key));
    let thread_view = app.thread_views.current_mut();
    let copy = thread_view
        .transcript_view
        .handle_key(copy_key, &thread_view.transcript_cells);
    assert!(matches!(copy, Some(ViewAction::Copy(text)) if !text.is_empty()));
    assert!(app.handle_owned_transcript_event(&mut tui, &mut app_server, &escape)?);
    assert!(!app.backtrack.overlay_preview_active);
    assert!(app.handle_owned_transcript_event(&mut tui, &mut app_server, &escape)?);
    assert!(app.transcript_view.is_following());
    assert!(!app.backtrack.overlay_preview_active);
    assert!(!app.handle_owned_transcript_event(&mut tui, &mut app_server, &escape)?);
    assert!(!app.backtrack.overlay_preview_active);
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "composer draft"
    );
    tui.set_owned_screen(/*owned*/ false)?;
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn keyboard_select_mode_preserves_the_draft_and_absorbs_enter_repeat() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    attach_thread(&mut app, ThreadId::new());
    app.transcript_cells = vec![user_cell("select this transcript")];
    app.chat_widget
        .apply_external_edit("composer draft".to_string());
    app.keymap.app.find_transcript = vec![crate::key_hint::KeyBinding::from_event(
        KeyCode::Char('v').into(),
    )];
    app.keymap.pager.find = vec![crate::key_hint::KeyBinding::from_event(
        KeyCode::Enter.into(),
    )];
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.render_owned_transcript(&mut tui, Size::new(/*width*/ 80, /*height*/ 24))?;

    for key in [
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        KeyCode::Char('[').into(),
    ] {
        app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Key(key))
            .await?;
    }
    assert!(app.transcript_view.is_select_mode());

    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyCode::Char('v').into()),
    )
    .await?;
    assert!(app.transcript_view.is_select_mode());
    assert!(!app.transcript_view.is_search_editing());
    app.render_owned_transcript(&mut tui, Size::new(/*width*/ 80, /*height*/ 24))?;
    assert!(tui.terminal.hidden_cursor);
    for event in [
        TuiEvent::Paste("ignored".to_string()),
        TuiEvent::Key(KeyCode::Esc.into()),
    ] {
        app.handle_tui_event(&mut tui, &mut app_server, event)
            .await?;
    }
    assert!(app.transcript_view.is_select_mode());
    assert!(app.backtrack.select_exit_key.is_none());

    for (kind, exit_guard) in [
        (KeyEventKind::Press, true),
        (KeyEventKind::Repeat, false),
        (KeyEventKind::Release, false),
    ] {
        app.handle_tui_event(
            &mut tui,
            &mut app_server,
            TuiEvent::Key(KeyEvent::new_with_kind(
                KeyCode::Enter,
                KeyModifiers::NONE,
                kind,
            )),
        )
        .await?;
        assert_eq!(app.backtrack.select_exit_key.is_some(), exit_guard);
    }
    assert!(!app.transcript_view.is_select_mode());
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "composer draft"
    );

    tui.set_owned_screen(/*owned*/ false)?;
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn inline_select_mode_routes_find_and_returns_to_the_preserved_draft() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    attach_thread(&mut app, ThreadId::new());
    app.transcript_cells = vec![user_cell("needle in history")];
    app.chat_widget
        .apply_external_edit("preserved inline draft".to_string());
    app.keymap = RuntimeKeymap::from_config(&serde_json::from_value(serde_json::json!({
        "global": {"find_transcript": "f4"},
        "pager": {"scroll_down": "f4"}
    }))?)
    .expect("pager motion takes precedence in select mode");
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.open_transcript_overlay(&mut tui);

    for key in [
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        KeyCode::Char('[').into(),
    ] {
        app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Key(key))
            .await?;
    }
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyCode::F(4).into()),
    )
    .await?;
    assert!(matches!(
        &app.overlay,
        Some(Overlay::Transcript(overlay))
            if overlay.is_select_mode() && !overlay.is_search_editing()
    ));
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyCode::F(3).into()),
    )
    .await?;
    assert!(matches!(
        &app.overlay,
        Some(Overlay::Transcript(overlay)) if overlay.is_search_editing()
    ));

    for key in [KeyCode::Esc, KeyCode::Char('q')] {
        app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Key(key.into()))
            .await?;
    }
    assert!(app.overlay.is_none());
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "preserved inline draft"
    );

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn inline_transcript_scroll_burst_moves_once_per_input_on_the_next_frame() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    attach_thread(&mut app, ThreadId::new());
    app.transcript_cells = vec![
        user_cell("Show the log"),
        Arc::new(history_cell::PlainHistoryCell::new(
            (1..=40).map(|i| format!("line {i}").into()).collect(),
        )),
    ];
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.open_transcript_overlay(&mut tui);
    app.handle_backtrack_overlay_event(&mut tui, &mut server, TuiEvent::Draw)?;
    let initial = row_containing(&tui, "line 30");
    for event in [
        // Already at the bottom, so this tick must not cancel a later upward tick.
        mouse(
            MouseEventKind::ScrollDown,
            /*column*/ 1,
            /*row*/ 1,
        ),
        TuiEvent::Key(KeyCode::Up.into()),
        TuiEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Up,
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        )),
        mouse(MouseEventKind::ScrollUp, /*column*/ 1, /*row*/ 1),
    ] {
        app.handle_backtrack_overlay_event(&mut tui, &mut server, event)?;
        assert_eq!(row_containing(&tui, "line 30"), initial);
    }
    app.handle_backtrack_overlay_event(&mut tui, &mut server, TuiEvent::Draw)?;
    assert_eq!(row_containing(&tui, "line 30"), initial + 3);

    // Leaving prompt browsing restores a taller footer before the next frame.
    let last_row = row_containing(&tui, "line 37");
    for event in [
        TuiEvent::Key(KeyCode::Esc.into()),
        TuiEvent::Draw,
        TuiEvent::Key(KeyCode::Esc.into()),
        TuiEvent::Key(KeyCode::PageUp.into()),
        TuiEvent::Draw,
    ] {
        app.handle_backtrack_overlay_event(&mut tui, &mut server, event)?;
    }
    // The previous page ends immediately above the 18 rows that were visible.
    assert_eq!(row_containing(&tui, "line 19"), last_row);

    // Both jumps restore the latest reply, with a different header or footer height.
    for (start, restore) in [(KeyCode::Home, KeyCode::End), (KeyCode::Esc, KeyCode::Esc)] {
        for event in [
            TuiEvent::Key(KeyCode::End.into()),
            TuiEvent::Draw,
            TuiEvent::Key(start.into()),
            TuiEvent::Draw,
            TuiEvent::Key(restore.into()),
            TuiEvent::Key(KeyCode::Up.into()),
            TuiEvent::Draw,
        ] {
            app.handle_backtrack_overlay_event(&mut tui, &mut server, event)?;
        }
        assert_eq!(row_containing(&tui, "line 30"), initial + 1);
    }

    // Dismissing Find restores the shorter browsing footer even while following.
    for event in [
        TuiEvent::Key(KeyCode::Esc.into()),
        TuiEvent::Key(KeyCode::End.into()),
        TuiEvent::Key(KeyCode::Char('/').into()),
        TuiEvent::Draw,
        TuiEvent::Key(KeyCode::Esc.into()),
        TuiEvent::Key(KeyCode::Up.into()),
        TuiEvent::Draw,
    ] {
        app.handle_backtrack_overlay_event(&mut tui, &mut server, event)?;
    }
    assert_eq!(row_containing(&tui, "line 30"), initial + 4);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn inline_scroll_reversal_resumes_following_across_a_prompt_boundary() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    attach_thread(&mut app, ThreadId::new());
    app.transcript_cells = vec![Arc::new(history_cell::PlainHistoryCell::new(
        (1..=18).map(|i| format!("line {i}").into()).collect(),
    ))];
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.open_transcript_overlay(&mut tui);
    app.handle_backtrack_overlay_event(&mut tui, &mut server, TuiEvent::Draw)?;
    let Some(Overlay::Transcript(overlay)) = &mut app.overlay else {
        panic!("expected an open transcript");
    };
    overlay.prepend(vec![user_cell("Show the log")]);
    for event in [
        TuiEvent::Key(KeyCode::Up.into()),
        TuiEvent::Key(KeyCode::Up.into()),
        TuiEvent::Key(KeyCode::Down.into()),
        TuiEvent::Draw,
    ] {
        app.handle_backtrack_overlay_event(&mut tui, &mut server, event)?;
    }
    let Some(Overlay::Transcript(overlay)) = &app.overlay else {
        panic!("expected an open transcript");
    };
    assert!(overlay.is_scrolled_to_bottom());

    // The backend can shrink before the resize notification reaches the event loop.
    let size = tui.terminal.size()?;
    tui.terminal
        .set_screen_size_for_test(Size::new(size.width, size.height - 4));
    for event in [TuiEvent::Key(KeyCode::Up.into()), TuiEvent::Draw] {
        app.handle_tui_event(&mut tui, &mut server, event).await?;
    }
    assert_eq!(row_containing(&tui, "line 17"), size.height - 9);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn inline_transcript_search_draws_and_escape_precedes_backtrack() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    attach_thread(&mut app, ThreadId::new());
    app.transcript_cells = vec![user_cell("older NEEDLE"), user_cell("newer needle")];
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.open_transcript_overlay(&mut tui);
    for event in [
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)),
        TuiEvent::Paste("needle".to_string()),
        TuiEvent::Draw,
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
        TuiEvent::Draw,
    ] {
        app.handle_backtrack_overlay_event(&mut tui, &mut app_server, event)?;
    }
    let rendered = buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
        &tui.terminal,
    ));
    assert!(
        rendered.contains("enter accept"),
        "search advances on the inline overlay draw path"
    );
    app.handle_backtrack_overlay_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyCode::Enter.into()),
    )?;
    assert!(
        matches!(&app.overlay, Some(Overlay::Transcript(overlay)) if overlay.has_active_interaction() && !overlay.is_search_editing())
    );
    // Completing a later split answer must preserve the older, non-default hit.
    app.insert_history_cell(
        &mut tui,
        Box::new(history_cell::AgentMessageCell::new(
            vec!["Introduction".into()],
            /*is_first_line*/ true,
        )),
    );
    app.insert_history_cell(
        &mut tui,
        Box::new(history_cell::new_warning_event("Diagnostic".into())),
    );
    app.handle_consolidate_agent_message(
        &mut tui,
        history_cell::AgentMarkdownCell::new("Introduction and conclusion".into(), &app.config.cwd),
        /*emitted_cells*/ 2,
        ConsolidationScrollbackReflow::IfResizeReflowRan,
        Some(Box::new(history_cell::AgentMessageCell::new(
            vec!["and conclusion".into()],
            /*is_first_line*/ false,
        ))),
    )?;
    app.handle_backtrack_overlay_event(&mut tui, &mut app_server, TuiEvent::Draw)?;
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    let highlighted = buffer
        .content()
        .iter()
        .filter(|cell| cell.modifier.contains(ratatui::style::Modifier::REVERSED))
        .map(ratatui::buffer::Cell::symbol)
        .collect::<String>();
    assert_eq!(highlighted, "NEEDLE");
    assert!(!app.backtrack.overlay_preview_active);
    app.handle_backtrack_overlay_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
    )?;
    assert!(!app.backtrack.overlay_preview_active);
    app.handle_backtrack_overlay_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
    )?;
    assert!(app.backtrack.overlay_preview_active);
    app.close_transcript_overlay(&mut tui);
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn find_owns_editor_chords_without_changing_the_composer_draft() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    app.transcript_cells = vec![user_cell("alpha beta")];
    app.chat_widget
        .apply_external_edit("draft remains intact".to_string());
    app.keymap = RuntimeKeymap::from_config(&serde_json::from_value(serde_json::json!({
        "global": {"find_transcript": "f4", "open_external_editor": "ctrl-g e"},
        "editor": {"move_line_start": "ctrl-x h"},
        "pager": {"find": "f4"}
    }))?)
    .expect("independent query bindings");
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tokio::time::pause();
    for owned in [true, false] {
        tui.set_owned_screen(owned)?;
        if !owned {
            app.open_transcript_overlay(&mut tui);
        }
        for event in [
            TuiEvent::Key(KeyEvent::new(KeyCode::F(4), KeyModifiers::NONE)),
            TuiEvent::Draw,
            TuiEvent::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL)),
            TuiEvent::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
            TuiEvent::Paste("alpha beta".to_string()),
            // A global chord cannot own the next query character.
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            // Configured editor chords use the same query TextArea.
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)),
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE)),
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            TuiEvent::Key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)),
        ] {
            let pasted = matches!(event, TuiEvent::Paste(_));
            app.handle_tui_event(&mut tui, &mut app_server, event)
                .await?;
            if pasted {
                app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Draw)
                    .await?;
                let rendered = buffer_text(
                    crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal),
                );
                assert!(
                    rendered.contains("enter accept"),
                    "Find must resume after pasting over selection"
                );
            }
            if app.key_chord_matcher.is_pending() {
                tokio::time::advance(crate::keymap::CHORD_REVEAL_DELAY).await;
                app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Draw)
                    .await?;
                let rendered = buffer_text(
                    crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal),
                );
                let cursor = tui.terminal.last_known_cursor_pos;
                let query_row = rendered
                    .lines()
                    .nth(usize::from(cursor.y))
                    .expect("visible query caret");
                let hud = tui.shortcut_hud_area.expect("visible editor completions");
                assert!(cursor.x < hud.x);
                assert_eq!(
                    query_row
                        .chars()
                        .take(usize::from(hud.x))
                        .collect::<String>()
                        .trim(),
                    "Find: alpha betax"
                );
                assert!(rendered.contains("h · Move Line Start"), "{rendered}");
            }
        }
        app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Draw)
            .await?;
        let rendered = buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
            &tui.terminal,
        ));
        assert!(
            rendered
                .lines()
                .any(|line| line.trim() == "Find: apha betax")
        );
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "draft remains intact"
        );
        app.handle_tui_event(
            &mut tui,
            &mut app_server,
            TuiEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        )
        .await?;
        assert!(!match &app.overlay {
            Some(Overlay::Transcript(overlay)) => overlay.is_search_editing(),
            _ => app.transcript_view.is_search_editing(),
        });
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "draft remains intact"
        );
        app.close_transcript_overlay(&mut tui);
    }
    tui.set_owned_screen(/*owned*/ false)?;
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn offline_find_closes_before_the_next_ctrl_c_quits() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    app.chat_widget
        .apply_external_edit("offline draft".to_string());
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.open_transcript_overlay(&mut tui);
    app.transcript_view.begin_search();
    app.transcript_view.paste_search("needle");
    app.reconnect.offline = true;
    app.chat_widget.pause_for_disconnect();
    app.render_owned_transcript(&mut tui, Size::new(/*width*/ 80, /*height*/ 24))?;
    let rendered = buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
        &tui.terminal,
    ));
    let cursor = tui.terminal.last_known_cursor_pos;
    assert_eq!(
        rendered.lines().nth(usize::from(cursor.y)).map(str::trim),
        Some("Find: needle")
    );
    assert!(!rendered.contains("⌃c quit"));
    let close = TuiEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(matches!(
        app.handle_tui_event(&mut tui, &mut app_server, close)
            .await?,
        AppRunControl::Continue
    ));
    assert!(!app.transcript_view.is_search_editing());
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "offline draft"
    );
    assert!(app.transcript_view.is_detailed());
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL)),
    )
    .await?;
    assert!(!app.transcript_view.is_detailed());
    let quit = TuiEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(matches!(
        app.handle_tui_event(&mut tui, &mut app_server, quit)
            .await?,
        AppRunControl::Exit(ExitReason::UserRequested)
    ));
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn offline_backtrack_keeps_the_preview_and_draft_without_reverting() -> Result<()> {
    for owned in [true, false] {
        let (mut app, mut events, _operations) = make_test_app_with_channels().await;
        attach_thread(&mut app, ThreadId::new());
        app.transcript_cells = vec![user_cell("earlier prompt"), user_cell("historical prompt")];
        let mut app_server =
            Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_owned_screen(owned)?;
        app.open_transcript_overlay(&mut tui);
        app.handle_tui_event(
            &mut tui,
            &mut app_server,
            TuiEvent::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        )
        .await?;
        app.chat_widget
            .apply_external_edit("offline draft".to_string());
        app.reconnect.offline = true;
        for key in [
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
        ] {
            app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Key(key))
                .await?;
        }
        assert_eq!(app.backtrack.nth_user_message, 0);
        assert!(if owned {
            app.transcript_view.is_detailed()
        } else {
            matches!(&app.overlay, Some(Overlay::Transcript(overlay)) if overlay.is_detailed())
        });
        assert!(matches!(
            app.handle_tui_event(
                &mut tui,
                &mut app_server,
                TuiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            )
            .await?,
            AppRunControl::Continue
        ));
        assert_eq!(
            (
                app.backtrack.overlay_preview_active,
                app.chat_widget.composer_text_with_pending()
            ),
            (true, "offline draft".to_string())
        );
        assert!(
            !std::iter::from_fn(|| events.try_recv().ok())
                .any(|event| matches!(event, AppEvent::RevertSessionForPromptEdit { .. }))
        );
        app.handle_tui_event(
            &mut tui,
            &mut app_server,
            TuiEvent::Key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)),
        )
        .await?;
        assert!(if owned {
            app.transcript_view.is_search_editing()
        } else {
            matches!(&app.overlay, Some(Overlay::Transcript(overlay)) if overlay.is_search_editing())
        });
        for (key, preview_active, draft) in [
            (KeyCode::Esc, true, "offline draft"),
            (
                if owned {
                    KeyCode::Backspace
                } else {
                    KeyCode::Esc
                },
                false,
                if owned {
                    "offline draf"
                } else {
                    "offline draft"
                },
            ),
        ] {
            app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Key(key.into()))
                .await?;
            assert_eq!(app.backtrack.overlay_preview_active, preview_active);
            assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
        }
        tui.set_owned_screen(/*owned*/ false)?;
        app_server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn slash_picker_overlays_history_without_moving_the_transcript_or_composer() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    attach_thread(&mut app, ThreadId::new());
    app.chat_widget.set_model("gpt-test");
    app.chat_widget
        .set_status_line(Some("gpt-test default · /tmp/project".into()));
    app.local_settings.tui.animations = false;
    app.chat_widget
        .set_footer_hint_override(Some(vec![("model".to_string(), "high · fast".to_string())]));
    app.transcript_cells = vec![Arc::new(crate::history_cell::PlainHistoryCell::new(
        (1..=40)
            .map(|row| format!("Transcript row {row:02}: content behind the menu").into())
            .collect(),
    ))];
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    for (width, height) in [(80, 14), (32, 14), (32, 7), (80, 7), (80, 5)] {
        let size = Size::new(width, height);
        tui.terminal.resize(size)?;
        app.chat_widget.apply_external_edit(String::new());
        app.chat_widget.toggle_vim_mode_and_notify();
        app.chat_widget.handle_key_event(KeyCode::Esc.into());
        let slash = KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE);
        assert!(!app.handle_owned_transcript_event(
            &mut tui,
            &mut app_server,
            &TuiEvent::Key(slash),
        )?);
        tokio::time::pause();
        for key in [slash, KeyCode::Char('m').into()] {
            app.chat_widget.handle_key_event(key);
            tokio::time::advance(crate::bottom_pane::ChatComposer::recommended_paste_flush_delay())
                .await;
            app.chat_widget
                .handle_paste_burst_tick(tui.frame_requester());
        }
        tokio::time::resume();
        assert_eq!(app.chat_widget.composer_text_with_pending(), "/m");
        app.chat_widget.toggle_vim_mode_and_notify();
        app.chat_widget
            .handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.render_owned_transcript(&mut tui, size)?;
        app.scroll_transcript(/*rows*/ -3);
        let bottom = app.render_owned_transcript(&mut tui, size)?;
        let cursor = tui.terminal.last_known_cursor_pos;
        let before =
            crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal).clone();

        // Suggestions may cover the gap, but not the single-line composer's top padding.
        let composer_y = cursor.y.saturating_sub(/*rhs*/ 1);
        // Changing the token reopens the menu dismissed above.
        app.chat_widget.apply_external_edit("/mo".to_string());
        app.chat_widget.apply_external_edit("/m".to_string());
        assert_eq!(app.render_owned_transcript(&mut tui, size)?, bottom);
        assert_eq!(tui.terminal.last_known_cursor_pos, cursor);
        let open =
            crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal).clone();
        let open_text = buffer_text(&open);
        if composer_y > 0 {
            let menu_y = open_text
                .lines()
                .position(|line| line.contains("› /model"))
                .expect("available rows show command matches");
            assert!(
                open_text.lines().nth(menu_y).unwrap().contains("gpt-test"),
                "{open_text}"
            );
            let prefix_len = menu_y * usize::from(width);
            assert_eq!(
                &open.content()[..prefix_len],
                &before.content()[..prefix_len]
            );
            assert_ne!(open, before);
        }
        let composer_start = open.index_of(bottom.x, composer_y);
        assert_eq!(
            &open.content()[composer_start..],
            &before.content()[composer_start..]
        );
        if (width, height) == (80, 14) {
            insta::assert_snapshot!("slash_picker_overlays_history", open_text);
        }

        app.chat_widget.apply_external_edit("/mo".to_string());
        assert_eq!(app.render_owned_transcript(&mut tui, size)?, bottom);
        let filtered = buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
            &tui.terminal,
        ));
        assert_eq!(
            filtered
                .lines()
                .take(usize::from(composer_y))
                .any(|line| line.contains("› /model")),
            composer_y > 0,
            "a single command remains visible when the menu has room",
        );
        app.chat_widget.apply_external_edit("/m".to_string());
        app.chat_widget
            .handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.render_owned_transcript(&mut tui, size)?, bottom);
        assert_eq!(tui.terminal.last_known_cursor_pos, cursor);
        app.chat_widget
            .handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.render_owned_transcript(&mut tui, size)?, bottom);
        assert_eq!(
            (
                crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal),
                tui.terminal.last_known_cursor_pos
            ),
            (&before, cursor),
        );
    }
    tui.set_owned_screen(/*owned*/ false)?;
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn double_escape_browses_prompts_without_reverting_and_explains_editing() -> Result<()> {
    let (mut app, mut events, _operations) = make_test_app_with_channels().await;
    app.keymap = RuntimeKeymap::from_config(&toml::from_str(
        "[editor]\nmove_left=[]\nmove_line_start='left h'\n[global]\nopen_transcript='ctrl-x h'\n",
    )?)
    .unwrap();
    attach_thread(&mut app, ThreadId::new());
    app.transcript_cells = vec![
        user_cell("first question"),
        user_cell("second question"),
        user_cell("third question"),
    ];
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let size = Size::new(/*width*/ 80, /*height*/ 16);
    app.render_owned_transcript(&mut tui, size)?;
    for code in [KeyCode::Esc, KeyCode::Esc] {
        app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyEvent::from(code)))
            .await?;
    }
    assert!(app.backtrack.overlay_preview_active);
    assert_eq!(app.backtrack.nth_user_message, 2);
    for key in [
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        KeyCode::Char('h').into(),
    ] {
        app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key))
            .await?;
    }
    assert!(app.transcript_view.is_detailed());
    assert_eq!(app.backtrack.nth_user_message, 2);
    for key in [
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        KeyCode::Char('h').into(),
    ] {
        app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key))
            .await?;
    }
    assert!(!app.transcript_view.is_detailed());

    for (code, index) in [(KeyCode::Left, 1), (KeyCode::Left, 0), (KeyCode::Right, 1)] {
        app.render_owned_transcript(&mut tui, size)?;
        app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(code.into()))
            .await?;
        assert!(!app.key_chord_matcher.is_pending());
        assert_eq!(app.backtrack.nth_user_message, index);
    }
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::RevertSessionForPromptEdit { .. }))
    );
    app.keymap = RuntimeKeymap::defaults();
    app.render_owned_transcript(&mut tui, size)?;
    insta::assert_snapshot!(
        "prompt_navigation",
        normalize_snapshot_paths(buffer_text(
            crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal)
        ))
    );
    app.close_transcript_overlay(&mut tui);
    assert!(!app.backtrack.overlay_preview_active);
    server.shutdown().await?;
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[path = "owned_transcript_browsing_tests.rs"]
mod browsing;

#[tokio::test]
async fn find_refreshes_live_details_before_searching_the_first_query() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    app.local_settings.tui.collapse_turn_details = false;
    crate::chatwidget::tests::helpers::set_active_cell(
        &mut app.chat_widget,
        Box::new(crate::exec_cell::new_active_exec_command(
            "live".into(),
            vec!["printf visible\nprintf needle".into()],
            Vec::new(),
            codex_app_server_protocol::CommandExecutionSource::Agent,
            /*interaction_input*/ None,
            /*animations_enabled*/ false,
        )),
    );
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.render_owned_transcript(&mut tui, Size::new(/*width*/ 80, /*height*/ 24))?;
    assert!(
        !buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
            &tui.terminal
        ))
        .contains("needle")
    );
    app.local_settings.tui.collapse_turn_details = true;
    app.render_owned_transcript(&mut tui, Size::new(80, 24))?;
    let summary = buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
        &tui.terminal,
    ));
    assert!(
        summary.contains("Running")
            && summary.contains("printf visible")
            && !summary.contains("needle"),
        "{summary}"
    );
    crate::app::test_support::enable_side_retention(&mut app)?;
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyCode::F(4).into()),
    )
    .await?;
    assert!(app.transcript_view.is_activity_focused());
    for key in [
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        KeyCode::Char('c').into(),
    ] {
        app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Key(key))
            .await?;
    }
    assert!(!app.transcript_view.is_activity_focused());
    for event in [
        TuiEvent::Key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)),
        TuiEvent::Paste("needle".into()),
        TuiEvent::Draw,
    ] {
        app.handle_tui_event(&mut tui, &mut app_server, event)
            .await?;
    }
    let rendered = buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
        &tui.terminal,
    ));
    assert!(rendered.contains("enter accept"), "{rendered}");
    tui.set_owned_screen(/*owned*/ false)?;
    app.open_transcript_overlay(&mut tui);
    let Some(Overlay::Transcript(overlay)) = &mut app.overlay else {
        panic!("expected transcript overlay");
    };
    overlay.set_presentation(/*detailed*/ false, HistoryRenderMode::Rich);
    for event in [
        TuiEvent::Key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE)),
        TuiEvent::Paste("needle".into()),
        TuiEvent::Draw,
    ] {
        app.handle_tui_event(&mut tui, &mut app_server, event)
            .await?;
    }
    let rendered = buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
        &tui.terminal,
    ));
    assert!(rendered.contains("printf needle"), "{rendered}");
    insta::assert_snapshot!("compact_overlay_finds_hidden_live_text", rendered);
    app_server.shutdown().await?;
    Ok(())
}

pub(in crate::app) fn mouse(kind: MouseEventKind, column: u16, row: u16) -> TuiEvent {
    TuiEvent::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

fn row_containing(tui: &tui::Tui, text: &str) -> u16 {
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    buffer_text(buffer)
        .lines()
        .position(|row| row.contains(text))
        .unwrap() as u16
}

#[tokio::test]
async fn chat_scroll_keys_move_one_wrapped_row_and_preserve_the_draft() -> Result<()> {
    use crossterm::event::KeyEventKind::Press;
    use crossterm::event::KeyEventKind::Release;
    use crossterm::event::KeyEventKind::Repeat;

    let mut app = crate::app::test_support::make_test_app().await;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let size = Size::new(/*width*/ 80, /*height*/ 24);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.local_settings.transcript_mode = tui.transcript_mode();
    attach_thread(&mut app, ThreadId::new());
    let config = serde_json::from_value(serde_json::json!({
        "chat": { "scroll_up": "ctrl-y", "scroll_down": "ctrl-e" },
        "editor": { "yank": "f12", "move_line_end": "end" }
    }))?;
    app.keymap = RuntimeKeymap::from_config(&config).expect("valid chat scroll shortcuts");
    app.local_settings.tui.keymap = config.clone();
    app.thread_views
        .current_mut()
        .chat_widget
        .apply_keymap_update(config, &app.keymap);
    app.chat_widget.apply_external_edit("draft".to_string());
    // One logical line. Two words cannot fit together in the 80-column viewport.
    let paragraph = (1..=40)
        .map(|word| format!("word{word:02}-{word:040}"))
        .collect::<Vec<_>>()
        .join(" ");
    app.transcript_cells = vec![Arc::new(crate::history_cell::PlainHistoryCell::new(vec![
        paragraph.into(),
    ]))];
    app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Left.into()))
        .await?;
    app.render_owned_transcript(&mut tui, size)?;
    let cursor = tui.terminal.last_known_cursor_pos;
    let initial_row = row_containing(&tui, "word35");
    for (key, kind, offset) in [
        ('y', Press, 1),
        ('y', Repeat, 2),
        ('y', Release, 2),
        ('e', Press, 1),
        ('e', Repeat, 0),
        ('e', Repeat, 0),
    ] {
        let event = KeyEvent::new_with_kind(KeyCode::Char(key), KeyModifiers::CONTROL, kind);
        app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(event))
            .await?;
        app.render_owned_transcript(&mut tui, size)?;
        assert_eq!(
            row_containing(&tui, "word35"),
            initial_row + offset,
            "{event:?}"
        );
        assert_eq!(app.transcript_view.is_following(), offset == 0);
        assert_eq!(app.chat_widget.composer_text_with_pending(), "draft");
        assert_eq!(tui.terminal.last_known_cursor_pos, cursor);
    }
    Ok(())
}

#[tokio::test]
async fn fullscreen_composer_mouse_copy_and_input_ownership() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    app.local_settings.tui.copy_on_select = CopyOnSelect::Never;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let size = tui.terminal.size()?;
    app.transcript_cells = vec![user_cell("transcript text")];
    app.chat_widget.apply_external_edit("hello world".into());
    app.render_owned_transcript(&mut tui, size)?;
    let end = tui.terminal.last_known_cursor_pos;
    let x = end.x - 11;
    let y = end.y;
    for event in [
        mouse(Down(Left), x, y),
        mouse(Drag(Left), x + 5, y),
        mouse(Up(Left), x + 5, y),
    ] {
        assert!(app.handle_owned_transcript_event(&mut tui, &mut server, &event)?);
    }
    assert!(!app.transcript_view.has_active_interaction());
    app.start_right_click_paste(
        &mut tui,
        crossterm::event::MouseEvent {
            kind: Down(Right),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        },
        ClipboardPasteContext::Composer,
    );
    assert!(!tui.clipboard.is_busy());
    app.render_owned_transcript(&mut tui, size)?;
    let cursor = tui.terminal.last_known_cursor_pos;
    let draft = app.chat_widget.capture_thread_input_state();
    for event in [
        mouse(Up(Right), x + 2, y),
        mouse(Down(Right), /*column*/ 0, y),
        mouse(Down(Right), size.width, y),
        mouse(Down(Right), x, y - 1),
        mouse(Down(Right), x, y + 1),
    ] {
        assert!(!app.handle_composer_copy_event(&mut tui, &event, |_, _| unreachable!()));
    }
    let copy_events = [
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::SUPER)),
        TuiEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        TuiEvent::Key(KeyEvent::new(KeyCode::Insert, KeyModifiers::CONTROL)),
        mouse(Down(Right), x + 2, y),
    ];
    let mut selection_frames = Vec::new();
    for (index, event) in copy_events.iter().enumerate() {
        // Each confirmed copy clears the selection, so select again for the next gesture.
        if index > 0 {
            for event in [
                mouse(Down(Left), x, y),
                mouse(Drag(Left), x + 5, y),
                mouse(Up(Left), x + 5, y),
            ] {
                assert!(app.handle_owned_transcript_event(&mut tui, &mut server, &event)?);
            }
        }
        for result in [
            Err("clipboard unavailable".to_string()),
            Ok(crate::clipboard_copy::CopyStatus::Unconfirmed),
            Ok(crate::clipboard_copy::CopyStatus::Confirmed),
        ] {
            assert!(app.handle_composer_copy_event(&mut tui, event, |_, text| {
                assert_eq!(text, "hello");
                result.clone()
            }));
            app.render_owned_transcript(&mut tui, size)?;
            let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
            let rendered_draft = (x..x + 11)
                .map(|column| buffer[(column, y)].symbol())
                .collect::<String>();
            let selection = (x..x + 11)
                .map(|column| {
                    if buffer[(column, y)]
                        .modifier
                        .contains(ratatui::style::Modifier::REVERSED)
                    {
                        '^'
                    } else {
                        '·'
                    }
                })
                .collect::<String>();
            let cleared = result == Ok(crate::clipboard_copy::CopyStatus::Confirmed);
            assert_eq!(
                (
                    app.chat_widget.capture_thread_input_state(),
                    tui.terminal.last_known_cursor_pos,
                    selection.as_str(),
                ),
                (
                    draft.clone(),
                    cursor,
                    if cleared {
                        "···········"
                    } else {
                        "^^^^^······"
                    },
                )
            );
            let gesture = match event {
                TuiEvent::Mouse(_) => "right-click",
                TuiEvent::Key(key) if key.code == KeyCode::Insert => "ctrl-insert",
                TuiEvent::Key(key) if key.modifiers == KeyModifiers::SUPER => "cmd-c",
                _ => "ctrl-c",
            };
            selection_frames.push(format!(
                "{gesture} {result:?}\n{rendered_draft}\n{selection}"
            ));
        }
    }
    assert_eq!(app.chat_widget.capture_thread_input_state(), draft);
    app.render_owned_transcript(&mut tui, size)?;
    assert!(row_containing(&tui, "Copied 5 chars to host clipboard") < y);
    insta::assert_snapshot!(
        "fullscreen_composer_right_click_copy",
        format!(
            "{}\n\n{}",
            selection_frames.join("\n\n"),
            normalize_snapshot_paths(buffer_text(
                crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal)
            ))
        )
    );

    app.chat_widget.handle_key_event(KeyCode::Char('x').into());
    for event in &copy_events {
        assert!(!app.handle_composer_copy_event(&mut tui, event, |_, _| unreachable!()));
    }
    assert_eq!(app.chat_widget.composer_text_with_pending(), "hellox world");

    // A transcript drag that crosses into the composer remains a transcript selection.
    let transcript_y = row_containing(&tui, "transcript text");
    for event in [
        mouse(Down(Left), /*column*/ 1, transcript_y),
        mouse(Drag(Left), x + 3, y),
        mouse(Up(Left), x + 3, y),
    ] {
        app.handle_owned_transcript_event(&mut tui, &mut server, &event)?;
        app.render_owned_transcript(&mut tui, size)?;
        let caret = tui.terminal.last_known_cursor_pos;
        // The selection hint can move the draft by one row.
        let mut draft = app.chat_widget.composer_text_with_pending();
        if !tui.terminal.hidden_cursor && caret.y == row_containing(&tui, &draft) {
            draft.insert(usize::from(caret.x - x), '│');
        }
        insta::allow_duplicates! {
            insta::assert_snapshot!(draft, @"hellox│ world");
        }
    }
    assert!(app.transcript_view.has_selection_range());
    for event in &copy_events {
        assert!(!app.handle_composer_copy_event(&mut tui, event, |_, _| unreachable!()));
    }

    let y = tui.terminal.last_known_cursor_pos.y;
    // A fresh composer click takes ownership away from the transcript selection.
    app.handle_owned_transcript_event(&mut tui, &mut server, &mouse(Down(Left), x, y))?;
    assert!(!app.transcript_view.has_active_interaction());
    for kind in [Drag(Left), Up(Left)] {
        app.handle_owned_transcript_event(&mut tui, &mut server, &mouse(kind, x + 5, y))?;
    }
    assert!(app.chat_widget.side_draft().1.edit_target().replaces_text());
    crate::app::test_support::enable_side_retention(&mut app)?;
    app.sidebar_mut()
        .show(sidebar::SidebarContent::Chooser, sidebar::PaneFocus::Main);
    let only = KeyEvent::from(KeyCode::Char('o'));
    let leader = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
    for key in [leader, only, only] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key))).await?;
    }
    app.chat_widget.flush_pending_composer_input();
    assert!(app.sidebar_is_hidden());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "hellox world");
    app.chat_widget.apply_external_edit("/".into());
    assert!(!app.chat_widget.no_modal_or_popup_active());
    app.render_owned_transcript(&mut tui, size)?;
    let y = tui.terminal.last_known_cursor_pos.y;
    assert!(app.handle_owned_transcript_event(&mut tui, &mut server, &mouse(Down(Left), x, y))?);
    app.handle_owned_transcript_event(&mut tui, &mut server, &mouse(Drag(Left), x + 1, y))?;
    assert!(app.chat_widget.no_modal_or_popup_active());
    app.chat_widget.open_feature_enable_prompt(Feature::Collab);
    for event in &copy_events {
        assert!(
            !app.handle_composer_copy_event(&mut tui, event, |_, _| panic!(
                "modals own copy input"
            ))
        );
    }
    assert!(!app.handle_owned_transcript_event(&mut tui, &mut server, &mouse(Down(Left), x, y))?);
    server.shutdown().await?;
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn user_turn_redraw_handles_terminal_shrink_without_resize_event() -> Result<()> {
    let (mut app, _events, mut ops) = make_test_app_with_channels().await;
    attach_thread(&mut app, ThreadId::new());
    app.local_settings.tui.animations = false;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let backend_size = tui.terminal.size()?;
    tui.terminal
        .resize(Size::new(backend_size.width, backend_size.height + 13))?;

    app.chat_widget
        .apply_external_edit("resize regression".into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let turn = std::iter::from_fn(|| ops.try_recv().ok())
        .find(|op| matches!(op, AppCommand::UserTurn { .. }))
        .expect("Enter submits a user turn");
    Box::pin(app.handle_event(&mut tui, &mut server, AppEvent::CodexOp(turn))).await?;

    assert_eq!(tui.terminal.last_known_screen_size, backend_size);
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    assert_eq!(buffer.area, Rect::from(backend_size));
    server.shutdown().await?;
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn inline_confirmation_preserves_compact_viewport_without_replaying_history() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    attach_thread(&mut app, ThreadId::new());
    app.local_settings.tui.animations = false;
    app.chat_widget
        .apply_external_edit("preserved draft".to_string());
    app.transcript_cells = vec![user_cell("Completed conversation behind the confirmation")];
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ false)?;
    let size = Size::new(/*width*/ 80, /*height*/ 24);
    app.show_replace_thread_goal_confirmation(
        ThreadId::new(),
        crate::goal_files::GoalDraft {
            objective: "A replacement goal".to_string(),
            ..Default::default()
        },
    );
    app.render_chat_widget_frame(&mut tui, size)?;
    assert!(tui.terminal.viewport_area.height < size.height);
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    app.render_chat_widget_frame(&mut tui, size)?;
    assert!(tui.terminal.viewport_area.height < size.height);
    assert!(!app.has_emitted_history_lines);
    assert!(
        buffer_text(crate::custom_terminal::test_support::last_rendered_buffer(
            &tui.terminal
        ))
        .contains("preserved draft")
    );
    Ok(())
}

#[tokio::test]
async fn fullscreen_composer_scrolls_without_moving_caret_or_transcript() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let size = Size::new(/*width*/ 60, /*height*/ 24);
    tui.terminal.resize(size)?;
    app.transcript_cells = vec![Arc::new(crate::history_cell::PlainHistoryCell::new(
        (1..=40).map(|n| format!("History {n:02}").into()).collect(),
    ))];
    let draft = (1..=35)
        .map(|n| format!("Prompt {n:02} 界"))
        .collect::<Vec<_>>()
        .join("\n");
    app.chat_widget.apply_external_edit(draft.clone());
    let bottom = app.render_owned_transcript(&mut tui, size)?;
    assert!(bottom.y > 0);
    let caret = tui.terminal.last_known_cursor_pos;
    let original = app.chat_widget.capture_thread_input_state();
    let mut frames = Vec::new();
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    frames.push(format!("Following caret\n{}", buffer_text(buffer)));
    let wheel = mouse(MouseEventKind::ScrollUp, caret.x, caret.y);
    for _ in 0..3 {
        assert!(app.handle_owned_transcript_event(&mut tui, &mut server, &wheel)?);
    }
    assert_eq!(app.chat_widget.capture_thread_input_state(), original);
    assert_eq!(app.render_owned_transcript(&mut tui, size)?, bottom);
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    let rendered = buffer_text(buffer);
    assert!(!rendered.contains("Prompt 35"), "{rendered}");
    assert!(rendered.contains("History 40"), "{rendered}");
    frames.push(format!("Wheel up\n{rendered}"));

    // The new draft key is applied at the real caret even while that caret is offscreen.
    app.chat_widget.handle_key_event(KeyCode::Left.into());
    app.render_owned_transcript(&mut tui, size)?;
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    assert!(buffer_text(buffer).contains("Prompt 35"));
    frames.push(format!("Edit at caret\n{}", buffer_text(buffer)));
    // Returning from an external editor restores the caret even for a same-length edit.
    app.chat_widget.handle_key_event(KeyCode::Right.into());
    app.render_owned_transcript(&mut tui, size)?;
    let caret = tui.terminal.last_known_cursor_pos;
    for _ in 0..3 {
        assert!(app.handle_owned_transcript_event(
            &mut tui,
            &mut server,
            &mouse(MouseEventKind::ScrollUp, caret.x, caret.y),
        )?);
    }
    app.chat_widget
        .apply_external_edit(draft.replace("Prompt", "Edited"));
    app.render_owned_transcript(&mut tui, size)?;
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    assert!(buffer_text(buffer).contains("Edited 35"));

    // Pasting while browsing also resumes following, without inserting into a visible earlier row.
    let caret = tui.terminal.last_known_cursor_pos;
    for _ in 0..3 {
        assert!(app.handle_owned_transcript_event(
            &mut tui,
            &mut server,
            &mouse(MouseEventKind::ScrollUp, caret.x, caret.y),
        )?);
    }
    app.chat_widget.handle_paste(" pasted here".to_string());
    app.render_owned_transcript(&mut tui, size)?;
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    let rendered = buffer_text(buffer);
    assert!(
        rendered
            .lines()
            .any(|line| line.contains("Edited 35") && line.contains("pasted here")),
        "{rendered}"
    );
    frames.push(format!("Paste at caret\n{rendered}"));

    // A shorter screen still leaves a usable composer.
    let small = Size::new(/*width*/ 40, /*height*/ 10);
    tui.terminal.resize(small)?;
    app.render_owned_transcript(&mut tui, small)?;
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    frames.push(format!("Short screen\n{}", buffer_text(buffer)));
    insta::assert_snapshot!(
        "fullscreen_prompt_wheel",
        normalize_snapshot_paths(frames.join("\n\n"))
    );
    server.shutdown().await?;
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn composer_thumbnails_follow_draft_deletion_and_resize() -> Result<()> {
    use crate::custom_terminal::test_support::last_rendered_buffer;
    use crate::pets::ImageProtocol;
    use crate::pets::PetImageSupport;
    use crate::pets::PetImageUnsupportedReason;

    let dir = tempfile::tempdir()?;
    let banner = dir.path().join("banner.png");
    let portrait = dir.path().join("portrait.png");
    let red = image::Rgba([255, 0, 0, 255]);
    image::RgbaImage::from_pixel(/*width*/ 400, /*height*/ 1, red).save(&banner)?;
    // The replacement JPEG needs 36 MiB of RGB pixels at full resolution.
    let replacement = dir.path().join("photo.jpg");
    image::RgbImage::from_pixel(4096, 3072, image::Rgb([64; 3])).save(&replacement)?;

    for owned in [false, true] {
        image::RgbaImage::new(/*width*/ 4, /*height*/ 400).save(&portrait)?;
        let mut app = crate::app::test_support::make_test_app().await;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_owned_screen(owned)?;
        app.chat_widget
            .set_pet_image_support_for_tests(PetImageSupport::Supported(ImageProtocol::Kitty));
        app.chat_widget
            .attach_images([portrait.clone()], ClipboardPasteContext::Composer);
        app.chat_widget.handle_key_event(KeyCode::Home.into());
        app.chat_widget
            .attach_images([banner.clone()], ClipboardPasteContext::Composer);
        app.chat_widget.handle_key_event(KeyCode::End.into());
        app.chat_widget
            .attach_images([banner.clone()], ClipboardPasteContext::Composer);

        let narrow = Size::new(/*width*/ 20, /*height*/ 24);
        let mut frames = crate::tui::test_support::record_frame_requests(&mut tui);
        app.render_chat_widget_frame(&mut tui, narrow)?;
        while tui.retained_images.len() < 2 {
            frames.recv().await.unwrap();
            app.render_chat_widget_frame(&mut tui, narrow)?;
        }
        let placements = &tui.retained_images;
        assert_eq!(placements.len(), 2);
        let pixels = &placements[0].image.pixels;
        // The whole panorama fits in a single pixel row inside the outlined tile.
        assert_eq!(
            pixels.pixels().filter(|pixel| **pixel == red).count(),
            (pixels.width() - 2) as usize
        );
        let clear = &placements[1].image.pixels;
        assert_eq!(
            clear.get_pixel(clear.width() / 2, clear.height() / 2),
            clear.get_pixel(/*x*/ 1, /*y*/ 1)
        );
        assert_ne!(
            clear.get_pixel(/*x*/ 0, /*y*/ 0),
            clear.get_pixel(/*x*/ 1, /*y*/ 1)
        );

        let buffer = last_rendered_buffer(&tui.terminal);
        assert!(buffer_text(buffer).contains("+1"));
        if owned {
            // The terminal paints graphics after its text buffer. Mark their footprints
            // for this snapshot of the strip and the first editable line.
            let mut strip = buffer.clone();
            for placement in placements {
                for position in placement.area.positions() {
                    strip[position].set_symbol("░");
                }
            }
            let snapshot = buffer_text(&strip)
                .lines()
                .skip(usize::from(placements[0].area.y - strip.area.y))
                .take(6)
                .collect::<Vec<_>>()
                .join("\n");
            insta::assert_snapshot!("composer_thumbnail_strip", snapshot);
        }

        let wide = Size::new(/*width*/ 60, /*height*/ 24);
        app.render_chat_widget_frame(&mut tui, wide)?;
        assert_eq!(tui.retained_images.len(), 3);
        let portrait_image = tui.retained_images[1].image.clone();
        app.chat_widget.handle_key_event(KeyCode::Home.into());
        app.chat_widget.handle_key_event(KeyCode::Delete.into());
        app.render_chat_widget_frame(&mut tui, wide)?;
        assert_eq!(tui.retained_images.len(), 2);
        assert_eq!(tui.retained_images[0].image.pixels, portrait_image.pixels);
        // A draft submits the current file, even if it was replaced since attachment.
        std::fs::copy(&replacement, &portrait)?;
        app.render_chat_widget_frame(&mut tui, wide)?;
        assert_eq!(tui.retained_images.len(), 1);
        while tui.retained_images.len() < 2 {
            frames.recv().await.unwrap();
            app.render_chat_widget_frame(&mut tui, wide)?;
        }
        let updated = &tui.retained_images[0].image.pixels;
        assert_eq!(
            *updated.get_pixel(updated.width() / 2, updated.height() / 2),
            image::Rgba([64, 64, 64, 255])
        );
        // A cached tile still observes the independent encoded-file limit.
        std::fs::File::options()
            .write(true)
            .open(&portrait)?
            .set_len(32 * 1024 * 1024 + 1)?;
        assert!(crate::transcript_image::local::ImageFile::at(&portrait).is_none());
        app.render_chat_widget_frame(&mut tui, wide)?;
        assert_eq!(tui.retained_images.len(), 1);
        // Both insufficient height and an unsupported terminal leave the references editable.
        for (height, support) in [
            (5, PetImageSupport::Supported(ImageProtocol::Kitty)),
            (
                24,
                PetImageSupport::Unsupported(PetImageUnsupportedReason::Terminal),
            ),
        ] {
            app.chat_widget.set_pet_image_support_for_tests(support);
            app.render_chat_widget_frame(&mut tui, Size::new(wide.width, height))?;
            assert!(tui.retained_images.is_empty());
            assert!(
                buffer_text(last_rendered_buffer(&tui.terminal)).contains("[Image #1][Image #2]")
            );
        }
        tui.set_owned_screen(/*owned*/ false)?;
    }
    Ok(())
}

#[tokio::test]
async fn fullscreen_composer_remote_images_leave_an_editable_prompt_row() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let size = Size::new(/*width*/ 60, /*height*/ 12);
    tui.terminal.resize(size)?;
    app.transcript_cells = vec![Arc::new(crate::history_cell::PlainHistoryCell::new(vec![
        "History stays visible".into(),
    ]))];
    app.chat_widget
        .apply_external_edit("Edit this prompt".to_string());
    app.chat_widget.set_remote_image_urls(
        (1..=12)
            .map(|n| Arc::<str>::from(format!("https://example.com/image-{n}.png")))
            .collect(),
    );
    let bottom = app.render_owned_transcript(&mut tui, size)?;
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    let rendered = buffer_text(buffer);
    assert!(bottom.y > 0);
    assert!(rendered.contains("Edit this prompt"), "{rendered}");
    let mut frames = vec![format!("Draft\n{rendered}")];
    app.chat_widget.handle_key_event(KeyCode::Home.into());
    for (key, label) in [
        (KeyCode::Up, "[Image #12]"),
        (KeyCode::Up, "[Image #11]"),
        (KeyCode::Delete, "[Image #11]"),
        (KeyCode::Down, "Edit this prompt"),
    ] {
        app.chat_widget.handle_key_event(key.into());
        app.render_owned_transcript(&mut tui, size)?;
        let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
        let rendered = buffer_text(buffer);
        assert!(rendered.contains(label), "{key:?}: {rendered}");
        assert!(rendered.contains("Edit this prompt"), "{key:?}: {rendered}");
        frames.push(format!("{key:?}\n{rendered}"));
    }
    assert_eq!(
        app.chat_widget.remote_image_urls(),
        (1..=12)
            .filter(|n| *n != 11)
            .map(|n| Arc::<str>::from(format!("https://example.com/image-{n}.png")))
            .collect::<Vec<_>>()
    );
    insta::assert_snapshot!(
        "fullscreen_prompt_remote_images",
        normalize_snapshot_paths(frames.join("\n\n"))
    );

    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn clickable_transcript_foreground_follows_mouse_motion() -> Result<()> {
    use ratatui::style::Modifier;
    use ratatui::style::Stylize;

    let mut app = crate::app::test_support::make_test_app().await;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let size = Size::new(/*width*/ 80, /*height*/ 28);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.transcript_cells = vec![
        user_cell("See https://prompt.example/ for context."),
        Arc::new(history_cell::AgentMarkdownCell::new(
            "Plain text. [guide](https://example.com/docs) [日本語](https://example.com/ja).\n\na\u{200b}b [more](https://example.com/more)\n\n| Item |\n| --- |\n| [Table guide](https://example.com/table) |".into(),
            app.config.cwd.as_path(),
        )),
        Arc::new(history_cell::empty_mcp_output()),
    ];
    app.insert_history_cell(
        &mut tui,
        Box::new(history_cell::new_warning_event("Example warning".into())),
    );
    let mut status = HyperlinkLine::default();
    status.push_span("PR #42".underlined(), Some("https://example.com/pull/42"));
    app.chat_widget.set_status_line(Some(status.into()));
    app.chat_widget
        .apply_external_edit("https://draft.example/".into());
    crate::chatwidget::tests::helpers::set_active_cell(
        &mut app.chat_widget,
        Box::new(crate::exec_cell::new_active_exec_command(
            "hover".into(),
            vec!["printf sample".into()],
            Vec::new(),
            codex_app_server_protocol::CommandExecutionSource::Agent,
            /*interaction_input*/ None,
            /*animations_enabled*/ false,
        )),
    );

    let render = |app: &mut App, tui: &mut tui::Tui| -> Result<Buffer> {
        crate::terminal_palette::with_test_default_colors(/*colors*/ None, || {
            app.render_owned_transcript(tui, size)
        })?;
        Ok(tui.terminal.previous_buffer().clone())
    };
    let rest = render(&mut app, &mut tui)?;
    let text = crate::terminal_hyperlinks::strip_osc8(&buffer_text(&rest));
    let position = |label| {
        text.lines()
            .enumerate()
            .find_map(|(row, line)| {
                let (prefix, _) = line.split_once(label)?;
                Some(ratatui::layout::Position::new(
                    prefix.chars().count() as u16,
                    row as u16,
                ))
            })
            .unwrap_or_else(|| panic!("Missing {label} in {text}"))
    };
    let plain = position("Plain text");
    let draft = position("https://draft.example/");
    let move_to = |point: ratatui::layout::Position, modifiers| {
        TuiEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: point.x,
            row: point.y,
            modifiers,
        })
    };
    app.handle_tui_event(&mut tui, &mut server, move_to(draft, KeyModifiers::NONE))
        .await?;
    assert_eq!(render(&mut app, &mut tui)?[draft], rest[draft]);

    let footer = |buf: &Buffer| buffer_text(buf).lines().next_back().unwrap().to_owned();
    let mut styles = Vec::new();
    let mut redraws = crate::tui::test_support::record_frame_requests(&mut tui);
    for (label, columns, modifiers) in [
        ("https://prompt.example/", 1, KeyModifiers::NONE),
        ("guide", 1, KeyModifiers::NONE),
        ("日本語", 6, KeyModifiers::NONE),
        // The zero-width space in the source keeps this row from getting a terminal marker.
        ("more", 1, KeyModifiers::NONE),
        ("Table guide", 1, KeyModifiers::NONE),
        ("MCP docs", 1, KeyModifiers::NONE),
        ("Running", 1, KeyModifiers::NONE),
        ("1 warning", 1, KeyModifiers::NONE),
        ("1 warning", 1, KeyModifiers::CONTROL),
        ("PR #42", 1, KeyModifiers::NONE),
    ] {
        let start = position(if label == "日本語" { "日" } else { label });
        let area = Rect::new(start.x, start.y, columns, /*height*/ 1);
        // KeyModifiers displays Control differently across platforms.
        let name = if modifiers == KeyModifiers::CONTROL {
            format!("{label} (Ctrl)")
        } else {
            label.to_string()
        };
        for pointer in area.positions() {
            while redraws.try_recv().is_ok() {}
            app.handle_tui_event(&mut tui, &mut server, move_to(pointer, modifiers))
                .await?;
            assert!(redraws.try_recv().is_ok(), "enter {name} at {pointer:?}");
            let hover = render(&mut app, &mut tui)?;
            assert_eq!(hover[plain], rest[plain]);
            assert!(buffer_text(&hover).contains("1 warning"));
            match label {
                "guide" => assert!(footer(&hover).contains("https://example.com/docs")),
                "日本語" => assert!(footer(&hover).contains("https://example.com/ja")),
                "PR #42" => assert!(buffer_text(&hover).contains("  https://example.com/pull/42")),
                "Running" | "1 warning" => assert_eq!(footer(&hover), footer(&rest)),
                _ => {}
            }
            let is_control = matches!(label, "Running" | "1 warning");
            for target in area.positions() {
                let mut expected = rest[target].clone();
                if is_control {
                    expected.fg = hover[target].fg;
                } else {
                    expected.modifier.remove(Modifier::UNDERLINED);
                }
                assert_eq!(hover[target], expected, "{name} at {pointer:?}");
            }
            if pointer == start && !is_control {
                styles.push(format!(
                    "{name}: underline {} → {}",
                    rest[start].modifier.contains(Modifier::UNDERLINED),
                    hover[start].modifier.contains(Modifier::UNDERLINED),
                ));
            } else if pointer == start {
                styles.push(format!(
                    "{name}: {:?} → {:?}",
                    rest[start].fg, hover[start].fg
                ));
            }

            app.handle_tui_event(&mut tui, &mut server, move_to(plain, KeyModifiers::NONE))
                .await?;
            let leave = render(&mut app, &mut tui)?;
            assert_eq!(footer(&leave), footer(&rest));
            for target in area.positions() {
                assert_eq!(leave[target], rest[target]);
            }
        }
    }
    app.observe_pointer(&mut tui, &move_to(position("guide"), KeyModifiers::NONE));
    app.chat_widget.show_paste_pending();
    assert!(footer(&render(&mut app, &mut tui)?).contains("Review the draft"));
    insta::assert_snapshot!(styles.join("\n"));
    server.shutdown().await?;
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn link_preview_tracks_repaint_without_mouse_motion() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    let size = Size::new(/*width*/ 54, /*height*/ 12);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.transcript_view.document_links = true;
    preferences::set_document_links(preferences::DocumentLinks::Local);
    app.chat_widget.apply_external_edit("draft".into());
    app.chat_widget.set_status_line(Some("Ready".into()));
    let mut previews = Vec::new();
    let mut layout = None;
    for text in [
        "[Guide](./src/guide.rs#L3C2-L5C4)",
        "[Guide](codex://threads/019e60fc-0518-7c21-9596-980fe97225ba)",
        "[Guide](https://user:secret@example.org/docs?q=1#part)",
        "[Guide](https://documents.trusted.example.a-very-long-subdomain.attacker.example/a)",
        "Plain text",
    ] {
        app.transcript_cells = vec![Arc::new(history_cell::AgentMarkdownCell::new(
            text.into(),
            app.config.cwd.as_path(),
        ))];
        if layout.is_none() {
            let bottom = app.render_owned_transcript(&mut tui, size)?;
            layout = Some((bottom, tui.terminal.last_known_cursor_pos));
            let (area, _) = app.transcript_view.visible_document_links().next().unwrap();
            app.observe_pointer(&mut tui, &mouse(MouseEventKind::Moved, area.x, area.y));
        }
        let bottom = app.render_owned_transcript(&mut tui, size)?;
        assert_eq!(layout, Some((bottom, tui.terminal.last_known_cursor_pos)));
        let screen = buffer_text(tui.terminal.previous_buffer());
        assert!(screen.contains("draft"));
        previews.push(screen.lines().next_back().unwrap().to_owned());
    }
    insta::assert_snapshot!(previews.join("\n"), @"
      ./src/guide.rs:3:2-5:4
      codex://threads/019e60fc-0518-7c21-9596-980fe97225ba
      https://example.org/docs?q=1#part
      …sted.example.a-very-long-subdomain.attacker.example
      Ready
    ");
    Ok(())
}

#[tokio::test]
async fn footer_selection_defers_warning_clicks_and_preserves_the_draft() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    app.local_settings.tui.copy_on_select = CopyOnSelect::Never;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let size = tui.terminal.size()?;
    app.chat_widget
        .apply_external_edit("draft stays here".into());
    let url = "https://docs.example.invalid/troubleshooting/mcp/oauth/sign-in/this-is-a-long-reference-for-terminal-copy";
    let padding = "\n".repeat(8);
    let message = format!("Example warning\n{url}\nNext line{padding}Last line");
    app.insert_history_cell(&mut tui, Box::new(history_cell::new_warning_event(message)));
    app.render_owned_transcript(&mut tui, size)?;
    let draft = app.chat_widget.capture_thread_input_state();
    let cursor = tui.terminal.last_known_cursor_pos;
    let buffer = crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal);
    let badge = buffer
        .area
        .positions()
        .find(|position| buffer[*position].symbol() == "⚠")
        .unwrap();
    for event in [
        mouse(Down(Left), badge.x, badge.y),
        mouse(Drag(Left), badge.x + 11, badge.y),
        mouse(Up(Left), badge.x + 11, badge.y),
    ] {
        assert!(app.handle_rendered_selection_event(&mut tui, &event)?);
        assert!(!app.chat_widget.keymap_contexts().is_warnings());
    }
    app.render_owned_transcript(&mut tui, size)?;
    assert_eq!(
        (
            app.chat_widget.capture_thread_input_state(),
            tui.terminal.last_known_cursor_pos
        ),
        (draft, cursor)
    );
    {
        let mut selection = app.chat_widget.rendered_selection.borrow_mut();
        let crate::rendered_selection::RenderedSelection { view, cells, .. } = &mut *selection;
        assert!(view.selected_text(cells).unwrap().contains("warning"));
    }
    insta::assert_snapshot!(
        "fullscreen_footer_selection",
        normalize_snapshot_paths(buffer_text(
            crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal)
        ))
    );
    assert!(app.handle_rendered_selection_event(
        &mut tui,
        &TuiEvent::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
    )?);
    // Dismissal consumes the first Escape, and a stationary click still opens the warning viewer.
    for event in [
        mouse(Down(Left), badge.x + 2, badge.y),
        mouse(Up(Left), badge.x + 2, badge.y),
    ] {
        assert!(app.handle_rendered_selection_event(&mut tui, &event)?);
    }
    assert!(app.chat_widget.keymap_contexts().is_warnings());
    app.render_owned_transcript(&mut tui, size)?;
    let body = app.chat_widget.rendered_selection.borrow().areas[0];
    assert!(
        !app.handle_rendered_selection_event(&mut tui, &mouse(Down(Left), body.x, body.y - 1))?
    );
    let end_row = row_containing(&tui, "Next line");
    for event in [
        mouse(Down(Left), body.x, body.y + 1),
        mouse(Drag(Left), body.x + 4, end_row),
        mouse(Up(Left), body.x + 4, end_row),
    ] {
        assert!(app.handle_rendered_selection_event(&mut tui, &event)?);
    }
    let mut selection = app.chat_widget.rendered_selection.borrow_mut();
    let crate::rendered_selection::RenderedSelection { view, cells, .. } = &mut *selection;
    assert_eq!(view.selected_text(cells), Some(format!("{url}\nNext")));
    drop(selection);
    let page = KeyCode::PageDown.into();
    assert!(!app.handle_rendered_selection_event(&mut tui, &TuiEvent::Key(page))?);
    app.chat_widget.handle_key_event(page);
    app.render_owned_transcript(&mut tui, size)?;
    assert!((body.y..body.bottom()).contains(&row_containing(&tui, "Last line")));
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}
