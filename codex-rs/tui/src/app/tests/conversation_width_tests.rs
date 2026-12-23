#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn max_conversation_width_caps_the_owned_pane_without_moving_it() {
    let mut app = make_test_app().await;
    let wide = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 160, /*height*/ 24,
    );
    assert_eq!(app.conversation_area(wide), wide);

    app.local_settings.tui.max_conversation_width = Some(80);
    assert_eq!(app.conversation_area(wide), Rect { width: 80, ..wide });
    let narrower = Rect { width: 62, ..wide };
    assert_eq!(app.conversation_area(narrower), narrower);

    let inset = Rect::new(
        /*x*/ 20, /*y*/ 2, /*width*/ 100, /*height*/ 16,
    );
    let tui = crate::tui::test_support::make_test_tui().unwrap();
    app.prepare_conversation(wide, Some(inset), &tui.frame_requester());
    assert_eq!(app.conversation_area(wide), Rect { width: 80, ..inset });
    assert_eq!(
        app.conversation_area(narrower),
        inset.intersection(narrower)
    );
}

#[tokio::test]
async fn max_conversation_width_caps_the_inline_frame_without_resizing_the_terminal() -> Result<()>
{
    let mut app = make_test_app().await;
    app.local_settings.tui.max_conversation_width = Some(80);
    for (width, expected_width) in [(160, 80), (112, 80), (62, 62)] {
        let size = Size::new(width, /*height*/ 28);
        let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
        let area = app.render_chat_widget_frame(&mut tui, size)?;
        assert_eq!(area.width, expected_width);
        assert_eq!(tui.terminal.viewport_area.width, width);
    }
    Ok(())
}

#[tokio::test]
async fn max_conversation_width_keeps_fullscreen_shell_links_on_continuation_rows() -> Result<()> {
    use crate::exec_cell::CommandOutput;
    use crate::exec_cell::new_active_exec_command;
    use codex_app_server_protocol::CommandExecutionSource;

    let url = "https://example.invalid/reports/alpha-bravo-charlie-delta-echo-foxtrot-golf";
    let mut cell = new_active_exec_command(
        "shell".into(),
        vec!["./link".into()],
        Vec::new(),
        CommandExecutionSource::UserShell,
        /*interaction_input*/ None,
        /*animations_enabled*/ false,
    );
    cell.complete_call(
        "shell",
        CommandOutput::new(/*exit_code*/ 0, format!("\x1b[4m{url}\x1b[0m")),
        std::time::Duration::ZERO,
    );

    let mut app = make_test_app().await;
    app.local_settings.tui.max_conversation_width = Some(40);
    app.transcript_cells = vec![Arc::new(cell)];
    let size = Size::new(/*width*/ 120, /*height*/ 24);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    tui.set_owned_screen(/*owned*/ true)?;
    let colors = crate::terminal_probe::DefaultColors {
        fg: (224, 224, 224),
        bg: (20, 20, 20),
    };
    let render = |app: &mut App, tui: &mut tui::Tui| {
        crate::terminal_palette::with_test_default_colors(colors, || {
            app.render_owned_transcript(tui, size)
        })
    };
    render(&mut app, &mut tui)?;
    let screen = crate::terminal_hyperlinks::strip_osc8(&transcript_composer::buffer_text(
        tui.terminal.previous_buffer(),
    ));
    let (row, continuation) = screen
        .lines()
        .enumerate()
        .skip_while(|(_, line)| !line.contains("https://"))
        .nth(1)
        .expect("second row of shell URL");
    let column = continuation
        .find(|ch: char| !ch.is_whitespace())
        .expect("URL fragment");
    assert_eq!(
        app.transcript_view
            .link_at(column as u16, row as u16)
            .as_deref(),
        Some(url),
    );
    let idle = tui.terminal.previous_buffer().clone();
    let hover = mouse(MouseEventKind::Moved, column as u16, row as u16);
    app.observe_pointer(&mut tui, &hover);
    render(&mut app, &mut tui)?;
    let hovered = tui.terminal.previous_buffer();
    let changed = idle
        .area
        .positions()
        .filter(|&p| p.y < size.height - 1 && idle[p].modifier != hovered[p].modifier)
        .map(|p| crate::terminal_hyperlinks::strip_osc8(hovered[p].symbol()))
        .collect::<String>();
    insta::assert_snapshot!(changed, @"https://example.invalid/reports/alpha-bravo-charlie-delta-echo-foxtrot-golf");
    let screen = transcript_composer::buffer_text(hovered);
    insta::assert_snapshot!(screen.lines().next_back().unwrap(), @"  https://example.invalid/reports/alpha…");
    app.observe_pointer(&mut tui, &TuiEvent::FocusLost);
    render(&mut app, &mut tui)?;
    assert_eq!(tui.terminal.previous_buffer(), &idle);
    Ok(())
}

