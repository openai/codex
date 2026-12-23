use super::*;
use codex_app_server_protocol::ThreadItem;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn external_writer_snapshot_freezes_active_command_and_mcp_rows() {
    let mut rendered = Vec::new();
    for active_mcp in [false, true] {
        let (mut chat, _events, _operations) =
            make_chatwidget_manual(/*model_override*/ None).await;
        chat.on_task_started();
        if active_mcp {
            let calls = ActiveMcpCalls::default();
            calls.start(history_cell::new_active_mcp_tool_call(
                "mcp-running".to_string(),
                McpInvocation {
                    environment_id: None,
                    server: "server".to_string(),
                    tool: "tool".to_string(),
                    arguments: None,
                },
                /*animations_enabled*/ true,
            ));
            chat.transcript.active_cell = Some(Box::new(calls));
        } else {
            begin_exec(&mut chat, "call-running", "sleep 5");
        }

        chat.show_external_writer_thread();

        assert!(!chat.is_task_running_for_test());
        let cell = chat
            .transcript
            .active_cell
            .as_ref()
            .expect("active tool row");
        rendered.push(lines_to_single_string(&cell.display_lines(/*width*/ 80)));
        if active_mcp {
            assert!(cell.transcript_animation_tick().is_none());
            assert!(!cell.is_pending_tool());
        } else {
            assert!(
                !cell
                    .as_any()
                    .downcast_ref::<ExecCell>()
                    .expect("active command row")
                    .animations_enabled()
            );
        }
    }
    insta::assert_snapshot!(rendered.join("\n---\n"));
}

#[tokio::test]
async fn replayed_background_terminals_belong_to_the_displayed_thread() {
    let (mut parent, _events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    let inherited = begin_unified_exec_startup(&mut parent, "parent-call", "42", "sleep 100");
    let (mut fork, mut events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    fork.replay_thread_item(
        inherited,
        "turn-1".into(),
        ReplayKind::ResumeInitialMessages,
    );

    // A resumed fork can have terminals of its own alongside the inherited command history.
    let request_id = fork.begin_background_terminal_restore();
    let live = codex_app_server_protocol::ThreadBackgroundTerminal {
        item_id: "child-call".into(),
        process_id: "43".into(),
        command: "sleep 200".into(),
        cwd: fork.config.cwd.clone().into(),
        os_pid: None,
        cpu_percent: None,
        rss_kb: None,
    };
    let exited = codex_app_server_protocol::ThreadBackgroundTerminal {
        item_id: "exited-call".into(),
        process_id: "44".into(),
        command: "sleep 300".into(),
        ..live.clone()
    };
    fork.track_unified_exec_process_end(&exited.item_id, Some(&exited.process_id));
    fork.restore_background_terminals(request_id, vec![live, exited]);
    for chunk in [
        "starting\n\x1b]0;Building\x07Warning\n10%\r50%\r\x1b[",
        "K\x1b]0;Done\x1b",
        "\\100%\r",
        "\nDone\ncleared\r\x1b[K",
    ] {
        fork.on_exec_command_output_delta("child-call", chunk);
    }
    fork.add_ps_output();
    let history = drain_insert_history(&mut events)
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<String>();
    insta::assert_snapshot!(history, @r"
    /ps

    Background terminals

      • sleep 200
        ↳ Warning
          100%
          Done
    ");
}

#[tokio::test]
async fn replayed_command_completion_preserves_tracking_without_duplicate_starts() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();
    let token = "eHh4".repeat(448);
    let command = format!("printf '%s' '{token}' | base64 -d | git apply --whitespace=nowarn");
    let mut item = begin_unified_exec_startup(&mut chat, "call-replay", "process-replay", &command);
    if let AppServerThreadItemPayload::CommandExecution { status, .. } = &mut item {
        *status = AppServerCommandExecutionStatus::Completed;
    }

    chat.handle_server_notification(
        ServerNotification::ItemCompleted(ItemCompletedNotification::new(
            String::new(),
            "turn-1".to_string(),
            item,
            /*started_at_ms*/ None,
            /*completed_at_ms*/ 0,
        )),
        Some(ReplayKind::ThreadSnapshot),
    );

    assert!(chat.running_commands.is_empty());
    assert!(chat.unified_exec_processes.is_empty());
    let history = drain_insert_history_with(&mut rx, |cell| cell.display_lines(u16::MAX));
    assert_eq!(history.len(), 1);
    let rendered = lines_to_single_string(&history[0]).replace(&token, "<base64>");
    insta::assert_snapshot!(rendered, @r"
    • Ran printf '%s' '<base64>' | base64 -d | git apply --whitespace=nowarn
      └ (no output)
    ");
}

#[tokio::test]
async fn replayed_completion_preserves_unrelated_running_command() {
    for active_mcp in [false, true] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.on_task_started();
        let mut completed = begin_exec(&mut chat, "call-running", "sleep 5");
        if active_mcp {
            let calls = ActiveMcpCalls::default();
            calls.start(history_cell::new_active_mcp_tool_call(
                "mcp-running".to_string(),
                McpInvocation {
                    environment_id: None,
                    server: "server".to_string(),
                    tool: "tool".to_string(),
                    arguments: None,
                },
                /*animations_enabled*/ false,
            ));
            chat.transcript.active_cell = Some(Box::new(calls));
        }
        if let AppServerThreadItemPayload::CommandExecution {
            id,
            command,
            status,
            ..
        } = &mut completed
        {
            *id = "call-completed".to_string();
            *command = "printf completed".to_string();
            *status = AppServerCommandExecutionStatus::Completed;
        }

        chat.replay_thread_item(completed, "turn-1".to_string(), ReplayKind::ThreadSnapshot);

        assert_eq!(drain_insert_history(&mut rx).len(), 1);
        assert!(active_blob(&chat).contains(if active_mcp {
            "Calling"
        } else {
            "Running sleep 5"
        }));
    }
}

#[tokio::test]
async fn failed_exploration_keeps_overlapping_commands_active_until_all_finish() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();

    let failed = begin_exec(&mut chat, "call-failed", "ls missing");
    let running = begin_exec(&mut chat, "call-running", "cat foo.txt");
    end_exec(&mut chat, failed, "", "missing\n", /*exit_code*/ 1);
    let followup = begin_exec(&mut chat, "call-followup", "cat bar.txt");

    assert!(drain_insert_history(&mut rx).is_empty());
    chat.on_exec_command_output_delta("call-running", "streamed output\n");
    let transcript = chat
        .active_cell_transcript_lines(/*width*/ 80)
        .expect("overlapping command should remain active");
    let transcript = lines_to_single_string(&transcript);
    assert!(transcript.contains("missing"));
    assert!(transcript.contains("streamed output"));

    end_exec(&mut chat, running, "finished\n", "", /*exit_code*/ 0);
    assert!(drain_insert_history(&mut rx).is_empty());
    end_exec(&mut chat, followup, "followup\n", "", /*exit_code*/ 0);

    assert!(drain_insert_history(&mut rx).is_empty());
    insta::assert_snapshot!(active_blob(&chat), @r"
• Explored
  └ List missing (exit 1)
    Read foo.txt, bar.txt
");

    let later = begin_exec(&mut chat, "call-after-failure", "cat later.txt");
    end_exec(&mut chat, later, "later\n", "", /*exit_code*/ 0);
    insta::assert_snapshot!(active_blob(&chat), @r"
• Explored
  └ List missing (exit 1)
    Read foo.txt, bar.txt, later.txt
");
}

#[tokio::test]
async fn exploration_nonzero_exits_remain_visible_beside_successful_reads() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    for (id, command, exit_code) in [
        ("read", "cat first.txt", 0),
        ("missing", "cat missing.txt", 1),
        ("later", "cat later.txt", 0),
        ("search", "rg absent .", 1),
        ("error", "rg text missing.txt", 2),
        ("compound", "cat existing.txt && rg absent .", 1),
    ] {
        let item = begin_exec(&mut chat, id, command);
        end_exec(&mut chat, item, "", "", exit_code);
    }
    let mut declined = begin_exec(&mut chat, "call-declined", "cat private.txt");
    if let AppServerThreadItemPayload::CommandExecution { status, .. } = &mut declined {
        *status = AppServerCommandExecutionStatus::Declined;
    }
    handle_exec_end(&mut chat, declined);
    insta::assert_snapshot!(active_blob(&chat));
    insta::assert_snapshot!(
        "compact_exploration_with_failures",
        chat.transcript
            .active_cell
            .as_ref()
            .unwrap()
            .compact_hyperlink_lines(/*width*/ 24)
            .iter()
            .map(|line| line.line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    );
    let statuses = chat
        .transcript
        .active_cell
        .as_ref()
        .unwrap()
        .display_lines(/*width*/ 80)
        .into_iter()
        .flat_map(|line| line.spans)
        .filter(|span| {
            span.content.starts_with(" (exit") || span.content.starts_with(" (command exit")
        })
        .map(|span| (span.content.into_owned(), span.style.fg))
        .collect::<Vec<_>>();
    assert_eq!(
        statuses,
        vec![
            (" (exit 1)".to_string(), Some(ratatui::style::Color::Red)),
            (" (exit 1)".to_string(), None),
            (" (exit 2)".to_string(), Some(ratatui::style::Color::Red)),
            (" (command exit 1)".to_string(), None),
        ]
    );
}

#[tokio::test]
async fn exploration_reasoning_during_followup_command_stays_ordered() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let first = begin_exec(&mut chat, "first", "ls");
    end_exec(&mut chat, first, "file.txt\n", "", /*exit_code*/ 0);
    chat.on_agent_reasoning_delta("Read the file next.".to_string());
    chat.on_agent_reasoning_final();
    let second = begin_exec(&mut chat, "second", "cat file.txt");
    chat.on_agent_reasoning_delta("Waiting for the file.".to_string());
    chat.on_agent_reasoning_final();
    assert!(drain_insert_history(&mut rx).is_empty());
    end_exec(&mut chat, second, "contents\n", "", /*exit_code*/ 0);
    let transcript = chat.active_cell_transcript_lines(/*width*/ 80).unwrap();
    insta::assert_snapshot!(lines_to_single_string(&transcript));
}

#[tokio::test]
async fn adjacent_exploration_groups_across_reasoning_live_and_replayed() {
    let mut renders = Vec::new();
    for replay in [false, true] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.on_task_started();
        for (id, script, exit_code) in [
            ("list", "ls missing", 1),
            ("read", "cat index.html", 0),
            ("run", "echo boundary", 0),
            ("later", "cat later.txt", 0),
            ("after-message", "cat final.txt", 0),
        ] {
            let command = vec!["bash".to_string(), "-lc".to_string(), script.to_string()];
            let mut item = AppServerThreadItemPayload::CommandExecution {
                model_context: None,
                sandbox_type: None,
                executor_environment_id: None,
                id: id.to_string(),
                command: codex_shell_command::parse_command::shlex_join(&command),
                cwd: chat.config.cwd.clone().into(),
                process_id: None,
                plugin_id: None,
                script_path: None,
                source: ExecCommandSource::UnifiedExecStartup,
                status: AppServerCommandExecutionStatus::InProgress,
                command_actions: codex_shell_command::parse_command::parse_command(&command)
                    .into_iter()
                    .map(|parsed| {
                        AppServerCommandAction::from_core_with_cwd(parsed, &chat.config.cwd)
                    })
                    .collect(),
                aggregated_output: Some(format!("{id} output\n")),
                exit_code: Some(exit_code),
                duration_ms: Some(5),
            };
            if !replay {
                handle_exec_begin(&mut chat, item.clone());
            }
            if let AppServerThreadItemPayload::CommandExecution { status, .. } = &mut item {
                *status = if exit_code == 0 {
                    AppServerCommandExecutionStatus::Completed
                } else {
                    AppServerCommandExecutionStatus::Failed
                };
            }
            if replay {
                chat.replay_thread_item(item, "turn-1".to_string(), ReplayKind::ThreadSnapshot);
            } else {
                handle_exec_end(&mut chat, item);
            }
            if id == "list" {
                for summary in ["Inspecting the page", "Checking its contents"] {
                    if replay {
                        chat.replay_thread_item(
                            AppServerThreadItemPayload::Reasoning {
                                id: summary.to_string(),
                                summary: vec![summary.to_string()],
                                content: Vec::new(),
                            },
                            "turn-1".to_string(),
                            ReplayKind::ThreadSnapshot,
                        );
                    } else {
                        chat.on_agent_reasoning_delta(summary.to_string());
                        chat.on_agent_reasoning_final();
                    }
                }
            }
            if id == "later" {
                complete_assistant_message(
                    &mut chat,
                    "message",
                    "Checking one more file.",
                    Some(MessagePhase::Commentary),
                );
            }
        }
        chat.flush_active_cell();
        let cells = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) => Some(cell),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(cells.len(), 5);
        let mut render = String::new();
        for mode in ["Compact", "Expanded", "Raw"] {
            render.push_str(&format!("{mode}:\n"));
            for cell in &cells {
                let lines = match mode {
                    "Compact" => cell.display_lines(/*width*/ 80),
                    "Expanded" => cell.transcript_lines(/*width*/ 80),
                    _ => cell.raw_lines(),
                };
                render.push_str(&lines_to_single_string(&lines));
                render.push('\n');
            }
        }
        renders.push(render);
    }
    assert_eq!(renders[0], renders[1]);
    insta::assert_snapshot!(renders[0]);
}

