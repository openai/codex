use super::*;

#[tokio::test]
async fn image_result_live_and_replay_render_in_the_owning_call() {
    let item: AppServerThreadItemPayload = serde_json::from_value(json!({
        "type": "mcpToolCall", "id": "image", "server": "node_repl", "tool": "js",
        "status": "completed", "arguments": {"title": "Inspect screenshot", "code": "showImage()"},
        "result": {"content": [
            {"type": "text", "text": "Screenshot captured"},
            {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="}
        ]},
        "durationMs": 5
    })).expect("MCP image result");
    let mut outputs = Vec::new();
    for replay in [false, true] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        if replay {
            chat.replay_thread_item(item.clone(), "turn-1".into(), ReplayKind::ThreadSnapshot);
        } else {
            let mut started = item.clone();
            if let AppServerThreadItemPayload::McpToolCall { status, result, .. } = &mut started {
                *status = codex_app_server_protocol::McpToolCallStatus::InProgress;
                *result = None;
            }
            chat.on_mcp_tool_call_started(started, "turn-1".into());
            chat.on_mcp_tool_call_completed(item.clone());
        }
        let cells = drain_insert_history(&mut rx);
        assert_eq!(cells.len(), 1);
        outputs.push(lines_to_single_string(&cells[0]));
    }
    assert_eq!(outputs[0], outputs[1]);
    insta::assert_snapshot!(outputs[0]);
}

fn warehouse_item(id: &str, status: &str) -> AppServerThreadItemPayload {
    serde_json::from_value(json!({
        "type": "mcpToolCall", "id": id, "server": "warehouse", "tool": id,
        "status": status, "arguments": {},
        "result": if status == "completed" {
            json!({"content": [{"type": "text", "text": format!("{id} done")}]})
        } else {
            serde_json::Value::Null
        }
    }))
    .expect("MCP task fixture")
}

