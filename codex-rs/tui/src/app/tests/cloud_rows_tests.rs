#![cfg(test)]
//! A visible Cloud task keeps its editor while history and live events arrive.

use super::*;
use crate::app::agents_overview::tests::overview_session_stub;
use crate::app::agents_overview::tests::overview_thread;
use crate::app::backend_sessions::BackendSessions;
use crate::backend_id::BackendId;
use codex_app_server_client::CloudCommand;
use codex_app_server_client::CloudOperation;
use codex_app_server_protocol::ThreadStatus::Idle;
use futures::FutureExt;
use pretty_assertions::assert_eq;
use serde_json::json;

async fn next_command(app: &mut App, commands: &mut mpsc::Receiver<CloudCommand>) -> CloudCommand {
    loop {
        let command = tokio::select! {
            _ = app.agents_overview.cloud_rows.next() => panic!("Cloud row finished too soon"),
            command = commands.recv() => command.expect("Cloud row command"),
        };
        // The editor may ask for @-mention targets, but never more history.
        if let CloudOperation::Request(request) = &command.operation
            && matches!(request.as_ref(), ClientRequest::PluginInstalled { .. })
        {
            let _ = command.response.send(Ok(Ok(json!({"marketplaces": []}))));
        } else {
            return command;
        }
    }
}

async fn finish_row(app: &mut App, tui: &mut tui::Tui, hosts: &mut BackendSessions, id: ThreadKey) {
    let (key, result) = app.agents_overview.cloud_rows.next().await;
    assert_eq!(key, id);
    app.finish_cloud_row(tui, hosts, key, result).await;
}

enum CloudNavigation {
    ReuseHistory,
    Archived,
    StartAnotherTask,
    ForkCurrentTask,
    SignInChangedInEditor,
    ResumePicker,
    TerminalResumed,
}