#[tokio::test]
async fn replayed_commands_preserve_individual_output_and_failure_status() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let cwd = chat.config.cwd.clone();
    let replayed_command = |id: &str, output: &str, source: ExecCommandSource| {
        AppServerThreadItemPayload::CommandExecution {
            model_context: None,
            sandbox_type: None,
            executor_environment_id: None,
            id: id.to_string(),
            command: format!("printf {output}"),
            cwd: cwd.clone().into(),
            process_id: None,
            plugin_id: None,
            script_path: None,
            source,
            status: AppServerCommandExecutionStatus::Completed,
            command_actions: Vec::new(),
            aggregated_output: Some(format!("{output}\n")),
            exit_code: Some(0),
            duration_ms: Some(5),
        }
    };
    let mut declined = replayed_command("call-declined", "declined", ExecCommandSource::Agent);
    let mut failed = replayed_command(
        "call-failed",
        "failure",
        ExecCommandSource::UnifiedExecStartup,
    );
    if let AppServerThreadItemPayload::CommandExecution {
        status, exit_code, ..
    } = &mut failed
    {
        *status = AppServerCommandExecutionStatus::Failed;
        *exit_code = Some(7);
    }
    if let AppServerThreadItemPayload::CommandExecution {
        status,
        exit_code,
        aggregated_output,
        duration_ms,
        ..
    } = &mut declined
    {
        *status = AppServerCommandExecutionStatus::Declined;
        *exit_code = Some(-1);
        *aggregated_output = Some("exec command rejected by user".into());
        *duration_ms = Some(0);
    }
    let turn = AppServerTurn {
        items: vec![
            ThreadItem::untimed(replayed_command(
                "call-first",
                "first",
                ExecCommandSource::Agent,
            )),
            ThreadItem::untimed(replayed_command(
                "call-second",
                "second",
                ExecCommandSource::UnifiedExecStartup,
            )),
            ThreadItem::untimed(failed),
            ThreadItem::untimed(declined),
        ],
        ..app_server_turn(
            "turn-1",
            AppServerTurnStatus::Completed,
            /*duration_ms*/ None,
            /*error*/ None,
        )
    };

    chat.replay_thread_turns(vec![turn], ReplayKind::ResumeInitialMessages);

    let cells = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => Some(cell.transcript_lines(/*width*/ 80)),
            _ => None,
        })
        .filter(|lines| !lines.is_empty())
        .collect::<Vec<_>>();
    assert_eq!(cells.len(), 4);
    let transcript = cells
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(transcript, @r"$ printf first
first
✓ • 5ms

$ printf second
second
✓ • 5ms

$ printf failure
failure
✗ (7) • 5ms

$ printf declined
exec command rejected by user
Declined
");
}

#[tokio::test]
async fn unified_exec_begin_restores_status_indicator_after_preamble() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.on_task_started();
    assert_eq!(chat.bottom_pane.status_indicator_visible(), true);

    // Simulate a hidden status row during an active turn.
    chat.bottom_pane.hide_status_indicator();
    assert_eq!(chat.bottom_pane.status_indicator_visible(), false);
    assert_eq!(chat.bottom_pane.is_task_running(), true);

    begin_unified_exec_startup(&mut chat, "call-1", "proc-1", "sleep 2");

    assert_eq!(chat.bottom_pane.status_indicator_visible(), true);
}