#[tokio::test]
async fn mcp_tool_call_progress_preserves_out_of_order_results_in_read_only_history() {
    let (mut chat, mut rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.read_only_history = true;
    drain_insert_history(&mut rx);
    for id in ["query", "export"] {
        chat.on_mcp_tool_call_started(warehouse_item(id, "inProgress"), "turn".into());
    }
    chat.on_mcp_tool_call_completed(warehouse_item("export", "completed"));
    assert!(drain_insert_history(&mut rx).is_empty());
    chat.on_mcp_tool_call_completed(warehouse_item("query", "completed"));
    let history = drain_insert_history(&mut rx);
    assert_eq!(history.len(), 2);
    assert!(lines_to_single_string(&history[0]).contains("query done"));
    assert!(lines_to_single_string(&history[1]).contains("export done"));
}

#[tokio::test]
async fn mcp_tool_call_progress_updates_only_the_matching_live_row() {
    use codex_app_server_protocol::McpToolCallProgressNotification;

    let (mut chat, mut rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread = ThreadId::new();
    chat.thread_id = Some(thread);
    // The in-process client may miss turn/started while receiving item/started.
    chat.turn_lifecycle.last_turn_id = Some("previous".into());
    chat.local_settings.tui.animations = false;
    drain_insert_history(&mut rx);
    let progress = |id: &str, message: &str| McpToolCallProgressNotification {
        thread_id: thread.to_string(),
        turn_id: "turn".into(),
        item_id: id.into(),
        message: message.into(),
    };
    let update = |chat: &mut ChatWidget, notification| {
        chat.handle_server_notification(
            ServerNotification::McpToolCallProgress(notification),
            /*replay_kind*/ None,
        );
    };

    for id in ["query", "export"] {
        chat.handle_server_notification(
            ServerNotification::ItemStarted(ItemStartedNotification::new(
                thread.to_string(),
                "turn".into(),
                warehouse_item(id, "inProgress"),
                /*started_at_ms*/ 1,
            )),
            /*replay_kind*/ None,
        );
        update(&mut chat, progress(id, "Queued"));
    }
    update(&mut chat, progress("query", "Scanning 12 of 30 partitions"));
    update(&mut chat, progress("export", "Waiting for your date range"));
    let revision = chat.transcript.active_cell_revision;
    for ignored in [
        progress("query", "Scanning 12 of 30 partitions"),
        progress("unknown", "Lost"),
        McpToolCallProgressNotification {
            turn_id: "old-turn".into(),
            ..progress("export", "Stale")
        },
        McpToolCallProgressNotification {
            thread_id: ThreadId::new().to_string(),
            ..progress("query", "Other thread")
        },
    ] {
        update(&mut chat, ignored);
    }
    assert_eq!(chat.transcript.active_cell_revision, revision);
    insta::assert_snapshot!(active_blob(&chat), @"
    • Calling warehouse.query({})
      └ Scanning 12 of 30 partitions
    • Calling warehouse.export({})
      └ Waiting for your date range
    ");
    let active = chat.transcript.active_cell.as_ref().expect("running calls");
    let compact = active
        .compact_hyperlink_lines(/*width*/ 64)
        .into_iter()
        .map(|line| line.line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(compact, @"
    • Calling warehouse.query
      └ Scanning 12 of 30 partitions
    • Calling warehouse.export
      └ Waiting for your date range
    ");
    assert!(drain_insert_history(&mut rx).is_empty());
    chat.on_mcp_tool_call_completed(warehouse_item("export", "completed"));
    update(&mut chat, progress("export", "Too late"));
    update(&mut chat, progress("query", "Finishing"));
    insta::assert_snapshot!(active_blob(&chat), @"
    • Calling warehouse.query({})
      └ Finishing
    • Called warehouse.export({})
      └ export done
    ");
    chat.on_mcp_tool_call_completed(warehouse_item("query", "completed"));
    update(&mut chat, progress("query", "Too late"));
    assert!(chat.transcript.active_cell.is_none());
    let history = drain_insert_history(&mut rx);
    assert_eq!(history.len(), 2);
    assert_eq!(
        lines_to_single_string(&history[0]),
        "• Called warehouse.query({})\n  └ query done\n"
    );
    assert_eq!(
        lines_to_single_string(&history[1]),
        "\n• Called warehouse.export({})\n  └ export done\n"
    );
}

#[tokio::test]
async fn mcp_tool_call_progress_follows_a_deferred_start_and_stops_at_interruption() {
    use codex_app_server_protocol::McpToolCallProgressNotification;

    let (mut chat, mut rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread = ThreadId::new();
    chat.thread_id = Some(thread);
    chat.turn_lifecycle.last_turn_id = Some("turn".into());
    drain_insert_history(&mut rx);
    chat.stream_controller = Some(StreamController::new(
        /*width*/ Some(80),
        &chat.config.cwd,
        chat.history_render_mode(),
    ));
    chat.on_mcp_tool_call_started(query_item("inProgress"), "turn".into());
    assert!(!chat.interrupts.is_empty());
    let progress = |message: &str| {
        ServerNotification::McpToolCallProgress(McpToolCallProgressNotification {
            thread_id: thread.to_string(),
            turn_id: "turn".into(),
            item_id: "call".into(),
            message: message.into(),
        })
    };
    for message in ["Queued", "Ready"] {
        chat.handle_server_notification(progress(message), /*replay_kind*/ None);
    }
    chat.stream_controller = None;
    chat.flush_interrupt_queue();
    assert!(active_blob(&chat).contains("Ready"));
    chat.finalize_turn();
    chat.handle_server_notification(progress("Too late"), /*replay_kind*/ None);
    assert!(chat.transcript.active_cell.is_none());
    let history = drain_insert_history(&mut rx);
    assert_eq!(history.len(), 1);
    insta::assert_snapshot!(lines_to_single_string(&history[0]), @"
    • Called warehouse.query({})
      └ Error: interrupted
    ");
}

#[tokio::test]
async fn mcp_tool_call_progress_survives_an_interleaved_command() {
    let (mut chat, mut rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread = ThreadId::new();
    chat.thread_id = Some(thread);
    chat.turn_lifecycle.last_turn_id = Some("turn".into());
    chat.local_settings.tui.animations = false;
    drain_insert_history(&mut rx);
    chat.on_mcp_tool_call_started(query_item("inProgress"), "turn".into());
    begin_exec(&mut chat, "running", "sleep 5");
    let mut cells = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => Some(cell),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(cells.len(), 1);
    let row = cells.pop().expect("retained MCP call");
    assert!(row.is_pending_tool());
    chat.stream_controller = Some(StreamController::new(
        /*width*/ Some(80),
        &chat.config.cwd,
        chat.history_render_mode(),
    ));
    chat.handle_server_notification(
        ServerNotification::McpToolCallProgress(
            codex_app_server_protocol::McpToolCallProgressNotification {
                thread_id: thread.to_string(),
                turn_id: "turn".into(),
                item_id: "call".into(),
                message: "Scanning".into(),
            },
        ),
        /*replay_kind*/ None,
    );
    assert_eq!(
        lines_to_single_string(&row.raw_lines()),
        "Calling warehouse.query({})\nScanning\n"
    );
    let limit = crate::tool_output::MAX_PREVIEW_LINE_BYTES;
    chat.handle_mcp_progress_now(codex_app_server_protocol::McpToolCallProgressNotification {
        thread_id: thread.to_string(),
        turn_id: "turn".into(),
        item_id: "call".into(),
        message: "🟩".repeat(limit),
    });
    let text = lines_to_single_string(&row.raw_lines());
    let status = text.lines().last().expect("bounded status");
    assert!(status.ends_with('…'));
    assert!(status.len() <= limit);
    chat.stream_controller = None;
    chat.on_mcp_tool_call_completed(query_item("completed"));
    assert!(!row.is_pending_tool());
    assert!(chat.transcript.mcp_calls.is_empty());
    assert_eq!(
        lines_to_single_string(&row.display_lines(/*width*/ 80)),
        "• Called warehouse.query({})\n  └ Query result\n"
    );
    assert!(drain_insert_history(&mut rx).is_empty());
    assert!(active_blob(&chat).contains("Running sleep 5"));
}

fn query_item(status: &str) -> AppServerThreadItemPayload {
    serde_json::from_value(json!({
        "type": "mcpToolCall", "id": "call", "server": "warehouse", "tool": "query",
        "status": status, "arguments": {},
        "result": (status == "completed").then(|| json!({"content": [{"type": "text", "text": "Query result"}]})),
    }))
    .expect("MCP query")
}

#[tokio::test]
async fn cloud_recovery_finishes_a_seen_mcp_call_only_in_its_owning_turn() {
    use codex_app_server_protocol::ThreadItem;

    let (mut chat, mut rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    handle_turn_started(&mut chat, "current");
    chat.on_mcp_tool_call_started(query_item("inProgress"), "current".into());
    chat.flush_active_cell();
    let row = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) if cell.is_pending_tool() => Some(cell),
            _ => None,
        })
        .expect("retained query");
    handle_turn_completed(&mut chat, "previous", /*duration_ms*/ None);
    assert!(row.is_pending_tool());

    let mut turn = app_server_turn(
        "current",
        AppServerTurnStatus::Completed,
        /*duration_ms*/ None,
        /*error*/ None,
    );
    turn.items
        .push(ThreadItem::untimed(query_item("completed")));
    let current = Some("current");
    chat.replay_cloud_recovery(
        vec![turn],
        current,
        &std::collections::HashSet::from(["call".to_string()]),
        &crate::chatwidget::CloudReplayCorrections::default(),
        current,
    );
    assert!(!row.is_pending_tool());
    insta::assert_snapshot!(lines_to_single_string(&row.display_lines(/*width*/ 80)), @"
    • Called warehouse.query({})
      └ Query result
    ");
}

#[tokio::test]
async fn mcp_calls_release_native_scrollback_when_the_attachment_stops() {
    use codex_app_server_protocol::ThreadStatus;
    use codex_app_server_protocol::ThreadStatusChangedNotification;

    for disconnected in [false, true] {
        let (mut chat, mut rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
        let thread = ThreadId::new();
        chat.thread_id = Some(thread);
        chat.on_task_started();
        chat.turn_lifecycle.running_from_history = true;
        chat.replay_thread_item(
            query_item("inProgress"),
            "turn".into(),
            ReplayKind::ThreadSnapshot,
        );
        chat.flush_active_cell();
        let row = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) if cell.is_pending_tool() => Some(cell),
                _ => None,
            })
            .expect("retained query");
        if disconnected {
            chat.handle_mcp_progress_now(
                codex_app_server_protocol::McpToolCallProgressNotification {
                    thread_id: thread.to_string(),
                    turn_id: "turn".into(),
                    item_id: "call".into(),
                    message: "\x1b[31mScanning\x1b[0m\n12\tpartitions\x07".into(),
                },
            );
            chat.pause_unavailable_thread();
            insta::assert_snapshot!(lines_to_single_string(&row.display_lines(/*width*/ 80)), @"
            • Calling warehouse.query({})
              └ Scanning 12 partitions
            ");
        } else {
            chat.handle_server_notification(
                ServerNotification::ThreadStatusChanged(ThreadStatusChangedNotification {
                    thread_id: thread.to_string(),
                    status: ThreadStatus::Idle,
                }),
                /*replay_kind*/ None,
            );
        }
        assert!(!row.is_pending_tool());
        assert!(row.transcript_animation_tick().is_none());
    }
}

#[tokio::test]
async fn mcp_result_survives_a_plan_tail_refresh() {
    let (mut chat, mut rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::CollaborationModes, /*enabled*/ true);
    let plan_mask = collaboration_modes::mask_for_kind(chat.model_catalog.as_ref(), ModeKind::Plan)
        .expect("plan collaboration mask");
    chat.set_collaboration_mask(plan_mask);
    chat.on_plan_delta("| Step | Owner |\n".to_string());
    assert!(chat.active_cell_is_stream_tail());
    chat.on_mcp_tool_call_started(query_item("inProgress"), "turn".into());
    drain_insert_history(&mut rx);
    assert!(chat.sync_active_stream_tail());
    chat.on_mcp_tool_call_completed(query_item("completed"));
    let rows = drain_insert_history(&mut rx);
    assert_eq!(rows.len(), 1);
    insta::assert_snapshot!(lines_to_single_string(&rows[0]), @"
    • Called warehouse.query({})
      └ Query result
    ");
}
