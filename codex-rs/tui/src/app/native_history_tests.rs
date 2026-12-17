//! Native output preserves ordering, quota warning visibility, and replay consistency.

use super::*;
use codex_app_server_protocol::DynamicToolCallOutputContentItem;
use codex_app_server_protocol::DynamicToolCallStatus;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn quota_warnings_are_emitted_once_and_survive_native_replay() -> Result<()> {
    for initial_replay in [false, true] {
        let (mut app, mut events, _ops) = crate::app::tests::make_test_app_with_channels().await;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        if initial_replay {
            app.begin_initial_history_replay_buffer();
        }
        app.insert_history_cell(
            &mut tui,
            Box::new(history_cell::new_warning_event("Hidden diagnostic".into())),
        );
        let quota: codex_app_server_protocol::RateLimitSnapshot =
            serde_json::from_value(serde_json::json!({
                "primary": {"usedPercent": 80, "windowDurationMins": 300},
            }))?;
        for _ in 0..2 {
            app.chat_widget.on_rate_limit_snapshot(Some(quota.clone()));
            while let Ok(event) = events.try_recv() {
                if let AppEvent::InsertHistoryCell(cell) = event {
                    app.insert_history_cell(&mut tui, cell);
                }
            }
        }
        app.finish_initial_history_replay_buffer(&mut tui);
        let inserted = tui.pending_history_lines_for_test();
        insta::allow_duplicates! {
            insta::assert_snapshot!("native_quota_warning", inserted.iter().map(|line| line.line.to_string()).collect::<Vec<_>>().join("\n"));
        }
        assert_eq!(
            app.render_transcript_lines_for_reflow(/*width*/ 80).lines,
            inserted
        );
        app.flush_native_history(&mut tui);
        assert_eq!(tui.pending_history_lines_for_test(), inserted);
        assert_eq!(history_cell::warning_count(&app.transcript_cells), 2);
    }
    Ok(())
}

#[tokio::test]
async fn mcp_tool_call_progress_stays_visible_above_the_active_command() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    let size = Size::new(/*width*/ 80, /*height*/ 24);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    assert!(!tui.is_owned_screen());
    app.chat_widget.local_settings.tui.animations = false;
    let calls = history_cell::ActiveMcpCalls::default();
    let call = |tool: &str| {
        history_cell::new_active_mcp_tool_call(
            tool.into(),
            history_cell::McpInvocation {
                server: "warehouse".into(),
                environment_id: None,
                tool: tool.into(),
                arguments: Some(serde_json::json!({})),
            },
            /*animations_enabled*/ false,
        )
    };
    calls.start(call("query"));
    app.insert_history_cell(&mut tui, Box::new(calls.clone()));
    crate::chatwidget::tests::helpers::begin_exec(&mut app.chat_widget, "command", "sleep 5");
    calls.update_progress("query", "Scanning".into());
    let frame = crate::app::test_support::side_frame(&mut app, &mut tui, size)?;
    insta::assert_snapshot!(frame.trim_start().lines().take(4).collect::<Vec<_>>().join("\n"), @"
    • Calling warehouse.query({})
      └ Scanning

    • Running sleep 5
    ");
    assert!(tui.pending_history_lines_for_test().is_empty());

    // A standalone result should also be visible while the earlier call blocks scrollback.
    let mut export = call("export");
    export.complete(Duration::ZERO, Err("cancelled".into()));
    app.insert_history_cell(&mut tui, Box::new(export));
    let frame = crate::app::test_support::side_frame(&mut app, &mut tui, size)?;
    assert!(frame.contains("warehouse.export"));
    assert!(tui.pending_history_lines_for_test().is_empty());

    calls.complete("query", Duration::ZERO, Err("cancelled".into()));
    assert_eq!(app.native_history.live_mcp_rows().count(), 2);
    app.flush_native_history(&mut tui);
    let printed = tui.pending_history_lines_for_test();
    assert_eq!(
        printed,
        app.render_transcript_lines_for_reflow(size.width).lines
    );
    let frame = crate::app::test_support::side_frame(&mut app, &mut tui, size)?;
    assert!(!frame.contains("warehouse"));
    assert!(frame.contains("Running sleep 5"));
    Ok(())
}