#[tokio::test]
async fn unified_exec_begin_restores_working_status_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.on_task_started();
    chat.on_agent_message_delta("Preamble line\n".to_string());
    chat.on_commit_tick();
    drain_insert_history(&mut rx);

    begin_unified_exec_startup(&mut chat, "call-1", "proc-1", "sleep 2");

    let width: u16 = 80;
    let height = chat.desired_height(width);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
        .expect("create terminal");
    terminal
        .draw(|f| chat.render(f.area(), f.buffer_mut()))
        .expect("draw chatwidget");
    assert_chatwidget_snapshot!(
        "unified_exec_begin_restores_working_status",
        normalized_backend_snapshot(terminal.backend())
    );
}

#[tokio::test]
async fn exec_history_cell_shows_working_then_completed() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    // Begin command
    let begin = begin_exec(&mut chat, "call-1", "echo done");

    let cells = drain_insert_history(&mut rx);
    assert_eq!(cells.len(), 0, "no exec cell should have been flushed yet");

    // End command successfully
    end_exec(&mut chat, begin, "done", "", /*exit_code*/ 0);

    let cells = drain_insert_history(&mut rx);
    // Exec end now finalizes and flushes the exec cell immediately.
    assert_eq!(cells.len(), 1, "expected finalized exec cell to flush");
    // Inspect the flushed exec cell rendering.
    let lines = &cells[0];
    let blob = lines_to_single_string(lines);
    // New behavior: no glyph markers; ensure command is shown and no panic.
    assert!(
        blob.contains("• Ran"),
        "expected summary header present: {blob:?}"
    );
    assert!(
        blob.contains("echo done"),
        "expected command text to be present: {blob:?}"
    );
}

#[tokio::test]
async fn exec_history_cell_shows_working_then_failed() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    // Begin command
    let begin = begin_exec(&mut chat, "call-2", "false");
    let cells = drain_insert_history(&mut rx);
    assert_eq!(cells.len(), 0, "no exec cell should have been flushed yet");

    // End command with failure
    end_exec(&mut chat, begin, "", "Bloop", /*exit_code*/ 2);

    let cells = drain_insert_history(&mut rx);
    // Exec end with failure should also flush immediately.
    assert_eq!(cells.len(), 1, "expected finalized exec cell to flush");
    let lines = &cells[0];
    let blob = lines_to_single_string(lines);
    assert!(
        blob.contains("• Ran false"),
        "expected command and header text present: {blob:?}"
    );
    assert!(blob.to_lowercase().contains("bloop"), "expected error text");
}

#[tokio::test]
async fn exec_end_without_begin_uses_event_command() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let command = vec![
        "bash".to_string(),
        "-lc".to_string(),
        "echo orphaned".to_string(),
    ];
    let command_actions = codex_shell_command::parse_command::parse_command(&command)
        .into_iter()
        .map(|parsed| AppServerCommandAction::from_core_with_cwd(parsed, &chat.config.cwd))
        .collect();
    let cwd = chat.config.cwd.clone();
    handle_exec_end(
        &mut chat,
        AppServerThreadItemPayload::CommandExecution {
            model_context: None,
            sandbox_type: None,
            executor_environment_id: None,
            id: "call-orphan".to_string(),
            command: codex_shell_command::parse_command::shlex_join(&command),
            cwd: cwd.into(),
            process_id: None,
            plugin_id: None,
            script_path: None,
            source: ExecCommandSource::Agent,
            status: AppServerCommandExecutionStatus::Completed,
            command_actions,
            aggregated_output: Some("done".to_string()),
            exit_code: Some(0),
            duration_ms: Some(5),
        },
    );

    let cells = drain_insert_history(&mut rx);
    assert_eq!(cells.len(), 1, "expected finalized exec cell to flush");
    let blob = lines_to_single_string(&cells[0]);
    assert!(
        blob.contains("• Ran echo orphaned"),
        "expected command text to come from event: {blob:?}"
    );
    assert!(
        !blob.contains("call-orphan"),
        "call id should not be rendered when event has the command: {blob:?}"
    );
}

#[tokio::test]
async fn exec_end_without_begin_does_not_flush_unrelated_running_exploring_cell() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let orphan =
        begin_unified_exec_startup(&mut chat, "call-orphan", "proc-1", "echo repro-marker");
    chat.on_task_started();

    begin_exec(&mut chat, "call-exploring", "cat /dev/null");
    assert!(drain_insert_history(&mut rx).is_empty());
    assert!(active_blob(&chat).contains("Read null"));

    end_exec(
        &mut chat,
        orphan,
        "repro-marker\n",
        "",
        /*exit_code*/ 0,
    );

    let cells = drain_insert_history(&mut rx);
    assert_eq!(cells.len(), 1, "only the orphan end should be inserted");
    let orphan_blob = lines_to_single_string(&cells[0]);
    assert!(
        orphan_blob.contains("• Ran echo repro-marker"),
        "expected orphan end to render a standalone entry: {orphan_blob:?}"
    );
    let active = active_blob(&chat);
    assert!(
        active.contains("• Exploring"),
        "expected unrelated exploring call to remain active: {active:?}"
    );
    assert!(
        active.contains("Read null"),
        "expected active exploring command to remain visible: {active:?}"
    );
    assert!(
        !active.contains("echo repro-marker"),
        "orphaned end should not replace the active exploring cell: {active:?}"
    );
}

#[tokio::test]
async fn exec_end_without_begin_flushes_completed_unrelated_exploring_cell() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let orphan = begin_unified_exec_startup(&mut chat, "call-after", "proc-1", "echo after");
    chat.on_task_started();

    let begin_ls = begin_exec(&mut chat, "call-ls", "ls -la");
    end_exec(&mut chat, begin_ls, "", "", /*exit_code*/ 0);
    assert!(drain_insert_history(&mut rx).is_empty());
    assert!(active_blob(&chat).contains("ls -la"));

    end_exec(&mut chat, orphan, "after\n", "", /*exit_code*/ 0);

    let cells = drain_insert_history(&mut rx);
    assert_eq!(
        cells.len(),
        2,
        "completed exploring cell should flush before the orphan entry"
    );
    let first = lines_to_single_string(&cells[0]);
    let second = lines_to_single_string(&cells[1]);
    assert!(
        first.contains("• Explored"),
        "expected flushed exploring cell: {first:?}"
    );
    assert!(
        first.contains("List ls -la"),
        "expected flushed exploring cell: {first:?}"
    );
    assert!(
        second.contains("• Ran echo after"),
        "expected orphan end entry after flush: {second:?}"
    );
    assert!(
        chat.transcript.active_cell.is_none(),
        "both entries should be finalized"
    );
}

#[tokio::test]
async fn overlapping_exploring_exec_end_is_not_misclassified_as_orphan() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let begin_ls = begin_exec(&mut chat, "call-ls", "ls -la");
    let begin_cat = begin_exec(&mut chat, "call-cat", "cat foo.txt");
    assert!(drain_insert_history(&mut rx).is_empty());

    end_exec(&mut chat, begin_ls, "foo.txt\n", "", /*exit_code*/ 0);

    let cells = drain_insert_history(&mut rx);
    assert!(
        cells.is_empty(),
        "tracked end inside an exploring cell should not render as an orphan"
    );
    let active = active_blob(&chat);
    assert!(
        active.contains("List ls -la"),
        "expected first command still grouped: {active:?}"
    );
    assert!(
        active.contains("Read foo.txt"),
        "expected second running command to stay in the same active cell: {active:?}"
    );
    assert!(
        active.contains("• Exploring"),
        "expected grouped exploring header to remain active: {active:?}"
    );

    end_exec(&mut chat, begin_cat, "hello\n", "", /*exit_code*/ 0);
}

#[tokio::test]
async fn exec_history_shows_unified_exec_startup_commands() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();

    let begin = begin_exec_with_source(
        &mut chat,
        "call-startup",
        "echo unified exec startup",
        ExecCommandSource::UnifiedExecStartup,
    );
    assert!(
        drain_insert_history(&mut rx).is_empty(),
        "exec begin should not flush until completion"
    );

    end_exec(
        &mut chat,
        begin,
        "echo unified exec startup\n",
        "",
        /*exit_code*/ 0,
    );

    let cells = drain_insert_history(&mut rx);
    assert_eq!(cells.len(), 1, "expected finalized exec cell to flush");
    let blob = lines_to_single_string(&cells[0]);
    assert!(
        blob.contains("• Ran echo unified exec startup"),
        "expected startup command to render: {blob:?}"
    );
}

