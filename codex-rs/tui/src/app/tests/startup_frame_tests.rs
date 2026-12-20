//! Startup handoff preserves the loading frame until replayed cells can replace it.

use super::*;
use crate::chatwidget::tests::helpers::normalize_agent_center_snapshot;
use crate::chatwidget::tests::helpers::normalize_snapshot_paths;
use crate::custom_terminal::test_support::last_rendered_buffer;
use crate::history_cell::HistoryRenderMode;
use crate::startup_draft::tests::quiet_startup_test_pump;
use pretty_assertions::assert_eq;

fn frame_text(tui: &tui::Tui) -> String {
    last_rendered_buffer(&tui.terminal)
        .content
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect()
}

#[tokio::test]
async fn getting_started_disappears_on_first_submission() -> Result<()> {
    for (input, show_tooltips) in [("Hello", true), ("Hello", false), ("/model", true)] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_owned_screen(/*owned*/ true)?;
        app.chat_widget.local_settings.tui.show_tooltips = show_tooltips;
        let started = AppServerStartedThread {
            session: test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf()),
            turns: Vec::new(),
            blocks_direct_input: false,
            task_tools_available: false,
        };
        app.chat_widget.mark_fresh_task(&started);
        app.chat_widget.handle_thread_session(started.session);
        app.chat_widget
            .restore_user_message_to_composer(input.into());

        let mut render = |app: &mut App| {
            while let Ok(event) = events.try_recv() {
                if let AppEvent::InsertHistoryCell(cell) = event {
                    app.insert_history_cell(&mut tui, cell);
                }
            }
            let area = Rect::new(
                /*x*/ 0, /*y*/ 0, /*width*/ 80, /*height*/ 16,
            );
            app.sync_owned_transcript(area.width);
            let mut buffer = Buffer::empty(area);
            let view = app.thread_views.current_mut();
            view.transcript_view
                .render(area, &mut buffer, &view.transcript_cells);
            normalize_snapshot_paths(transcript_composer::buffer_text(&buffer).trim_end())
        };
        let draft = render(&mut app);
        assert_eq!(draft.contains("To get started"), show_tooltips);
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
        let submitted = render(&mut app);
        assert!(!submitted.contains("To get started"));
        if input == "Hello" && show_tooltips {
            insta::assert_snapshot!(format!("Draft\n{draft}\n\nSubmitted\n{submitted}"));
        }
        tui.set_owned_screen(/*owned*/ false)?;
    }
    Ok(())
}

#[tokio::test]
async fn getting_started_survives_startup_notices_until_queued_command_runs() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut startup = crate::startup_draft::tests::startup_test_pump_with_input("/model");
    startup.flush_pending_events(&mut tui).await?;
    let mut draft = Some(startup.into_draft());
    let mut confirmed = true;

    app.chat_widget.local_settings.tui.show_tooltips = true;
    app.chat_widget
        .set_feature_enabled(Feature::CliDaybreak, /*enabled*/ true);
    let mut session = test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf());
    set_chatgpt_auth(&mut app.chat_widget);
    session.model = "unlisted-model".into();
    app.harness_overrides.model = Some(session.model.clone());
    app.pending_startup_thread_start = true;
    session.daybreak_enabled = true;
    let started = AppServerStartedThread {
        session,
        turns: Vec::new(),
        blocks_direct_input: false,
        task_tools_available: false,
    };
    let mut server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    app.handle_startup_thread_started(&mut server, Ok(started))
        .await?;
    while let Ok(event) = events.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = event {
            app.insert_history_cell(&mut tui, cell);
        }
    }
    assert!(app.transcript_cells.iter().any(|cell| {
        lines_to_single_string(&cell.display_lines(/*width*/ 80)).contains("Daybreak is on")
    }));
    assert!(app.transcript_cells.iter().any(|cell| {
        lines_to_single_string(&cell.display_lines(/*width*/ 80))
            .contains("model list doesn't include")
    }));
    let guidance_visible = |app: &App| {
        app.chat_widget
            .active_cell_transcript_lines(/*width*/ 80)
            .is_some_and(|lines| lines_to_single_string(&lines).contains("To get started"))
    };
    assert!(guidance_visible(&app));

    app.chat_widget
        .restore_startup_input_when_ready(&mut draft, &mut confirmed);
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::FetchModels { .. }))
    );
    assert!(!guidance_visible(&app));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn startup_draft_shortcut_guide_stays_inside_the_conversation() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    app.local_settings.tui.animations = false;
    app.local_settings.tui.keymap.editor.move_line_end =
        Some(codex_config::types::KeybindingsSpec::One(
            codex_config::types::KeybindingSpec("f12 e".into()),
        ));
    let size = Size::new(/*width*/ 100, /*height*/ 24);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    tui.set_owned_screen(/*owned*/ true)?;
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    let workspace = &mut app.agents_overview.workspace;
    workspace.replace_view(view);
    workspace.focus_center();
    let dock_width = 50;
    workspace.width = Some(dock_width);
    let mut draft = crate::startup_draft::tests::startup_test_pump(
        [TuiEvent::Key(KeyCode::F(12).into())].into_iter(),
    );
    draft.command_center = app.draft_command_center(&tui, /*name*/ None);
    draft.apply_settings(&app.local_settings, app.config.cwd.as_path());
    tokio::time::pause();
    draft.flush_pending_events(&mut tui).await?;
    tokio::time::advance(crate::keymap::CHORD_REVEAL_DELAY).await;
    draft.show(&mut tui)?;

    let guide = tui.shortcut_hud_area.expect("visible shortcut guide");
    let chat = app.workspace_chat_area(size.into());
    assert_eq!(guide.intersection(chat), guide);
    let buffer = last_rendered_buffer(&tui.terminal);
    let row = (dock_width..guide.right())
        .map(|x| buffer[(x, guide.y)].symbol())
        .collect::<String>();
    insta::assert_snapshot!(row, @"│               ─ f12 ──────────────────────────");
    Ok(())
}