#[tokio::test]
async fn settled_tool_precedes_queued_output_and_is_not_emitted_twice() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let item = |status| ThreadItemPayload::DynamicToolCall {
        id: "lookup".into(),
        namespace: None,
        tool: "lookup".into(),
        arguments: serde_json::json!({}),
        status,
        success: None,
        duration_ms: None,
        content_items: Some(vec![DynamicToolCallOutputContentItem::InputText {
            text: "unique result".into(),
        }]),
    };
    let cell =
        history_cell::DynamicToolCallCell::from_item(item(DynamicToolCallStatus::InProgress))
            .unwrap();
    // Stale in-progress history is not in the live queue and cannot hide later context.
    app.transcript_cells.push(Arc::new(cell.clone()));
    app.transcript_cells
        .push(Arc::new(history_cell::PlainHistoryCell::new(vec![
            "past context".into(),
        ])));
    let mut command = crate::exec_cell::new_active_exec_command(
        "cmd".into(),
        vec!["build".into()],
        Vec::new(),
        codex_app_server_protocol::CommandExecutionSource::UnifiedExecStartup,
        /*interaction_input*/ None,
        /*animations_enabled*/ false,
    );
    app.insert_history_cell(&mut tui, Box::new(command.clone()));
    tui.clear_pending_history_lines();
    app.insert_history_cell(&mut tui, Box::new(cell.clone()));
    app.flush_native_history(&mut tui);
    assert!(tui.pending_history_lines_for_test().is_empty());
    // Nothing in the split answer has printed. Replaying here would clear shell
    // scrollback and re-emit "past context" while the tool still blocks output.
    app.insert_history_cell(
        &mut tui,
        Box::new(history_cell::AgentMessageCell::new(
            vec!["Introduction".into()],
            /*is_first_line*/ true,
        )),
    );
    app.insert_history_cell(
        &mut tui,
        Box::new(history_cell::new_error_event("Paste failed".into())),
    );
    app.handle_consolidate_agent_message(
        &mut tui,
        history_cell::AgentMarkdownCell::new("Introduction and conclusion".into(), &app.config.cwd),
        /*emitted_cells*/ 2,
        crate::app_event::ConsolidationScrollbackReflow::IfResizeReflowRan,
        Some(Box::new(history_cell::AgentMessageCell::new(
            vec!["and conclusion".into()],
            /*is_first_line*/ false,
        ))),
    )?;
    assert!(tui.pending_history_lines_for_test().is_empty());
    assert!(!app.transcript_reflow.has_pending_reflow());
    // A long-lived tool must not lose output queued behind it.
    for index in 0..4097 {
        app.insert_history_cell(
            &mut tui,
            Box::new(history_cell::PlainHistoryCell::new(vec![
                format!("later output {index}").into(),
            ])),
        );
    }
    app.flush_native_history(&mut tui);
    assert!(tui.pending_history_lines_for_test().is_empty());
    app.native_history.replayed();
    assert!(
        app.render_transcript_lines_for_reflow(/*width*/ 80)
            .lines
            .iter()
            .any(|line| line.line.to_string().contains("past context"))
    );
    let historical = app.render_transcript_lines_for_reflow(/*width*/ 80).lines;
    assert!(
        historical
            .iter()
            .any(|line| line.line.to_string().contains("Calling lookup"))
    );
    command.complete_call(
        "cmd",
        crate::exec_cell::CommandOutput::new(/*exit_code*/ 0, "built".into()),
        Duration::ZERO,
    );
    app.complete_background_command(&mut tui, Box::new(command));
    assert!(tui.pending_history_lines_for_test().is_empty());
    cell.update_from_item(item(DynamicToolCallStatus::Completed));
    for _ in 0..=4097 / CELLS_PER_FRAME {
        app.flush_native_history(&mut tui);
    }
    let lines = tui.pending_history_lines_for_test();
    let text = lines
        .iter()
        .map(|line| line.line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(text.matches("unique result").count(), 1);
    assert_eq!(text.matches("later output").count(), 4097);
    insta::assert_snapshot!(&text[text.find("later output 4096").unwrap()..], @"
    later output 4096

    • Ran build
      └ built
    ");
    let answer = text.find("Introduction and conclusion").unwrap();
    let error = text.find("Paste failed").unwrap();
    assert_eq!(text.matches("Introduction").count(), 1);
    assert!(text.find("unique result").unwrap() < answer);
    assert!(answer < error && error < text.find("later output").unwrap());
    app.flush_native_history(&mut tui);
    assert_eq!(tui.pending_history_lines_for_test(), lines);
    // Rollback replay consumes even a queue larger than one frame's drain budget.
    let thread_view = app.thread_views.current_mut();
    for cell in thread_view
        .transcript_cells
        .iter()
        .rev()
        .take(CELLS_PER_FRAME + 1)
    {
        thread_view.native_history.defer(cell);
    }
    app.rebuild_transcript_after_backtrack(
        &mut tui,
        ratatui::layout::Size::new(/*width*/ 80, /*height*/ 24).into(),
    )?;
    let replayed = tui.pending_history_lines_for_test();
    app.flush_native_history(&mut tui);
    assert_eq!(tui.pending_history_lines_for_test(), replayed);
    Ok(())
}