#[tokio::test]
async fn exec_history_shows_unified_exec_tool_calls() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();

    for (id, command) in [
        ("call-startup", "ls"),
        (
            "call-search",
            "fd --max-depth 1 --type f -e py . repro/scripts",
        ),
    ] {
        let begin = begin_exec_with_source(
            &mut chat,
            id,
            command,
            ExecCommandSource::UnifiedExecStartup,
        );
        end_exec(&mut chat, begin, "", "", /*exit_code*/ 0);
    }

    insta::assert_snapshot!(active_blob(&chat), @r"
• Explored
  └ List ls
    Search . in scripts
");
}

#[tokio::test]
async fn unified_exec_unknown_end_with_active_exploring_cell_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let orphan =
        begin_unified_exec_startup(&mut chat, "call-orphan", "proc-1", "echo repro-marker");
    chat.on_task_started();

    begin_exec(&mut chat, "call-exploring", "cat /dev/null");
    end_exec(
        &mut chat,
        orphan,
        "repro-marker\n",
        "",
        /*exit_code*/ 0,
    );

    let cells = drain_insert_history(&mut rx);
    let history = cells
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<String>();
    let active = active_blob(&chat);
    let snapshot = format!("History:\n{history}\nActive:\n{active}");
    assert_chatwidget_snapshot!(
        "unified_exec_unknown_end_with_active_exploring_cell",
        snapshot
    );
}

#[tokio::test]
async fn unified_exec_late_exit_updates_the_original_row() -> color_eyre::Result<()> {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.local_settings.tui.animations = false;
    chat.on_task_started();
    let slow = begin_unified_exec_startup(&mut chat, "slow", "1", "sleep 20; echo marker; exit 1");
    let started = active_blob(&chat);
    let quick = begin_unified_exec_startup(&mut chat, "quick", "2", "echo quick");
    end_exec(&mut chat, quick, "quick\n", "", /*exit_code*/ 0);
    complete_assistant_message(&mut chat, "msg-1", "Finished.", /*phase*/ None);
    chat.on_task_complete(
        /*last_agent_message*/ None, /*completion*/ None, /*from_replay*/ false,
    );
    end_exec(&mut chat, slow, "marker\n", "", /*exit_code*/ 1);
    assert!(chat.unified_exec_processes.is_empty());
    assert!(!chat.is_task_running_for_test());

    let mut app = crate::app::test_support::make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    // Opening the transcript buffers the actual native scrollback lines for inspection.
    app.open_transcript_overlay(&mut tui);
    while let Ok(event) = rx.try_recv() {
        match event {
            AppEvent::InsertHistoryCell(cell) => app.insert_history_cell(&mut tui, cell),
            AppEvent::CompleteBackgroundCommand(cell) => {
                app.complete_background_command(&mut tui, cell)
            }
            _ => {}
        }
    }
    let native = lines_to_single_string(&crate::terminal_hyperlinks::visible_lines(
        app.deferred_history_lines.clone(),
    ));
    let finished = app
        .transcript_cells
        .iter()
        .map(|cell| lines_to_single_string(&cell.transcript_lines(/*width*/ 80)))
        .collect::<String>();
    assert_chatwidget_snapshot!(
        "unified_exec_late_exit",
        format!(
            "Active\n{started}\nNative scrollback\n{native}\nTranscript after exit\n{finished}"
        )
    );
    Ok(())
}

#[tokio::test]
async fn unified_exec_interaction_after_task_complete_is_suppressed() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();
    chat.on_task_complete(
        /*last_agent_message*/ None, /*completion*/ None, /*from_replay*/ false,
    );

    terminal_interaction(&mut chat, "call-1", "proc-1", "ls\n");

    let cells = drain_insert_history(&mut rx);
    assert!(
        cells.is_empty(),
        "expected unified exec interaction after task complete to be suppressed"
    );
}

#[tokio::test]
async fn unified_exec_wait_after_final_agent_message_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");

    begin_unified_exec_startup(&mut chat, "call-wait", "proc-1", "cargo test -p codex-core");
    terminal_interaction(&mut chat, "call-wait-stdin", "proc-1", "");

    complete_assistant_message(&mut chat, "msg-1", "Final response.", /*phase*/ None);
    handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);

    let cells = drain_insert_history_transcript_normalized(&mut rx);
    let combined = cells
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<String>();
    assert_chatwidget_snapshot!("unified_exec_wait_after_final_agent_message", combined);
}

#[tokio::test]
async fn unified_exec_wait_before_streamed_agent_message_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");

    begin_unified_exec_startup(
        &mut chat,
        "call-wait-stream",
        "proc-1",
        "cargo test -p codex-core",
    );
    terminal_interaction(&mut chat, "call-wait-stream-stdin", "proc-1", "");

    handle_agent_message_delta(&mut chat, "Streaming response.");
    handle_turn_completed(&mut chat, "turn-wait-1", /*duration_ms*/ None);

    let cells = drain_insert_history_transcript_normalized(&mut rx);
    let combined = cells
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<String>();
    assert_chatwidget_snapshot!("unified_exec_wait_before_streamed_agent_message", combined);
}

#[tokio::test]
async fn final_worked_for_uses_cumulative_turn_duration_snapshot() {
    for duration_ms in [Some(125_000), None] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        handle_turn_started(&mut chat, "turn-1");

        let exec = begin_exec_with_source(
            &mut chat,
            "call-1",
            "echo preparing",
            ExecCommandSource::Agent,
        );
        end_exec(&mut chat, exec, "preparing\n", "", /*exit_code*/ 0);

        chat.bottom_pane
            .reset_status_timer(Duration::from_secs(/*secs*/ 125));
        handle_agent_message_delta(&mut chat, "Final response.\n");
        chat.on_commit_tick();
        assert!(chat.bottom_pane.status_indicator_visible());

        complete_assistant_message(
            &mut chat,
            "msg-1",
            "Final response.",
            Some(MessagePhase::FinalAnswer),
        );
        handle_turn_completed(&mut chat, "turn-1", duration_ms);

        let cells = drain_insert_history_with(&mut rx, |cell| {
            let rendered = lines_to_single_string(&cell.display_lines(/*width*/ 80));
            if cell.as_any().is::<history_cell::FinalMessageSeparator>() {
                assert!(rendered.contains("Worked for 2m 5s"), "{rendered}");
            }
            normalize_completion_timestamps(cell, rendered)
                .lines()
                .map(|line| Line::from(line.to_owned()))
                .collect()
        });
        let combined = cells
            .iter()
            .map(|lines| lines_to_single_string(lines))
            .collect::<String>();
        assert_chatwidget_snapshot!("final_worked_for_uses_cumulative_turn_duration", combined);
    }
}

#[tokio::test]
async fn unified_exec_wait_status_header_updates_on_late_command_display() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();
    chat.unified_exec_processes.push(UnifiedExecProcessSummary {
        key: "proc-1".to_string(),
        call_id: "call-1".to_string(),
        command_display: "sleep 5".to_string(),
        recent_chunks: Vec::new(),
        pending: Default::default(),
    });

    terminal_interaction(&mut chat, "call-1", "proc-1", "");

    assert!(chat.transcript.active_cell.is_none());
    assert_eq!(
        chat.status_state.current_status.header,
        "Waiting for background terminal"
    );
    let status = chat
        .bottom_pane
        .status_widget()
        .expect("status indicator should be visible");
    assert_eq!(status.header(), "Waiting for background terminal");
    assert_eq!(status.details(), Some("sleep 5"));
}

#[tokio::test]
async fn unified_exec_empty_poll_for_finished_process_does_not_show_waiting_status() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();

    terminal_interaction(&mut chat, "call-finished", "proc-finished", "");

    assert_eq!(chat.status_state.current_status.header, "Working");
    let status = chat
        .bottom_pane
        .status_widget()
        .expect("task status indicator should remain visible");
    assert_eq!(status.header(), "Working");
    assert!(chat.unified_exec_wait_streak.is_none());
}