#[tokio::test]
async fn cloud_replies_can_finish_in_either_order_without_initial_history() -> Result<()> {
    use itertools::Itertools;

    let mut transcripts = Vec::new();
    let replies = [
        ("Second", "Second", "Second"),
        ("::git-st", r#"::git-stage{cwd="/repo"}"#, "First"),
    ];
    for ((delta, final_text, latest), reverse) in
        replies.into_iter().cartesian_product([false, true])
    {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let mode = crate::ThreadParamsMode::Cloud;
        app.chat_widget.thread_params_mode = mode;
        let (client, _commands, _events) =
            codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
        let client = codex_app_server_client::AppServerClient::Cloud(client);
        let mut server = AppServerSession::new(app.selected_backend_id(), client, mode);
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let id = ThreadId::new();
        let mut notifications = [
            agent_message_delta_notification(id, "turn", "a", "Fir"),
            agent_message_delta_notification(id, "turn", "b", delta),
            completed_item(id, "turn", test_agent_message("a", "First")),
            completed_item(id, "turn", test_agent_message("b", final_text)),
        ];
        if reverse {
            notifications[2..].reverse();
        }
        for event in notifications {
            app.chat_widget.apply_parked_notification(event);
            drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        }
        let cells = app.transcript_cells.iter();
        let lines = cells.flat_map(|cell| cell.display_lines(/*width*/ 120));
        transcripts.push(lines.filter(|line| line.width() > 0).join(" | "));
        assert_eq!(app.chat_widget.last_agent_markdown_text(), Some(latest));
    }
    insta::assert_snapshot!(transcripts.join("\n"), @"
    • First | • Second
    • First | • Second
    • First
    • First
    ");
    Ok(())
}

#[tokio::test]
async fn starting_a_cloud_task_cancels_the_previous_editors_retry() -> Result<()> {
    let open = exercise_cloud_navigation(CloudNavigation::StartAnotherTask);
    tokio::time::timeout(Duration::from_secs(15), open).await?
}

#[tokio::test]
async fn forking_a_connecting_cloud_task_does_not_reselect_the_parent() -> Result<()> {
    let open = exercise_cloud_navigation(CloudNavigation::ForkCurrentTask);
    tokio::time::timeout(Duration::from_secs(15), open).await?
}

#[tokio::test]
async fn resume_picker_revokes_a_pending_cloud_selection() -> Result<()> {
    let open = exercise_cloud_navigation(CloudNavigation::ResumePicker);
    tokio::time::timeout(Duration::from_secs(15), open).await?
}

#[tokio::test]
async fn resuming_the_terminal_rechecks_cloud_login_before_installing_history() -> Result<()> {
    let open = exercise_cloud_navigation(CloudNavigation::TerminalResumed);
    tokio::time::timeout(Duration::from_secs(15), open).await?
}

#[tokio::test]
async fn editor_return_rechecks_cloud_login_before_installing_history() -> Result<()> {
    let open = exercise_cloud_navigation(CloudNavigation::SignInChangedInEditor);
    tokio::time::timeout(Duration::from_secs(15), open).await?
}

#[tokio::test]
async fn held_visible_cloud_row_opens_a_real_editor_and_reuses_its_history() -> Result<()> {
    let open = exercise_cloud_navigation(CloudNavigation::ReuseHistory);
    tokio::time::timeout(Duration::from_secs(15), open).await?
}

#[tokio::test]
async fn archived_cloud_task_opens_read_only_and_cancels_only_the_send() -> Result<()> {
    let open = exercise_cloud_navigation(CloudNavigation::Archived);
    tokio::time::timeout(Duration::from_secs(15), open).await?
}

async fn exercise_cloud_navigation(navigation: CloudNavigation) -> Result<()> {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let owner = BackendId::new();
    let (source_id, id) = (ThreadId::new(), ThreadId::new());
    let (key, source) = (owner.thread(id), owner.thread(source_id));
    let (cloud, mut commands, inbox) = overview_session_stub(owner, crate::ThreadParamsMode::Cloud);
    app.app_server_target = AppServerTarget::Cloud;
    app.bind_test_backend(owner);
    let sender = app.app_event_tx.clone();
    app.chat_widget.rebind_parked_view(&sender, source);
    app.bind_thread_view(Some(source_id));
    app.chat_widget
        .begin_cloud_connection(source_id, /*thread_name*/ None);
    app.backend_registry = crate::app::backend_registry::BackendRegistry::new([owner].into());
    app.backend_registry.connect(&cloud);
    assert!(app.backend_registry.observe(owner, id));

    let mut row = overview_thread(id, /*parent_thread_id*/ None, "Task", Idle);
    let prompts = ["first prompt", "last prompt"];
    let answers = ["saved response", "live response"];
    let [first, last] = prompts.map(|s| test_user_message(s, s));
    let [reply, live] = answers.map(|s| test_agent_message(s, s));
    let items = vec![first.clone(), last, reply.clone()];
    row.turns = vec![test_turn("saved-turn", TurnStatus::Completed, items)];
    let ok = async |_: &codex_app_server_client::CloudRequestHandle| true;
    app.ensure_thread_channel(id); // A notification can arrive before the session.
    app.threads.overview.threads.insert(id, Some(row.clone()));
    let mut older = overview_thread(
        ThreadId::new(),
        /*parent_thread_id*/ None,
        "Older",
        Idle,
    );
    older.updated_at -= 1;
    let view = app.agents_overview_view(vec![row.clone(), older], Some(id));
    app.agents_overview.workspace.replace_view(view.clone());
    app.agents_overview.workspace.focus_center();

    let hosts = &mut BackendSessions::new(cloud);
    let slot = hosts.registered_slot(owner);
    let tui = &mut crate::tui::test_support::make_test_tui()?;
    app.update_cloud_rows(tui, hosts);
    let mut held = Some(next_command(&mut app, &mut commands).await);

    let server = hosts.session_at_mut(slot);
    let event = |n| AppServerEvent::ServerNotification(Box::new(n));
    tui.set_owned_screen(/*owned*/ false)?;
    app.select_agents_overview_thread(tui, server, id).await?;
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|e| matches!(e, AppEvent::ResumeBackendSession(t) if t.thread_id == id))
    );

    tui.set_owned_screen(/*owned*/ true)?;
    crate::app::test_support::enable_side_retention(&mut app)?;
    app.local_settings.tui.close_command_center_on_chat_switch = true;
    // One poll per input, with no opportunity for the held history request to complete.
    for (key, selected) in [('j', 1), ('k', 0)] {
        let event = TuiEvent::Key(KeyCode::Char(key).into());
        crate::boxed_future!(app.handle_tui_event(tui, server, event))
            .now_or_never()
            .expect("navigation should finish in the current poll")?;
        assert_eq!(app.overview_selected_index(), Some(selected));
    }
    app.handle_workspace_key(tui, server, KeyCode::Enter.into())
        .await;
    let target = loop {
        match events.try_recv()? {
            event @ AppEvent::SelectAgentsOverviewThread { .. } => {
                Box::pin(app.handle_event(tui, server, event)).await?;
            }
            AppEvent::FocusCloudTask(target) => break target,
            _ => {}
        }
    };
    assert_eq!(app.thread_views.current_key(), Some(source));
    assert!(app.workspace_center_owns_input());
    assert!(app.backend_registry.observe(owner, source_id));
    let mut previous = target.clone();
    previous.target.thread_id = source_id;
    // A blocked handoff returns Ok without displaying the selected editor.
    app.chat_widget.fork_in_progress = true;
    app.focus_cloud(tui, hosts, &target, ok).await.unwrap();
    assert!(app.workspace_center_owns_input());
    app.chat_widget.fork_in_progress = false;

    // The selected editor takes focus before its history request completes.
    app.focus_cloud(tui, hosts, &target, ok).await.unwrap();
    assert_eq!(app.thread_views.current_key(), Some(key));
    assert!(app.chat_widget.cloud_connection_pending());
    assert!(!app.ready_for_migration_hint());
    assert!(!app.agents_overview.workspace.is_open());
    let widget = app.chat_widget.view_id().clone();
    for event in [
        TuiEvent::Paste("abc".into()),
        TuiEvent::Key(KeyCode::Left.into()),
        TuiEvent::Draw,
    ] {
        crate::boxed_future!(app.handle_tui_event(tui, hosts.session_at_mut(slot), event))
            .now_or_never()
            .expect("editing and drawing should finish in the current poll")?;
    }
    let draft = app.chat_widget.composer_draft_snapshot();
    assert_eq!((draft.text.as_str(), draft.cursor), ("abc", 2));
    app.agents_overview.cloud_rows.preview(key).unwrap().preview = None;
    app.refresh_owned_transcript(tui)?;
    let frame = crate::app::owned_transcript::tests::buffer_text(tui.terminal.previous_buffer());
    assert!(!frame.contains("T R A N S C R I P T"));
    insta::allow_duplicates! {
        insta::assert_snapshot!(frame.lines().find(|l| l.contains("Loading")).unwrap().trim(), @"│    Loading…    │");
    }
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    assert!(app.chat_widget.cloud_submission_pending());
    let popup = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    assert!(popup.contains("Queued for Cloud"), "{popup}");
    app.chat_widget.read_only_history = true;
    app.chat_widget
        .restore_startup_input_when_ready(&mut None, &mut false);
    assert!(app.chat_widget.cloud_submission_pending());
    app.chat_widget.read_only_history = false;
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    assert!(!app.chat_widget.cloud_submission_pending());
    assert_eq!(app.chat_widget.composer_draft_snapshot().cursor, 2);
    // Cached previews contain items without turn metadata. A final answer
    // closes the preceding progress, but the next task is still running.
    app.local_settings.tui.collapse_turn_details = true;
    let items = Arc::new(serde_json::from_value(json!([
        {"type": "agentMessage", "id": "done", "phase": "commentary", "text": "Earlier progress"},
        reply,
        test_user_message("next", "Another task"),
        {"type": "agentMessage", "id": "active", "phase": "commentary", "text": "Live progress"}
    ]))?);
    let preview =
        crate::reactive::Resource::load(Some(items), tui.frame_requester(), std::future::pending());
    app.agents_overview.cloud_rows.preview(key).unwrap().preview = Some(preview);
    app.refresh_owned_transcript(tui)?;
    let frame = crate::app::owned_transcript::tests::buffer_text(tui.terminal.previous_buffer());
    assert!(!frame.contains("Earlier progress"), "{frame}");
    let mut lines = frame.lines().map(str::trim);
    insta::allow_duplicates! {
        insta::assert_snapshot!(lines.find(|l| l.contains(answers[0])).unwrap(), @"• saved response");
        insta::assert_snapshot!(lines.find(|l| l.contains("progress")).unwrap(), @"• Live progress");
        insta::assert_snapshot!(lines.find(|l| l.contains(&draft.text)).unwrap(), @"› abc");
    }

    for (collapse, detailed, raw) in [
        (false, false, false),
        (true, true, false),
        (true, false, true),
        (true, false, false),
    ] {
        app.local_settings.tui.collapse_turn_details = collapse;
        app.chat_widget.set_raw_output_mode(raw);
        let mode = app.chat_widget.history_render_mode();
        app.transcript_view.set_presentation(detailed, mode);
        app.refresh_owned_transcript(tui)?;
        let frame =
            crate::app::owned_transcript::tests::buffer_text(tui.terminal.previous_buffer());
        let expanded = !collapse || detailed || raw;
        assert_eq!(frame.contains("Earlier progress"), expanded, "{frame}");
    }

    let config = toml::from_str("[editor]\nmove_line_start = 'pagedown'")?;
    let keymap = RuntimeKeymap::from_config(&config).unwrap();
    let original = std::mem::replace(&mut app.keymap, keymap);
    let server = hosts.session_at_mut(slot);
    let page_down = TuiEvent::Key(KeyCode::PageDown.into());
    let page_up = TuiEvent::Key(KeyCode::PageUp.into());
    assert!(!app.handle_owned_transcript_event(tui, server, &page_down)?);
    assert!(app.handle_owned_transcript_event(tui, server, &page_up)?);
    app.keymap = original;
    // A queued submission freezes the composer, including Ctrl+G.
    if !matches!(navigation, CloudNavigation::SignInChangedInEditor) {
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
    }
    let draft = app.chat_widget.composer_draft_snapshot();
    if matches!(navigation, CloudNavigation::Archived) {
        let error = codex_app_server_protocol::JSONRPCErrorError {
            code: -32600,
            message: "Archived".into(),
            data: Some(json!({"errorType": "thread_archived", "threadId": row.id})),
        };
        held.take().unwrap().response.send(Ok(Err(error))).unwrap();
        let serve = async {
            let read = commands.recv().await.unwrap();
            assert!(
                matches!(read.operation, CloudOperation::Request(req) if matches!(req.as_ref(), ClientRequest::ThreadRead { .. }))
            );
            read.response.send(Ok(Ok(json!({"thread": row})))).unwrap();
        };
        finish_row(&mut app, tui, hosts, key).await;
        assert_eq!(app.archived_cloud_selection(), Some(key));
        tokio::join!(app.open_archived(tui, hosts, key, ok), serve);
        drain_app_events(&mut app, tui, hosts.session_at_mut(slot), &mut events).await?;
        assert!(app.chat_widget.is_archived_view());
        assert!(!app.chat_widget.cloud_submission_pending());
        assert!(!app.chat_widget.cloud_connection_pending());
        assert_eq!(app.chat_widget.composer_draft_snapshot(), draft);
        let history = app.render_transcript_lines_for_reflow(/*width*/ 80);
        let transcript: String = history.lines.iter().map(rendered_line_text).collect();
        assert!(transcript.contains(answers[0]));
        return Ok(());
    }
    app.focus_cloud(tui, hosts, &previous, ok).await.unwrap();
    // A queued selection from the original dock cannot dismiss a reopened one.
    app.agents_overview.workspace.replace_view(view);
    app.agents_overview.workspace.focus_center();
    app.focus_cloud(tui, hosts, &target, ok).await.unwrap();
    assert!(app.agents_overview.workspace.is_open());
    app.close_command_center(tui, hosts.session_at(slot)).await;
    let saved = |item: &ThreadItemPayload| event(completed_item(id, "saved-turn", item.clone()));
    use CloudOperation::*;
    let lookup_pending = |a: &App| a.backend_registry.skill_lookup(owner).is_some();
    for visit in ["initial", "revisit", "retry"] {
        let revisit = visit == "revisit";
        if visit == "retry" {
            let done = test_turn("running", TurnStatus::Completed, vec![]);
            row.turns.push(done);
            app.update_cloud_rows(tui, hosts);
            held = Some(next_command(&mut app, &mut commands).await);
        }
        if let Some(prepare) = held.take() {
            let PrepareVisibleThread { mut history, .. } = prepare.operation else {
                panic!("expected preparation for {id}");
            };
            let settings = json!({
                "thread": &row, "model": "gpt-5.5", "modelProvider": row.model_provider,
                "cwd": row.cwd, "approvalPolicy": "never", "approvalsReviewer": "user",
                "sandbox": {"type": "readOnly"},
            });
            prepare.response.send(Ok(Ok(settings))).unwrap();
            finish_row(&mut app, tui, hosts, key).await;
            let server = hosts.session_at(slot);
            for item in [&first, &reply, &live] {
                app.handle_app_server_event(server, saved(item)).await;
            }
            let commit = next_command(&mut app, &mut history).await;
            assert!(matches!(commit.operation, CommitPreparedResume));
            commit.response.send(Ok(Ok(json!(null)))).unwrap();
            finish_row(&mut app, tui, hosts, key).await;

            // Speculative history stays private until the worker validates the login.
            if visit == "initial" {
                assert!(!lookup_pending(&app));
                let details = app.agents_overview_details(&row, &Default::default());
                assert!(app.transcript_cells.is_empty() && details.last_message.is_none());
            }
        } else {
            app.focus_cloud(tui, hosts, &previous, ok).await.unwrap();
            app.observe_parked_root_event(owner, &saved(&first)).await;
            app.focus_cloud(tui, hosts, &target, ok).await.unwrap();
        }
        assert!(app.chat_widget.cloud_connection_pending());
        app.update_cloud_rows(tui, hosts);
        if visit == "initial" && matches!(navigation, CloudNavigation::ReuseHistory) {
            let stale = next_command(&mut app, &mut commands).await;
            assert!(matches!(stale.operation, SelectLoadedThread(_)));
            let task = overview_thread(source_id, /*parent_thread_id*/ None, "Peer", Idle);
            let view = app.agents_overview_view(vec![row.clone(), task], Some(source_id));
            app.agents_overview.workspace.replace_view(view);
            app.agents_overview.workspace.focus_center();
            app.update_cloud_rows(tui, hosts);
            let open = next_command(&mut app, &mut commands).await;
            assert!(matches!(open.operation, PrepareVisibleThread { .. }));
            assert!(!stale.response.is_closed());
            app.thread_views.switch(source).unwrap();
            app.update_cloud_rows(tui, hosts);
            assert!(app.agents_overview.cloud_rows.contains(key));
            assert!(app.agents_overview.cloud_rows.preparing(key));
            assert!(stale.response.is_closed());
            app.thread_views.switch(key).unwrap();
            app.close_command_center(tui, hosts.session_at(slot)).await;
            app.update_cloud_rows(tui, hosts);
        }
        let select = next_command(&mut app, &mut commands).await;
        assert!(matches!(select.operation, SelectLoadedThread(key) if key == id.to_string()));
        if revisit && matches!(navigation, CloudNavigation::ForkCurrentTask) {
            let peer = overview_thread(source_id, /*parent_thread_id*/ None, "Peer", Idle);
            let view = app.agents_overview_view(vec![row.clone(), peer], Some(id));
            app.agents_overview.workspace.replace_view(view);
            app.agents_overview.workspace.focus_center();
            let server = hosts.session_at_mut(slot);
            app.handle_workspace_key(tui, server, KeyCode::Char('f').into())
                .await;
            let fork = std::iter::from_fn(|| events.try_recv().ok())
                .find(|e| matches!(e, AppEvent::ForkAgentsOverviewThread { .. }))
                .unwrap();
            app.handle_event(tui, server, fork).await?;
            assert!(select.response.is_closed());
            assert!(app.chat_widget.fork_in_progress);
            assert!(app.chat_widget.cloud_connection_pending());
            let ready = std::iter::from_fn(|| events.try_recv().ok())
                .find(|e| matches!(e, AppEvent::ForkAgentsOverviewThreadReady { thread_id } if *thread_id == id))
                .unwrap();

            // The next loop may preload the peer, but must not reselect the fork parent first.
            app.update_cloud_rows(tui, hosts);
            let open = next_command(&mut app, &mut commands).await;
            assert!(matches!(open.operation, PrepareVisibleThread { params, .. }
                if params.thread_id == source_id.to_string()));

            // Going offline rejects the queued fork. Reconnecting can now reselect the parent.
            app.reconnect.offline = true;
            app.handle_event(tui, hosts.session_at_mut(slot), ready)
                .await?;
            assert!(!app.chat_widget.fork_in_progress);
            app.reconnect.offline = false;
            app.update_cloud_rows(tui, hosts);
            let fresh = next_command(&mut app, &mut commands).await;
            assert!(matches!(fresh.operation, SelectLoadedThread(key) if key == id.to_string()));
            return Ok(());
        }
        if matches!(navigation, CloudNavigation::ResumePicker) {
            tui.set_alt_screen_enabled(/*enabled*/ false);
            tui.pause_events();
            let mut picker = Box::pin(app.open_resume_picker_for_backends(tui, hosts));
            assert!(picker.as_mut().now_or_never().is_none());
            assert!(select.response.is_closed());
            return Ok(());
        }
        if matches!(navigation, CloudNavigation::StartAnotherTask) {
            let mut start = Box::pin(app.start_agents_overview_session(
                tui,
                hosts.session_at_mut(slot),
                /*cwd*/ None,
                /*managed_worktree*/ None,
                /*startup_draft*/ None,
            ));
            assert!(start.as_mut().now_or_never().is_none());
            // A busy reply would normally enqueue another selection.
            assert!(select.response.send(Ok(Ok(json!(null)))).is_err());
            return Ok(());
        }
        select.response.send(Ok(Ok(json!(true)))).unwrap();
        if matches!(
            navigation,
            CloudNavigation::SignInChangedInEditor | CloudNavigation::TerminalResumed
        ) {
            // Cloud granted access, but the UI hasn't consumed the result yet.
            tokio::task::yield_now().await;
            if matches!(navigation, CloudNavigation::TerminalResumed) {
                let _ = app.begin_tui_event(tui, hosts.session_at(slot), TuiEvent::Resume);
            } else {
                let ctrl_g = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL);
                for event in [TuiEvent::Key(ctrl_g), TuiEvent::Draw] {
                    let server = hosts.session_at_mut(slot);
                    crate::boxed_future!(app.handle_tui_event(tui, server, event)).await?;
                    app.update_cloud_rows(tui, hosts);
                }
                assert_eq!(
                    app.chat_widget.external_editor_state(),
                    ExternalEditorState::Active
                );
                app.reset_external_editor_state(tui);
            }
            app.update_cloud_rows(tui, hosts);
            let fresh = next_command(&mut app, &mut commands).await;
            assert!(matches!(fresh.operation, SelectLoadedThread(key) if key == id.to_string()));
            let error = std::io::Error::other(codex_app_server_client::CloudRecoverySignInChanged);
            fresh.response.send(Err(error)).unwrap();
            finish_row(&mut app, tui, hosts, key).await;
            assert!(app.agents_overview.cloud_rows.sign_in_required(owner));
            assert!(app.transcript_cells.is_empty());
            assert!(!app.chat_widget.cloud_submission_pending());
            assert_eq!(app.chat_widget.composer_draft_snapshot(), draft);
            return Ok(());
        }
        if revisit {
            // Admission must not override a later stream loss already in the inbox.
            let delta = agent_message_delta_notification(source_id, "other", "item", "text");
            for _ in 0..8 {
                inbox.send(event(delta.clone()))?;
            }
            finish_row(&mut app, tui, hosts, key).await;
            assert!(app.chat_widget.cloud_connection_pending());
            app.update_cloud_rows(tui, hosts);
            let again = next_command(&mut app, &mut commands).await;
            assert!(matches!(again.operation, SelectLoadedThread(_)));
            again.response.send(Ok(Ok(json!(true)))).unwrap();
            inbox.send(event(turn_started_notification(id, "running")))?;
            let loss = serde_json::from_value(json!({
                "threadId": id.to_string(), "turnId": "running", "willRetry": false,
                "error": { "message": "Cloud reply stream disconnected." }
            }))?;
            inbox.send(AppServerEvent::ThreadStreamDisconnected(loss))?;
        }
        finish_row(&mut app, tui, hosts, key).await;
        if visit == "initial" {
            assert!(lookup_pending(&app));
        }
        app.drain_active_thread_events(tui).await?;
        drain_app_events(&mut app, tui, hosts.session_at_mut(slot), &mut events).await?;
        let rendered = app.render_transcript_lines_for_reflow(/*width*/ 80);
        let transcript: String = rendered.lines.iter().map(rendered_line_text).collect();
        for text in prompts.into_iter().chain(answers) {
            assert_eq!(transcript.matches(text).count(), 1, "{transcript}");
        }

        if visit == "initial" {
            assert!(app.ready_for_migration_hint());
            assert!(app.chat_widget.task_mentions_enabled());
            assert!(app.chat_widget.cloud_submission_pending());
            app.chat_widget.handle_key_event(KeyCode::Esc.into());
        }
        assert_eq!(app.thread_unavailable(id), revisit);
        assert_eq!(app.chat_widget.cloud_connection_pending(), revisit);
        assert_eq!(app.task_root, Some(key));
        assert_eq!(*app.chat_widget.view_id(), widget);
        assert_eq!(app.chat_widget.composer_draft_snapshot(), draft);
        assert!(commands.is_empty(), "selection must not reread history");
        let view = app.agents_overview_view(vec![row.clone()], Some(id));
        app.chat_widget.show_bottom_pane_view(Box::new(view));
        app.focus_cloud(tui, hosts, &target, ok).await.unwrap();
        assert!(!app.agents_overview_present());
    }
    app.focus_cloud(tui, hosts, &previous, ok).await.unwrap();
    app.update_cloud_rows(tui, hosts);
    app.chat_widget.handle_paste("keep this".into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    assert!(app.chat_widget.cloud_submission_pending());
    let held = next_command(&mut app, &mut commands).await;
    let error = std::io::ErrorKind::Unsupported.into();
    held.response.send(Err(error)).unwrap();
    finish_row(&mut app, tui, hosts, owner.thread(source_id)).await;
    app.update_cloud_rows(tui, hosts);
    app.threads.overview.archived_threads.insert(source_id);
    assert_eq!(app.archived_cloud_selection(), Some(source));
    app.threads.overview.archived_threads.remove(&source_id);
    let popup = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    assert!(popup.contains("Try again"), "{popup}");
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    while let Some(event) = events.recv().await {
        if let AppEvent::RetryCloudTask(retry) = event {
            assert_eq!(retry, owner.thread(source_id));
            app.retry_cloud_task(retry);
            break;
        }
    }
    assert!(app.chat_widget.cloud_submission_pending());
    assert_eq!(app.chat_widget.composer_draft_snapshot().text, "keep this");

    app.focus_cloud(tui, hosts, &target, ok).await.unwrap();
    app.update_cloud_rows(tui, hosts);
    assert_eq!(app.chat_widget.composer_draft_snapshot().text, draft.text);
    app.chat_widget.handle_key_event(KeyCode::Left.into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    assert!(app.chat_widget.cloud_submission_pending());
    let draft = app.chat_widget.composer_draft_snapshot();
    let select = next_command(&mut app, &mut commands).await;
    row.originator = Some("codex_cloud".into());
    let pins = crate::app::agents_overview_pins::OverviewPins::shared(Vec::new());
    app.agents_overview.pins_by_backend.insert(owner, pins);
    let view = app.agents_overview_view(vec![row.clone()], Some(id));
    let queued = view.rows[0].pin_target.unwrap();
    let error = std::io::Error::other(codex_app_server_client::CloudRecoverySignInChanged);
    select.response.send(Err(error)).unwrap();
    finish_row(&mut app, tui, hosts, key).await;
    app.update_cloud_rows(tui, hosts);
    assert!(app.chat_widget.cloud_connection_pending());
    assert_eq!(app.chat_widget.composer_draft_snapshot(), draft);
    assert!(!app.chat_widget.cloud_submission_pending());
    assert!(!app.agents_overview.cloud_rows.preparing(key));
    let popup = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    insta::assert_snapshot!(popup.lines().find(|line| line.contains("sign-in")).unwrap().trim(),
        @"Cloud sign-in changed. Sign in again and reopen Codex.");
    let view = app.agents_overview_view(vec![row], Some(id));
    assert_eq!(view.rows[0].pin_target, None);
    app.toggle_agents_overview_pin(id, /*pinned*/ true, queued, async |_| true);
    assert_eq!(app.agents_overview.pending_pin_change, None);
    app.agents_overview.cloud_rows.reset();
    app.update_cloud_rows(tui, hosts);
    let no = codex_app_server_client::CloudRequestHandle::preview_login_is_current;
    app.focus_cloud(tui, hosts, &previous, no).await.unwrap();
    assert_eq!(app.thread_views.current_key(), Some(key));
    Ok(())
}

#[tokio::test]
async fn opening_a_preloaded_cloud_thread_fills_the_collapsed_viewport() -> Result<()> {
    use crate::app::owned_transcript::tests::buffer_text;
    use crate::app::owned_transcript::tests::mouse;
    use codex_app_server_protocol::SortDirection::Asc;
    use codex_app_server_protocol::ThreadItemsListCursor::Opaque;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEventKind;

    // The same typed message can be either the first prompt or a steer after voice.
    let voice = "<realtime_delegation><input>hi</input></realtime_delegation>";
    for (oldest, text) in [("prompt", "Check CI"), ("voice", voice)] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let id = ThreadId::new();
        let mut thread = overview_thread(id, /*parent_thread_id*/ None, "Cloud", Idle);
        thread.history_mode = codex_app_server_protocol::ThreadHistoryMode::Paginated;
        let (mut server, mut commands, _events) =
            overview_session_stub(BackendId::new(), crate::ThreadParamsMode::Cloud);
        app.bind_test_backend(server.backend_id());
        app.app_server_target = AppServerTarget::Cloud;
        app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Owned;
        app.local_settings.tui.collapse_turn_details = true;
        let tui = &mut crate::tui::test_support::make_test_tui()?;
        tui.set_owned_screen(/*owned*/ true)?;
        let (scroll, mut scrolled) = tokio::sync::oneshot::channel();
        let service = tokio::spawn(async move {
            let mut recent = test_turn("recent", TurnStatus::Completed, vec![]);
            recent.items_view = codex_app_server_protocol::TurnItemsView::NotLoaded;
            recent.duration_ms = Some(30_000);
            let mut initial = Some(recent);
            let (_, height) = crossterm::terminal::size().unwrap_or(/*default*/ (80, 24));
            while let Some(command) = commands.recv().await {
                let CloudOperation::Request(request) = command.operation else {
                    panic!("expected a history request");
                };
                let response = match *request {
                    ClientRequest::ThreadTurnsList { params, .. } if params.cursor.is_some() => {
                        // An automatic fill must finish without fetching more metadata.
                        assert_eq!(params.cursor.as_deref(), Some("metadata"));
                        assert_eq!(scrolled.try_recv(), Ok(()));
                        json!({"data": [{"id": "missing", "status": "completed", "items": []}]})
                    }
                    ClientRequest::ThreadTurnsList { .. } => {
                        json!({"data": [initial.take().unwrap()], "nextCursor": "metadata"})
                    }
                    ClientRequest::ThreadItemsList { params, .. } if params.turn_id.is_some() => {
                        assert_eq!(params.turn_id.as_deref(), Some("recent"));
                        assert_eq!(params.sort_direction, Some(Asc));
                        assert_eq!((params.cursor, params.limit), (None, Some(1)));
                        json!({"data": [{"turnId": "recent", "item": test_user_message(oldest, text)}]})
                    }
                    ClientRequest::ThreadItemsList { params, .. } => match params.cursor {
                        // The progress alone fills the preload's uncollapsed row budget.
                        None => json!({"data": [
                            {"turnId": "recent", "item": test_agent_message("answer", "All tests passed.")},
                            {"turnId": "recent", "item": {"type": "agentMessage", "id": "step",
                                "phase": "commentary", "text": "Checking the build.\n\n".repeat(3 * usize::from(height) + 1)}}
                        ], "nextCursor": "prompt"}),
                        Some(Opaque(cursor)) if cursor == "prompt" => json!({"data": [
                            {"turnId": "recent", "item": {"type": "agentMessage", "id": "earlier",
                                "phase": "commentary", "text": "Checking the build."}},
                            {"turnId": "recent", "item": test_user_message("prompt", "Check CI")},
                            {"turnId": "missing", "item": test_user_message("handoff", voice)}
                        ], "nextCursor": "more"}),
                        other => panic!("unexpected item cursor {other:?}"),
                    },
                    ClientRequest::PluginInstalled { .. } => json!({"marketplaces":[]}),
                    ClientRequest::ThreadList { .. }
                    | ClientRequest::ThreadBackgroundTerminalsList { .. } => json!({"data":[]}),
                    other => panic!("unexpected request: {other:?}"),
                };
                let _ = command.response.send(Ok(Ok(response)));
            }
        });
        server
            .hydrate_initial_thread_history(
                &mut thread,
                /*turn_cursor*/ None,
                /*item_cursor*/ None,
                Some(&app.config),
                Some(&app.local_settings),
                crate::app_server_session::HistoryHydrationScope::VisibleCloud,
            )
            .await?;
        let session = test_thread_session(id, app.config.cwd.to_path_buf());
        app.enqueue_primary_thread_session(session, thread.turns)
            .await?;
        drain_app_events(&mut app, tui, &mut server, &mut events).await?;
        for page in 0..2 {
            app.handle_tui_event(tui, &mut server, TuiEvent::Draw)
                .await?;
            let first = buffer_text(tui.terminal.previous_buffer());
            assert!(!first.contains("Checking the build."), "{first}");
            // Selecting the answer while the page is in flight is not a scroll.
            let answer = |l: &str| l.contains("All tests passed.");
            let row = first.lines().position(answer).unwrap();
            let click = |kind| mouse(kind, /*column*/ 4, row as u16);
            let select = oldest == "prompt" && page == 0;
            if select {
                let press = click(MouseEventKind::Down(MouseButton::Left));
                app.handle_tui_event(tui, &mut server, press).await?;
                assert!(app.transcript_view.has_pending_latest_selection());
            }
            let cursor = server.pending_older_history_cursor(id).unwrap().to_owned();
            while server.pending_older_history_cursor(id) == Some(cursor.as_str()) {
                let event = events.recv().await.unwrap();
                crate::boxed_future!(app.handle_event(tui, &mut server, event)).await?;
            }
            assert_eq!(server.pending_older_history_cursor(id), None);
            if select {
                app.handle_tui_event(tui, &mut server, TuiEvent::Draw)
                    .await?;
                assert_eq!(server.pending_older_history_cursor(id), None);
                let release = click(MouseEventKind::Up(MouseButton::Left));
                app.handle_tui_event(tui, &mut server, release).await?;
            }
        }
        app.handle_tui_event(tui, &mut server, TuiEvent::Draw)
            .await?;
        let filled = buffer_text(tui.terminal.previous_buffer());
        for text in ["Check CI", "▸ Worked for 30s"] {
            assert_eq!(filled.contains(text), oldest == "prompt", "{filled}");
        }
        assert!(!filled.contains("Checking the build."));
        assert!(app.transcript_view.is_following());
        assert_eq!(server.pending_older_history_cursor(id), None);
        scroll.send(()).unwrap();
        let page_up = TuiEvent::Key(KeyCode::PageUp.into());
        app.handle_tui_event(tui, &mut server, page_up).await?;
        drain_app_events(&mut app, tui, &mut server, &mut events).await?;
        assert_eq!(server.older_item_cursor(id), Some("more"));
        {
            let store = app.ensure_thread_channel(id).store.lock().await;
            assert_eq!(store.turns[0].items[0].id(), "handoff");
            assert_eq!(store.turns[1].items[0].id(), "prompt");
        }
        tui.set_owned_screen(/*owned*/ false)?;
        drop((app, server));
        service.await?;
    }
    Ok(())
}