#[tokio::test]
async fn split_status_lines_reflow_across_focus_switches() -> Result<()> {
    use crate::bottom_pane::StatusLineItem;
    use ratatui::style::Modifier;
    use ratatui::text::Line;

    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let primary = server.start_thread(&app.config).await?;
    let main = primary.session.thread_id;
    app.enqueue_primary_thread_session(primary.session, primary.turns)
        .await?;
    let side = ThreadId::new();
    let channel = ThreadEventChannel::new(/*capacity*/ 1);
    channel.store.lock().await.set_session(
        test_thread_session(side, app.config.cwd.to_path_buf()),
        Vec::new(),
    );
    app.threads.thread_event_channels.insert(side, channel);
    app.threads
        .side_threads
        .insert(side, SideThreadState::new(main));
    app.sidebar_mut().show(
        sidebar::SidebarContent::Chat(side),
        sidebar::PaneFocus::Main,
    );
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;

    let main_status = "MainStatusSummaryForThePrimaryWorkspaceContext MainStatusDetailsForThePrimaryWorkspaceContext";
    let side_status = "SideStatusSummaryText SideStatusDetails";
    let mut frames = Vec::new();
    for (index, (focused, width, height)) in [
        (main, 100, 24),
        (side, 100, 24),
        (main, 100, 24),
        (main, 130, 24),
    ]
    .into_iter()
    .enumerate()
    {
        if app.current_displayed_thread_id() != Some(focused) {
            app.select_agent_thread(&mut tui, &mut server, focused)
                .await?;
            drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        }
        assert_eq!(app.current_displayed_thread_id(), Some(focused));
        enable_side_retention(&mut app)?;
        app.local_settings.tui.animations = false;
        let size = Size::new(width, height);
        // Resize refreshes the active native status, so install the fixture after reflow.
        side_frame(&mut app, &mut tui, size)?;
        let (name, draft, status) = if focused == main {
            ("Main", "main draft", main_status)
        } else {
            ("Side", "side draft", side_status)
        };
        app.chat_widget.setup_status_line(
            vec![StatusLineItem::ModelName],
            /*use_theme_colors*/ false,
        );
        app.chat_widget
            .set_status_line(Some(Line::from(status).into()));
        app.chat_widget.apply_external_edit(draft.into());
        if index == 0 {
            // Seed the main conversation before focusing the side chat.
            continue;
        }

        let frame = side_frame(&mut app, &mut tui, size)?;
        assert!(
            frame.contains("main draft") && frame.contains("side draft"),
            "{frame}"
        );
        let divider = app.conversation_frame.divider_area().expect("split pane");
        let buffer = tui.terminal.previous_buffer();
        let mut rows = vec![format!("{name} focused at {width}x{height}")];
        for (prefix, start, end) in [
            ("MainStatus", 0, divider.x),
            ("SideStatus", divider.right(), width),
        ] {
            for y in 0..height {
                let text: String = (start..end).map(|x| buffer[(x, y)].symbol()).collect();
                if text.trim_start().starts_with(prefix) {
                    let muted = buffer[(start + 2, y)].modifier.contains(Modifier::DIM);
                    let style = if muted { "muted" } else { "normal" };
                    rows.push(format!("{style} {}", text.trim()));
                }
            }
        }
        frames.push(rows.join("\n"));
    }
    insta::assert_snapshot!(frames.join("\n\n"), @"
    Side focused at 100x24
    muted MainStatusSummaryForThePrimaryWorkspaceContext
    muted MainStatusDetailsForThePrimaryWorkspaceContext
    normal SideStatusSummaryText
    normal SideStatusDetails

    Main focused at 100x24
    normal MainStatusSummaryForThePrimaryWorkspaceContext
    normal MainStatusDetailsForThePrimaryWorkspaceContext
    muted SideStatusSummaryText
    muted SideStatusDetails

    Main focused at 130x24
    normal MainStatusSummaryForThePrimaryWorkspaceContext
    normal MainStatusDetailsForThePrimaryWorkspaceContext
    muted SideStatusSummaryText SideStatusDetails
    ");

    app.local_settings.tui.max_conversation_width = Some(40);
    app.chat_widget.local_settings.tui.max_conversation_width = Some(40);
    app.transcript_cells = vec![Arc::new(AgentMarkdownCell::new(
        "The main answer keeps its line breaks when the side chat has focus.".into(),
        app.config.cwd.as_path(),
    ))];
    let size = Size::new(/*width*/ 130, /*height*/ 24);
    let answer = |frame: &str| {
        frame
            .lines()
            .map(|row| row.split_once('│').map_or(row, |(main, _)| main).trim())
            .skip_while(|row| !row.contains("The main answer"))
            .take(2)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let focused = answer(&side_frame(&mut app, &mut tui, size)?);
    insta::assert_snapshot!(focused, @"
    • The main answer keeps its line breaks
    when the side chat has focus.
    ");
    app.select_agent_thread(&mut tui, &mut server, side).await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(app.current_displayed_thread_id(), Some(side));
    assert_eq!(answer(&side_frame(&mut app, &mut tui, size)?), focused);

    // The companion stays mounted while the focused conversation changes motion settings.
    app.enqueue_thread_notification(main, turn_started_notification(main, "main-turn"))
        .await?;
    app.local_settings.tui.effects.progress = true;
    for animations in [true, false] {
        app.local_settings.tui.animations = animations;
        let frame = side_frame(&mut app, &mut tui, size)?;
        let prefix = frame
            .lines()
            .find_map(|line| line.split_once("Working ("))
            .expect("companion status")
            .0;
        assert_eq!(!prefix.trim().is_empty(), animations, "{frame}");
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn max_conversation_width_reloads_on_resume_picker_exit() -> Result<()> {
    let mut app = make_test_app().await;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let size = Size::new(/*width*/ 160, /*height*/ 24);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.harness_overrides.show_raw_agent_reasoning = Some(true);
    app.config.show_raw_agent_reasoning = true;
    for (config, expected_width, show_raw) in [
        (
            "default_permissions = 'server-only'\nshow_raw_agent_reasoning = false\n[tui]\nmax_conversation_width = 80\n",
            80,
            false,
        ),
        ("[tui]\nmax_conversation_width = 120\n", 120, true),
        ("[tui]\n", 160, true),
    ] {
        std::fs::write(app.config.codex_home.join("config.toml"), config)?;
        Box::pin(app.apply_resume_picker_selection(
            &mut tui,
            &mut server,
            crate::resume_picker::SessionSelection::Exit,
        ))
        .await?;
        assert_eq!(app.config.show_raw_agent_reasoning, show_raw);
        let composer_area = app.render_chat_widget_frame(&mut tui, size)?;
        assert_eq!(
            (
                composer_area.width,
                app.chat_widget.history_wrap_width(size.width),
            ),
            (expected_width, expected_width),
        );
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn max_conversation_width_keeps_full_access_dialog_centered_over_capped_backdrop()
-> Result<()> {
    let mut app = make_test_app().await;
    app.local_settings.tui.max_conversation_width = Some(20);
    let preset = codex_utils_approval_presets::builtin_approval_presets()
        .into_iter()
        .find(|preset| preset.id == "full-access")
        .unwrap();
    app.chat_widget.open_full_access_confirmation(
        preset, /*return_to_permissions*/ true, /*profile_selection*/ None,
    );
    let size = Size::new(/*width*/ 120, /*height*/ 20);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    let area = app.render_chat_widget_frame(&mut tui, size)?;
    assert_eq!(area.width, 20);
    let mut buffer =
        crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal).clone();
    // Mask the capped backdrop's platform-dependent footer. Everything outside
    // it should be blank except for the centered warning.
    ratatui::widgets::Widget::render(ratatui::widgets::Clear, area, &mut buffer);
    insta::assert_snapshot!(transcript_composer::buffer_text(&buffer));
    Ok(())
}

#[tokio::test]
async fn max_conversation_width_replays_inline_history_on_resume_picker_exit() -> Result<()> {
    let mut app = make_test_app().await;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let size = Size::new(/*width*/ 100, /*height*/ 24);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    app.handle_draw_pre_render(&mut tui, size)?;
    app.transcript_cells = vec![Arc::new(AgentMarkdownCell::new(
        "existing history ".repeat(5),
        app.config.cwd.as_path(),
    ))];
    let wide = app.render_transcript_lines_for_reflow(size.width).lines;
    let narrow = app.render_transcript_lines_for_reflow(/*width*/ 40).lines;
    assert!(wide.len() < narrow.len());

    // A cap above the terminal width changes the preference, but not the layout.
    for (cap, expected) in [(120, vec![]), (40, narrow), (120, wide)] {
        std::fs::write(
            app.config.codex_home.join("config.toml"),
            format!("[tui]\nmax_conversation_width = {cap}\n"),
        )?;
        Box::pin(app.apply_resume_picker_selection(
            &mut tui,
            &mut server,
            crate::resume_picker::SessionSelection::Exit,
        ))
        .await?;
        app.handle_draw_pre_render(&mut tui, size)?;
        assert_eq!(tui.pending_history_lines_for_test(), expected);
        tui.clear_pending_history_lines();
    }
    server.shutdown().await?;
    Ok(())
}