#[tokio::test]
async fn unified_exec_waiting_multiple_empty_snapshots() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();
    begin_unified_exec_startup(&mut chat, "call-wait-1", "proc-1", "just fix");

    terminal_interaction(&mut chat, "call-wait-1a", "proc-1", "");
    terminal_interaction(&mut chat, "call-wait-1b", "proc-1", "");
    assert_eq!(
        chat.status_state.current_status.header,
        "Waiting for background terminal"
    );
    let status = chat
        .bottom_pane
        .status_widget()
        .expect("status indicator should be visible");
    assert_eq!(status.header(), "Waiting for background terminal");
    assert_eq!(status.details(), Some("just fix"));

    handle_turn_completed(&mut chat, "turn-wait-3", /*duration_ms*/ None);

    let cells = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => Some(cell),
            _ => None,
        })
        .collect::<Vec<_>>();
    let compact = cells
        .iter()
        .map(|cell| {
            normalize_completion_timestamps(
                cell.as_ref(),
                lines_to_single_string(&cell.display_lines(/*width*/ 80)),
            )
        })
        .collect::<String>();
    let transcript = cells
        .iter()
        .map(|cell| {
            normalize_completion_timestamps(
                cell.as_ref(),
                lines_to_single_string(&cell.transcript_lines(/*width*/ 80)),
            )
        })
        .collect::<String>();
    let combined = format!("Chat:\n{compact}\nTranscript:\n{transcript}");
    assert_chatwidget_snapshot!("unified_exec_waiting_multiple_empty_after", combined);
}

#[tokio::test]
async fn unified_exec_wait_status_renders_command_in_single_details_row_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();
    begin_unified_exec_startup(
        &mut chat,
        "call-wait-ui",
        "proc-ui",
        "cargo test -p codex-core -- --exact some::very::long::test::name",
    );

    terminal_interaction(&mut chat, "call-wait-ui-stdin", "proc-ui", "");

    let rendered = render_bottom_popup(&chat, /*width*/ 48);
    assert_chatwidget_snapshot!(
        "unified_exec_wait_status_renders_command_in_single_details_row",
        normalize_snapshot_paths(rendered)
    );
}

#[tokio::test]
async fn unified_exec_empty_then_non_empty_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();
    begin_unified_exec_startup(&mut chat, "call-wait-2", "proc-2", "just fix");

    terminal_interaction(&mut chat, "call-wait-2a", "proc-2", "");
    terminal_interaction(&mut chat, "call-wait-2b", "proc-2", "ls\n");

    chat.flush_active_cell();
    let cells = drain_insert_history_transcript(&mut rx);
    let combined = cells
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<String>();
    assert_chatwidget_snapshot!("unified_exec_empty_then_non_empty_after", combined);
}

#[tokio::test]
async fn unified_exec_non_empty_then_empty_snapshots() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();
    begin_unified_exec_startup(&mut chat, "call-wait-3", "proc-3", "just fix");

    terminal_interaction(&mut chat, "call-wait-3a", "proc-3", "pwd\n");
    terminal_interaction(&mut chat, "call-wait-3b", "proc-3", "");
    assert_eq!(
        chat.status_state.current_status.header,
        "Waiting for background terminal"
    );
    let status = chat
        .bottom_pane
        .status_widget()
        .expect("status indicator should be visible");
    assert_eq!(status.header(), "Waiting for background terminal");
    assert_eq!(status.details(), Some("just fix"));
    let active_combined =
        lines_to_single_string(&chat.active_cell_transcript_lines(/*width*/ 80).unwrap());
    assert_chatwidget_snapshot!("unified_exec_non_empty_then_empty_active", active_combined);

    handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);

    let combined =
        lines_to_single_string(&drain_insert_history_transcript_normalized(&mut rx).concat());
    assert_chatwidget_snapshot!("unified_exec_non_empty_then_empty_after", combined);
}

#[tokio::test]
async fn view_image_tool_call_adds_history_cell() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let image_path = chat.config.cwd.join("example.png");

    handle_view_image_tool_call(&mut chat, "call-image", image_path);

    let cells = drain_insert_history(&mut rx);
    assert_eq!(cells.len(), 1, "expected a single history cell");
    let combined = lines_to_single_string(&cells[0]);
    assert_eq!(combined, "• Viewed image example.png\n");
}

#[tokio::test]
async fn view_image_tool_call_preserves_foreign_path() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let image_path: LegacyAppPathString =
        serde_json::from_value(json!(r"C:\workspace\assets\example.png"))
            .expect("valid legacy app path string");

    handle_view_image_tool_call(&mut chat, "call-image", image_path);

    let cells = drain_insert_history(&mut rx);
    assert_eq!(cells.len(), 1, "expected a single history cell");
    let combined = lines_to_single_string(&cells[0]);
    assert_eq!(combined, "• Viewed image example.png\n");
}

#[tokio::test]
async fn image_generation_begin_restores_working_status_after_single_line_preamble() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.on_task_started();
    chat.on_agent_message_delta("Generating an image.".to_string());
    chat.on_image_generation_begin();

    assert!(chat.bottom_pane.is_task_running());
    assert!(chat.bottom_pane.status_indicator_visible());
}

#[tokio::test]
async fn image_generation_call_adds_history_cell() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Owned;
    handle_turn_started(&mut chat, "turn-1");

    handle_image_generation_end(
        &mut chat,
        "call-image-generation",
        "completed",
        Some("A tiny blue square".into()),
        Some(test_path_buf("/tmp/ig-1.png").abs()),
    );

    assert!(drain_insert_history(&mut rx).is_empty());
    complete_assistant_message(
        &mut chat,
        "image-answer",
        "Here is the square.",
        Some(MessagePhase::FinalAnswer),
    );
    handle_turn_completed(&mut chat, "turn-1", Some(2_000));
    let cells = drain_insert_history_with(&mut rx, |cell| {
        if cell.as_any().is::<history_cell::FinalMessageSeparator>() {
            return vec!["Worked for 2s".into()];
        }
        cell.display_lines(/*width*/ 80)
    });
    let platform_file_url = url::Url::from_file_path(test_path_buf("/tmp/ig-1.png"))
        .expect("test path should convert to file URL")
        .to_string();
    let combined = cells
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<String>()
        .replace(&platform_file_url, "file:///tmp/ig-1.png");
    assert_chatwidget_snapshot!("image_generation_call_history_snapshot", combined);

    handle_image_generation_end(
        &mut chat,
        "call-image-generation-failed",
        "failed",
        Some("A tiny blue square".into()),
        /*saved_path*/ None,
    );

    let cells = drain_insert_history(&mut rx);
    assert_eq!(cells.len(), 1, "expected a single failure history cell");
    assert_chatwidget_snapshot!(
        "failed_image_generation_call_history_snapshot",
        lines_to_single_string(&cells[0])
    );
}

#[tokio::test]
async fn exec_history_extends_previous_when_consecutive() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    // 1) Start "ls -la" (List)
    let begin_ls = begin_exec(&mut chat, "call-ls", "ls -la");
    assert_chatwidget_snapshot!("exploring_step1_start_ls", active_blob(&chat));

    // 2) Finish "ls -la"
    end_exec(&mut chat, begin_ls, "", "", /*exit_code*/ 0);
    assert_chatwidget_snapshot!("exploring_step2_finish_ls", active_blob(&chat));

    // 3) Start "cat foo.txt" (Read)
    let begin_cat_foo = begin_exec(&mut chat, "call-cat-foo", "cat foo.txt");
    assert_chatwidget_snapshot!("exploring_step3_start_cat_foo", active_blob(&chat));

    // 4) Complete "cat foo.txt"
    end_exec(
        &mut chat,
        begin_cat_foo,
        "hello from foo",
        "",
        /*exit_code*/ 0,
    );
    let explored_foo = active_blob(&chat);
    assert_chatwidget_snapshot!("exploring_step4_finish_cat_foo", &explored_foo);

    // 5) Start & complete "sed -n 100,200p foo.txt" (treated as Read of foo.txt)
    let begin_sed_range = begin_exec(&mut chat, "call-sed-range", "sed -n 100,200p foo.txt");
    end_exec(
        &mut chat,
        begin_sed_range,
        "chunk",
        "",
        /*exit_code*/ 0,
    );
    assert_eq!(active_blob(&chat), explored_foo);

    // 6) Start & complete "cat bar.txt"
    let begin_cat_bar = begin_exec(&mut chat, "call-cat-bar", "cat bar.txt");
    end_exec(
        &mut chat,
        begin_cat_bar,
        "hello from bar",
        "",
        /*exit_code*/ 0,
    );
    assert_chatwidget_snapshot!("exploring_step6_finish_cat_bar", active_blob(&chat));
}