#[tokio::test]
async fn owned_startup_hides_tip_in_transcript() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    app.local_settings.tui.show_tooltips = true;
    app.local_settings.tui.animations = false;
    let session = test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf());
    let session_info = new_session_info(
        &app.config,
        &app.local_settings,
        &session.model,
        &session.model,
        &session,
        /*is_first_event*/ false,
        Some("Use /mcp to list configured MCP tools.".into()),
        /*auth_plan*/ None,
    );
    app.transcript_cells = vec![
        Arc::new(session_info),
        Arc::new(AgentMessageCell::new(
            vec!["Conversation continues here.".into()],
            /*is_first_line*/ true,
        )),
    ];
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.chat_widget
        .set_status_line(Some("GPT-5.6-Sol default · /tmp/project".into()));
    let mut snapshots = Vec::new();
    for width in [80, 32] {
        let size = Size::new(width, /*height*/ 20);
        tui.screen_size_for_event(&TuiEvent::Resize(size))?;
        app.render_owned_transcript(&mut tui, size)?;
        let buffer = last_rendered_buffer(&tui.terminal);
        let screen = buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .map(|row| {
                row.iter()
                    .map(ratatui::buffer::Cell::symbol)
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n");
        snapshots.push(format!("{width} columns\n{screen}"));
    }
    insta::assert_snapshot!(
        "startup_tip_in_transcript",
        normalize_snapshot_paths(normalize_agent_center_snapshot(snapshots.join("\n\n"))),
    );
    // The source remains available to terminal scrollback in both presentation modes.
    for mode in [HistoryRenderMode::Rich, HistoryRenderMode::Raw] {
        let lines = app.transcript_cells[0].display_lines_for_mode(/*width*/ 80, mode);
        let text = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Use /mcp"));
        assert_eq!(text.contains("model:"), mode == HistoryRenderMode::Raw);
        assert!(!text.contains('╭'));
    }
    app.transcript_view.begin_search();
    app.render_owned_transcript(&mut tui, Size::new(/*width*/ 80, /*height*/ 20))?;
    assert!(!frame_text(&tui).contains("Use /mcp"));
    app.open_transcript_overlay(&mut tui);
    app.render_owned_transcript(&mut tui, Size::new(/*width*/ 80, /*height*/ 20))?;
    assert!(!frame_text(&tui).contains("Use /mcp"));
    app.apply_raw_output_mode(&mut tui, /*enabled*/ true, /*notify*/ false);
    app.render_owned_transcript(&mut tui, Size::new(/*width*/ 80, /*height*/ 20))?;
    assert!(!frame_text(&tui).contains("Use /mcp"));
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn owned_startup_preserves_loading_until_resume_replay_is_applied() -> Result<()> {
    for items in [
        Vec::new(),
        vec![ThreadItemPayload::AgentMessage {
            file_environment: None,
            moderation: None,
            id: "answer".into(),
            text: "Retained **answer** after resume.".into(),
            phase: None,
            memory_citation: None,
            delivery: None,
            questions: None,
            intelligent_ui: None,
        }],
    ] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        app.local_settings.tui.show_tooltips = false;
        let mut app_server = crate::start_embedded_app_server_for_picker(&app.config).await?;
        let backend_id = app_server.backend_id();
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_owned_screen(/*owned*/ true)?;
        let thread_id = ThreadId::new();
        let mut startup = quiet_startup_test_pump();
        startup.apply_settings(&app.local_settings, app.config.cwd.as_path());
        startup.update_session_selection(
            &mut tui,
            &SessionSelection::Resume(crate::resume_picker::SessionTarget {
                backend_id,
                path: None,
                thread_id,
                cwd: None,
                history_mode: None,
            }),
        )?;
        let loading = last_rendered_buffer(&tui.terminal).clone();
        let loading_cursor = tui.terminal.last_known_cursor_pos;
        assert!(frame_text(&tui).contains("Resuming session…"));

        let has_answer = !items.is_empty();
        let turns = if has_answer {
            vec![test_turn("resumed-turn", TurnStatus::Completed, items)]
        } else {
            Vec::new()
        };
        app.enqueue_primary_thread_session(
            test_thread_session(thread_id, app.config.cwd.to_path_buf()),
            turns,
        )
        .await?;
        let mut draft = Some(startup.into_draft());
        assert!(!events.is_empty());
        assert!(app.transcript_cells.is_empty());
        while !events.is_empty() {
            app.render_startup_frame(&mut tui, &events)?;
            assert_eq!(last_rendered_buffer(&tui.terminal), &loading);
            assert_eq!(tui.terminal.last_known_cursor_pos, loading_cursor);
            let event = events.try_recv()?;
            let control = Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
            assert!(matches!(control, AppRunControl::Continue));
        }
        app.chat_widget.restore_startup_draft_when_ready(&mut draft);
        app.render_startup_frame(&mut tui, &events)?;
        assert!(draft.is_none());
        let rendered = frame_text(&tui);
        assert!(!rendered.contains("Resuming session…"));
        if has_answer {
            assert!(rendered.contains("Retained answer after resume."));
        } else {
            assert!(rendered.contains("OpenAI Codex"));
        }
        tui.set_owned_screen(/*owned*/ false)?;
        app_server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn owned_startup_renders_visible_decisions_and_overview_before_pending_events() -> Result<()>
{
    for overview in [false, true] {
        let (mut app, events, _ops) = make_test_app_with_channels().await;
        app.app_event_tx
            .send(AppEvent::BeginInitialHistoryReplayBuffer);
        if overview {
            let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
            app.chat_widget.show_bottom_pane_view(Box::new(view));
        } else {
            let preset = codex_utils_approval_presets::builtin_approval_presets()
                .into_iter()
                .find(|preset| preset.id == "auto")
                .expect("auto preset");
            app.chat_widget
                .open_windows_sandbox_enable_prompt(preset, /*profile_selection*/ None);
        }
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_owned_screen(/*owned*/ true)?;
        assert!(!events.is_empty());
        app.render_startup_frame(&mut tui, &events)?;
        assert!(frame_text(&tui).contains(if overview {
            "Agent command center"
        } else {
            "sandbox"
        }));
        tui.set_owned_screen(/*owned*/ false)?;
    }
    Ok(())
}

#[tokio::test]
async fn inline_startup_still_renders_with_pending_history() -> Result<()> {
    let (mut app, events, _ops) = make_test_app_with_channels().await;
    app.app_event_tx
        .send(AppEvent::BeginInitialHistoryReplayBuffer);
    app.chat_widget
        .apply_external_edit("inline startup draft".into());
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.render_startup_frame(&mut tui, &events)?;
    assert!(frame_text(&tui).contains("inline startup draft"));
    Ok(())
}