#[tokio::test]
async fn user_shell_command_renders_output_not_exploring() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let begin_ls = begin_exec_with_source(
        &mut chat,
        "user-shell-ls",
        "ls",
        ExecCommandSource::UserShell,
    );
    end_exec(
        &mut chat,
        begin_ls,
        "file1\nfile2\n",
        "",
        /*exit_code*/ 0,
    );

    let cells = drain_insert_history(&mut rx);
    assert_eq!(
        cells.len(),
        1,
        "expected a single history cell for the user command"
    );
    let blob = lines_to_single_string(cells.first().unwrap());
    assert_chatwidget_snapshot!("user_shell_ls_output", blob);
}

#[tokio::test]
async fn bang_shell_enter_while_task_running_submits_run_user_shell_command() {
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
    while op_rx.try_recv().is_ok() {}
    handle_turn_started(&mut chat, "turn-1");

    chat.bottom_pane
        .set_composer_text("!echo hi".to_string(), Vec::new(), Vec::new());
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    match op_rx.try_recv() {
        Ok(Op::RunUserShellCommand { command }) => assert_eq!(command, "echo hi"),
        other => panic!("expected RunUserShellCommand op, got {other:?}"),
    }
    assert_matches!(rx.try_recv(), Ok(AppEvent::FollowTranscript));
    assert_matches!(
        rx.try_recv(),
        Ok(AppEvent::AppendMessageHistoryEntry { text, .. }) if text == "!echo hi"
    );
    assert_matches!(rx.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test]
async fn user_message_during_user_shell_command_is_queued_not_steered() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.on_task_started();
    begin_unified_exec_startup(&mut chat, "background", "1", "sleep 20");
    chat.on_task_complete(
        /*last_agent_message*/ None, /*completion*/ None, /*from_replay*/ false,
    );
    handle_turn_started(&mut chat, "turn-1");
    let begin = begin_exec_with_source(
        &mut chat,
        "user-shell-sleep",
        "sleep 10",
        ExecCommandSource::UserShell,
    );

    assert!(chat.only_user_shell_commands_running());
    chat.bottom_pane
        .set_composer_text("hi".to_string(), Vec::new(), Vec::new());
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert_matches!(op_rx.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(chat.queued_user_message_texts(), vec!["hi".to_string()]);

    end_exec(&mut chat, begin, "", "", /*exit_code*/ 0);
    complete_assistant_message(
        &mut chat,
        "msg-done",
        "done",
        Some(MessagePhase::FinalAnswer),
    );
    handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);

    match next_submit_op(&mut op_rx) {
        Op::UserTurn { items, .. } => assert_eq!(
            items,
            vec![UserInput::Text {
                text: "hi".to_string(),
                text_elements: Vec::new(),
            }]
        ),
        other => panic!("expected queued user message after shell completion, got {other:?}"),
    }
    assert!(chat.input_queue.queued_user_messages.is_empty());
}

#[tokio::test]
async fn disabled_slash_command_while_task_running_snapshot() {
    // Build a chat widget and simulate an active task
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");

    // Resume remains available during MCP startup, but not while an agent turn is active.
    chat.dispatch_command(SlashCommand::Resume);

    // Drain history and snapshot the rendered error line(s)
    let cells = drain_insert_history(&mut rx);
    assert!(
        !cells.is_empty(),
        "expected an error message history cell to be emitted",
    );
    let blob = lines_to_single_string(cells.last().unwrap());
    assert_chatwidget_snapshot!("disabled_slash_command_while_task_running_snapshot", blob);
}

//
// Snapshot test: command approval modal
//
// Synthesizes an exec approval request to trigger the approval modal
// and snapshots the visual output using the ratatui TestBackend.
#[tokio::test]
async fn approval_modal_exec_snapshot() -> anyhow::Result<()> {
    // Build a chat widget with manual channels to avoid spawning the agent.
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    // Ensure policy allows surfacing approvals explicitly (not strictly required for direct event).
    chat.config
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest.to_core())?;
    // Inject an exec approval request to display the approval modal.
    let ev = ExecApprovalRequestEvent {
        kind: Default::default(),
        call_id: "call-approve-cmd".into(),
        approval_id: Some("call-approve-cmd".into()),
        turn_id: "turn-approve-cmd".into(),
        environment_id: None,
        command: vec!["bash".into(), "-lc".into(), "echo hello world".into()],
        cwd: AbsolutePathBuf::current_dir().expect("current dir"),
        reason: Some(
            "this is a test reason such as one that would be produced by the model".into(),
        ),
        network_approval_context: None,
        proposed_execpolicy_amendment: Some(ExecPolicyAmendment {
            command: vec!["echo".into(), "hello".into(), "world".into()],
        }),
        proposed_network_policy_amendments: None,
        additional_permissions: None,
        available_decisions: None,
    };
    handle_exec_approval_request(&mut chat, "sub-approve", ev);
    // Render to a fixed-size test terminal and snapshot.
    // Call desired_height first and use that exact height for rendering.
    let width = 100;
    let height = chat.desired_height(width);
    let mut terminal =
        crate::custom_terminal::Terminal::with_options(VT100Backend::new(width, height))
            .expect("create terminal");
    let viewport = Rect::new(0, 0, width, height);
    terminal.set_viewport_area(viewport);

    terminal
        .draw(|f| chat.render(f.area(), f.buffer_mut()))
        .expect("draw approval modal");
    assert!(
        terminal
            .backend()
            .vt100()
            .screen()
            .contents()
            .contains("echo hello world")
    );
    assert_chatwidget_snapshot!(
        "approval_modal_exec",
        terminal.backend().vt100().screen().contents()
    );

    Ok(())
}

// Snapshot test: command approval modal without a reason
// Ensures spacing looks correct when no reason text is provided.
#[tokio::test]
async fn approval_modal_exec_without_reason_snapshot() -> anyhow::Result<()> {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.config
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest.to_core())?;

    let ev = ExecApprovalRequestEvent {
        kind: Default::default(),
        call_id: "call-approve-cmd-noreason".into(),
        approval_id: Some("call-approve-cmd-noreason".into()),
        turn_id: "turn-approve-cmd-noreason".into(),
        environment_id: None,
        command: vec!["bash".into(), "-lc".into(), "echo hello world".into()],
        cwd: AbsolutePathBuf::current_dir().expect("current dir"),
        reason: None,
        network_approval_context: None,
        proposed_execpolicy_amendment: Some(ExecPolicyAmendment {
            command: vec!["echo".into(), "hello".into(), "world".into()],
        }),
        proposed_network_policy_amendments: None,
        additional_permissions: None,
        available_decisions: None,
    };
    handle_exec_approval_request(&mut chat, "sub-approve-noreason", ev);

    let width = 100;
    let height = chat.desired_height(width);
    let mut terminal =
        ratatui::Terminal::new(VT100Backend::new(width, height)).expect("create terminal");
    terminal
        .draw(|f| chat.render(f.area(), f.buffer_mut()))
        .expect("draw approval modal (no reason)");
    assert_chatwidget_snapshot!(
        "approval_modal_exec_no_reason",
        terminal.backend().vt100().screen().contents()
    );

    Ok(())
}

// Snapshot test: approval modal with a proposed execpolicy prefix that is multi-line;
// we should not offer adding it to execpolicy.
#[tokio::test]
async fn approval_modal_exec_multiline_prefix_hides_execpolicy_option_snapshot()
-> anyhow::Result<()> {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.config
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest.to_core())?;

    let script = "python - <<'PY'\nprint('hello')\nPY".to_string();
    let command = vec!["bash".into(), "-lc".into(), script];
    let ev = ExecApprovalRequestEvent {
        kind: Default::default(),
        call_id: "call-approve-cmd-multiline-trunc".into(),
        approval_id: Some("call-approve-cmd-multiline-trunc".into()),
        turn_id: "turn-approve-cmd-multiline-trunc".into(),
        environment_id: None,
        command: command.clone(),
        cwd: AbsolutePathBuf::current_dir().expect("current dir"),
        reason: None,
        network_approval_context: None,
        proposed_execpolicy_amendment: Some(ExecPolicyAmendment { command }),
        proposed_network_policy_amendments: None,
        additional_permissions: None,
        available_decisions: None,
    };
    handle_exec_approval_request(&mut chat, "sub-approve-multiline-trunc", ev);

    let width = 100;
    let height = chat.desired_height(width);
    let mut terminal =
        ratatui::Terminal::new(VT100Backend::new(width, height)).expect("create terminal");
    terminal
        .draw(|f| chat.render(f.area(), f.buffer_mut()))
        .expect("draw approval modal (multiline prefix)");
    let contents = terminal.backend().vt100().screen().contents();
    assert!(!contents.contains("don't ask again"));
    assert_chatwidget_snapshot!(
        "approval_modal_exec_multiline_prefix_no_execpolicy",
        contents
    );

    Ok(())
}

// Snapshot test: patch approval modal
#[tokio::test]
async fn approval_modal_patch_snapshot() -> anyhow::Result<()> {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.config.cwd = test_path_buf("/tmp/project").abs();
    chat.config
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest.to_core())?;

    // Build a small changeset and a reason/grant_root to exercise the prompt text.
    let mut changes = HashMap::new();
    changes.insert(
        PathBuf::from("README.md"),
        FileChange::Add {
            content: "hello\nworld\n".into(),
        },
    );
    let ev = ApplyPatchApprovalRequestEvent {
        call_id: "call-approve-patch".into(),
        turn_id: "turn-approve-patch".into(),
        changes: codex_app_server_protocol::convert_patch_changes(
            &changes, /*environment_cwd*/ None,
        ),
        reason: Some("The model wants to apply changes".into()),
        grant_root: Some(test_path_buf("/tmp/project")),
    };
    handle_apply_patch_approval_request(&mut chat, "sub-approve-patch", ev);

    // Render at the widget's desired height and snapshot.
    let height = chat.desired_height(/*width*/ 80);
    let mut terminal =
        ratatui::Terminal::new(VT100Backend::new(/*width*/ 80, height)).expect("create terminal");
    terminal
        .draw(|f| chat.render(f.area(), f.buffer_mut()))
        .expect("draw patch approval modal");
    let contents = terminal.backend().vt100().screen().contents();
    assert!(!contents.contains("$ apply_patch"));
    assert_chatwidget_snapshot!("approval_modal_patch", normalize_snapshot_paths(contents));

    Ok(())
}

#[tokio::test]
async fn interrupt_preserves_unified_exec_processes() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    begin_unified_exec_startup(&mut chat, "call-1", "process-1", "sleep 5");
    begin_unified_exec_startup(&mut chat, "call-2", "process-2", "sleep 6");
    assert_eq!(chat.unified_exec_processes.len(), 2);

    handle_turn_interrupted(&mut chat, "turn-1");

    assert_eq!(chat.unified_exec_processes.len(), 2);

    chat.add_ps_output();
    let cells = drain_insert_history(&mut rx);
    let combined = cells
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        combined.contains("Background terminals"),
        "expected /ps to remain available after interrupt; got {combined:?}"
    );
    assert!(
        combined.contains("sleep 5") && combined.contains("sleep 6"),
        "expected /ps to list running unified exec processes; got {combined:?}"
    );

    let _ = drain_insert_history(&mut rx);
}

#[tokio::test]
async fn interrupt_preserves_unified_exec_wait_streak_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    handle_turn_started(&mut chat, "turn-1");

    let begin = begin_unified_exec_startup(&mut chat, "call-1", "process-1", "just fix");
    terminal_interaction(&mut chat, "call-1a", "process-1", "");

    handle_turn_interrupted(&mut chat, "turn-1");

    let cells = drain_insert_history(&mut rx);
    let combined = cells
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<Vec<_>>()
        .join("\n");
    let snapshot = format!("cells={}\n{combined}", cells.len());
    assert_chatwidget_snapshot!("interrupt_preserves_unified_exec_wait_streak", snapshot);

    end_exec(&mut chat, begin, "", "", /*exit_code*/ 0);
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|event| matches!(event, AppEvent::CompleteBackgroundCommand(_)))
    );
}

#[tokio::test]
async fn turn_complete_keeps_unified_exec_processes() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    begin_unified_exec_startup(&mut chat, "call-1", "process-1", "sleep 5");
    begin_unified_exec_startup(&mut chat, "call-2", "process-2", "sleep 6");
    assert_eq!(chat.unified_exec_processes.len(), 2);

    handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);

    assert_eq!(chat.unified_exec_processes.len(), 2);

    chat.add_ps_output();
    let cells = drain_insert_history(&mut rx);
    let combined = cells
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        combined.contains("Background terminals"),
        "expected /ps to remain available after turn complete; got {combined:?}"
    );
    assert!(
        combined.contains("sleep 5") && combined.contains("sleep 6"),
        "expected /ps to list running unified exec processes; got {combined:?}"
    );

    let _ = drain_insert_history(&mut rx);
}

#[tokio::test]
async fn apply_patch_events_emit_history_cells() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    // 1) Approval request -> proposed patch summary cell
    let mut changes = HashMap::new();
    changes.insert(
        PathBuf::from("foo.txt"),
        FileChange::Add {
            content: (1..=16).map(|line| format!("line {line}\n")).collect(),
        },
    );
    let ev = ApplyPatchApprovalRequestEvent {
        call_id: "c1".into(),
        turn_id: "turn-c1".into(),
        changes: codex_app_server_protocol::convert_patch_changes(
            &changes, /*environment_cwd*/ None,
        ),
        reason: None,
        grant_root: None,
    };
    handle_apply_patch_approval_request(&mut chat, "s1", ev);
    assert!(
        drain_insert_history(&mut rx).is_empty(),
        "expected approval request to surface via modal without emitting history cells"
    );

    // 2) Begin apply -> per-file apply block cell (no global header)
    let mut changes2 = HashMap::new();
    changes2.insert(
        PathBuf::from("foo.txt"),
        FileChange::Add {
            content: (1..=16).map(|line| format!("line {line}\n")).collect(),
        },
    );
    handle_patch_apply_begin(&mut chat, "c1", "turn-c1", changes2);
    let cells = drain_insert_history(&mut rx);
    assert!(!cells.is_empty(), "expected apply block cell to be sent");
    let blob = lines_to_single_string(cells.last().unwrap());
    insta::assert_snapshot!(blob, @"
    • Added foo.txt (+16 -0)
         1 +line 1
         2 +line 2
         3 +line 3
         4 +line 4
         5 +line 5
         6 +line 6
         7 +line 7
         8 +line 8
         9 +line 9
        10 +line 10
        11 +line 11
        12 +line 12
        13 +line 13
        14 +line 14
        15 +line 15
        16 +line 16
    ");

    // 3) End apply success -> success cell
    let mut end_changes = HashMap::new();
    end_changes.insert(
        PathBuf::from("foo.txt"),
        FileChange::Add {
            content: (1..=16).map(|line| format!("line {line}\n")).collect(),
        },
    );
    handle_patch_apply_end(
        &mut chat,
        "c1",
        "turn-c1",
        end_changes,
        AppServerPatchApplyStatus::Completed,
    );
    let cells = drain_insert_history(&mut rx);
    assert!(
        cells.is_empty(),
        "no success cell should be emitted anymore"
    );
}

#[tokio::test]
async fn apply_patch_manual_approval_adjusts_header() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let mut proposed_changes = HashMap::new();
    proposed_changes.insert(
        PathBuf::from("foo.txt"),
        FileChange::Add {
            content: "hello\n".to_string(),
        },
    );
    handle_apply_patch_approval_request(
        &mut chat,
        "s1",
        ApplyPatchApprovalRequestEvent {
            call_id: "c1".into(),
            turn_id: "turn-c1".into(),
            changes: codex_app_server_protocol::convert_patch_changes(
                &proposed_changes,
                /*environment_cwd*/ None,
            ),
            reason: None,
            grant_root: None,
        },
    );
    drain_insert_history(&mut rx);

    let mut apply_changes = HashMap::new();
    apply_changes.insert(
        PathBuf::from("foo.txt"),
        FileChange::Add {
            content: "hello\n".to_string(),
        },
    );
    handle_patch_apply_begin(&mut chat, "c1", "turn-c1", apply_changes);

    let cells = drain_insert_history(&mut rx);
    assert!(!cells.is_empty(), "expected apply block cell to be sent");
    let blob = lines_to_single_string(cells.last().unwrap());
    assert!(
        blob.contains("Added foo.txt") || blob.contains("Edited foo.txt"),
        "expected apply summary header for foo.txt: {blob:?}"
    );
}

#[tokio::test]
async fn apply_patch_manual_flow_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let mut proposed_changes = HashMap::new();
    proposed_changes.insert(
        PathBuf::from("foo.txt"),
        FileChange::Add {
            content: "hello\n".to_string(),
        },
    );
    handle_apply_patch_approval_request(
        &mut chat,
        "s1",
        ApplyPatchApprovalRequestEvent {
            call_id: "c1".into(),
            turn_id: "turn-c1".into(),
            changes: codex_app_server_protocol::convert_patch_changes(
                &proposed_changes,
                /*environment_cwd*/ None,
            ),
            reason: Some("Manual review required".into()),
            grant_root: None,
        },
    );
    let history_before_apply = drain_insert_history(&mut rx);
    assert!(
        history_before_apply.is_empty(),
        "expected approval modal to defer history emission"
    );

    let mut apply_changes = HashMap::new();
    apply_changes.insert(
        PathBuf::from("foo.txt"),
        FileChange::Add {
            content: "hello\n".to_string(),
        },
    );
    handle_patch_apply_begin(&mut chat, "c1", "turn-c1", apply_changes);
    let approved_lines = drain_insert_history(&mut rx)
        .pop()
        .expect("approved patch cell");

    assert_chatwidget_snapshot!(
        "apply_patch_manual_flow_history_approved",
        lines_to_single_string(&approved_lines)
    );
}

#[tokio::test]
async fn apply_patch_approval_sends_op_with_call_id() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    // Simulate receiving an approval request with a distinct event id and call id.
    let mut changes = HashMap::new();
    changes.insert(
        PathBuf::from("file.rs"),
        FileChange::Add {
            content: "fn main(){}\n".into(),
        },
    );
    let ev = ApplyPatchApprovalRequestEvent {
        call_id: "call-999".into(),
        turn_id: "turn-999".into(),
        changes: codex_app_server_protocol::convert_patch_changes(
            &changes, /*environment_cwd*/ None,
        ),
        reason: None,
        grant_root: None,
    };
    handle_apply_patch_approval_request(&mut chat, "sub-123", ev);

    // Approve via key press 'y'
    chat.handle_key_event(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));

    // Expect a thread-scoped PatchApproval op carrying the call id.
    let mut found = false;
    while let Ok(app_ev) = rx.try_recv() {
        if let AppEvent::SubmitThreadOp {
            op: Op::PatchApproval { id, decision },
            ..
        } = app_ev
        {
            assert_eq!(id, "call-999");
            assert_matches!(
                decision,
                codex_app_server_protocol::FileChangeApprovalDecision::Accept
            );
            found = true;
            break;
        }
    }
    assert!(found, "expected PatchApproval op to be sent");
}

#[tokio::test]
async fn apply_patch_full_flow_integration_like() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    // 1) Backend requests approval
    let mut changes = HashMap::new();
    changes.insert(
        PathBuf::from("pkg.rs"),
        FileChange::Add { content: "".into() },
    );
    handle_apply_patch_approval_request(
        &mut chat,
        "sub-xyz",
        ApplyPatchApprovalRequestEvent {
            call_id: "call-1".into(),
            turn_id: "turn-call-1".into(),
            changes: codex_app_server_protocol::convert_patch_changes(
                &changes, /*environment_cwd*/ None,
            ),
            reason: None,
            grant_root: None,
        },
    );

    // 2) User approves via 'y' and App receives a thread-scoped op
    chat.handle_key_event(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    let mut maybe_op: Option<Op> = None;
    while let Ok(app_ev) = rx.try_recv() {
        if let AppEvent::SubmitThreadOp { op, .. } = app_ev {
            maybe_op = Some(op);
            break;
        }
    }
    let op = maybe_op.expect("expected thread-scoped op after key press");

    // 3) App forwards to widget.submit_op, which pushes onto codex_op_tx
    chat.submit_op(op);
    let forwarded = op_rx
        .try_recv()
        .expect("expected op forwarded to codex channel");
    match forwarded {
        Op::PatchApproval { id, decision } => {
            assert_eq!(id, "call-1");
            assert_matches!(
                decision,
                codex_app_server_protocol::FileChangeApprovalDecision::Accept
            );
        }
        other => panic!("unexpected op forwarded: {other:?}"),
    }

    // 4) Simulate patch begin/end events from backend; ensure history cells are emitted
    let mut changes2 = HashMap::new();
    changes2.insert(
        PathBuf::from("pkg.rs"),
        FileChange::Add { content: "".into() },
    );
    handle_patch_apply_begin(&mut chat, "call-1", "turn-call-1", changes2);
    let mut end_changes = HashMap::new();
    end_changes.insert(
        PathBuf::from("pkg.rs"),
        FileChange::Add { content: "".into() },
    );
    handle_patch_apply_end(
        &mut chat,
        "call-1",
        "turn-call-1",
        end_changes,
        AppServerPatchApplyStatus::Completed,
    );
}

#[tokio::test]
async fn apply_patch_untrusted_shows_approval_modal() -> anyhow::Result<()> {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    // Ensure approval policy is untrusted (OnRequest)
    chat.config
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest.to_core())?;

    // Simulate a patch approval request from backend
    let mut changes = HashMap::new();
    changes.insert(
        PathBuf::from("a.rs"),
        FileChange::Add { content: "".into() },
    );
    handle_apply_patch_approval_request(
        &mut chat,
        "sub-1",
        ApplyPatchApprovalRequestEvent {
            call_id: "call-1".into(),
            turn_id: "turn-call-1".into(),
            changes: codex_app_server_protocol::convert_patch_changes(
                &changes, /*environment_cwd*/ None,
            ),
            reason: None,
            grant_root: None,
        },
    );

    // Render and ensure the approval modal title is present
    let area = Rect::new(0, 0, 80, 12);
    let mut buf = Buffer::empty(area);
    chat.render(area, &mut buf);

    let mut contains_title = false;
    for y in 0..area.height {
        let mut row = String::new();
        for x in 0..area.width {
            row.push(buf[(x, y)].symbol().chars().next().unwrap_or(' '));
        }
        if row.contains("Would you like to make the following edits?") {
            contains_title = true;
            break;
        }
    }
    assert!(
        contains_title,
        "expected approval modal to be visible with title 'Would you like to make the following edits?'"
    );

    Ok(())
}

#[tokio::test]
async fn apply_patch_request_omits_diff_summary_from_modal() -> anyhow::Result<()> {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    // Ensure we are in OnRequest so an approval is surfaced
    chat.config
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest.to_core())?;

    // Simulate backend asking to apply a patch adding two lines to README.md
    let mut changes = HashMap::new();
    changes.insert(
        PathBuf::from("README.md"),
        FileChange::Add {
            // Two lines (no trailing empty line counted)
            content: "line one\nline two\n".into(),
        },
    );
    handle_apply_patch_approval_request(
        &mut chat,
        "sub-apply",
        ApplyPatchApprovalRequestEvent {
            call_id: "call-apply".into(),
            turn_id: "turn-apply".into(),
            changes: codex_app_server_protocol::convert_patch_changes(
                &changes, /*environment_cwd*/ None,
            ),
            reason: None,
            grant_root: None,
        },
    );

    assert!(
        drain_insert_history(&mut rx).is_empty(),
        "expected approval request to render via modal instead of history"
    );

    let area = Rect::new(0, 0, 80, chat.desired_height(/*width*/ 80));
    let mut buf = ratatui::buffer::Buffer::empty(area);
    chat.render(area, &mut buf);
    let mut contents = String::new();
    for y in 0..area.height {
        for x in 0..area.width {
            contents.push(buf[(x, y)].symbol().chars().next().unwrap_or(' '));
        }
        contents.push('\n');
    }
    assert!(!contents.contains("README.md (+2 -0)"));
    assert!(!contents.contains("+line one"));
    assert!(!contents.contains("+line two"));

    Ok(())
}
