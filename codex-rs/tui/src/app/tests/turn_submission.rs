use super::*;
use crate::chatwidget::UserMessage;
use codex_app_server_protocol::CodexErrorInfo;
use codex_app_server_protocol::ErrorNotification;
use codex_app_server_protocol::ThreadGoalStatus;
use codex_protocol::models::ManagedFileSystemPermissions;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_protocol::permissions::NetworkSandboxPolicy;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn cloud_admission_keeps_tab_input_queued_until_the_admitted_turn_finishes() {
    use crate::app_command::CloudSubmissionIntent;
    use crate::app_server_session::user_message_submission::UserMessageAdmission;

    for receipt in [
        UserMessageAdmission::Started("next".into()),
        UserMessageAdmission::Steered("next".into()),
    ] {
        let (mut app, _events, mut ops) = make_test_app_with_channels().await;
        let id = ThreadId::new();
        let session = test_thread_session(id, app.config.cwd.to_path_buf());
        let chat = &mut app.chat_widget;
        chat.handle_thread_session_quiet(session);
        chat.handle_server_notification(
            turn_started_notification(id, "previous"),
            /*replay_kind*/ None,
        );
        chat.apply_external_edit("queued draft".into());
        chat.handle_key_event(KeyEvent::from(KeyCode::Tab));
        chat.apply_external_edit("enter input".into());
        chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
        let mut turns = std::iter::from_fn(|| ops.try_recv().ok())
            .filter(|op| matches!(op, Op::UserTurn { .. }));
        let op = turns.next().expect("expected Enter submission");
        let Op::UserTurn {
            client_user_message_id,
            ..
        } = &op
        else {
            unreachable!();
        };
        chat.user_message_admitted(receipt, &op, client_user_message_id);
        chat.handle_server_notification(
            turn_completed_notification(id, "previous", TurnStatus::Completed),
            /*replay_kind*/ None,
        );
        assert_eq!(chat.queued_user_message_texts(), ["queued draft"]);
        assert!(turns.next().is_none());
        chat.apply_external_edit("another draft".into());
        chat.handle_key_event(KeyEvent::from(KeyCode::Tab));
        assert_eq!(
            chat.queued_user_message_texts(),
            ["queued draft", "another draft"]
        );
        chat.handle_server_notification(
            turn_started_notification(id, "next"),
            /*replay_kind*/ None,
        );
        assert!(turns.next().is_none());
        chat.handle_server_notification(
            turn_completed_notification(id, "next", TurnStatus::Completed),
            /*replay_kind*/ None,
        );
        assert!(matches!(
            turns.next(),
            Some(Op::UserTurn { cloud_submission: CloudSubmissionIntent::StartIfIdle, items, .. })
                if matches!(items.as_slice(), [UserInput::Text { text, .. }] if text == "queued draft")
        ));
        assert_eq!(chat.queued_user_message_texts(), ["another draft"]);
        assert!(turns.next().is_none());
    }
}

#[tokio::test]
async fn worktree_creation_rejects_untrusted_source_before_allocation() -> Result<()> {
    use crate::app_event::ManagedWorktreeMode;

    let (mut app, mut events, _op_rx) = make_test_app_with_channels().await;
    app.config.active_project.trust_level =
        Some(codex_protocol::config_types::TrustLevel::Untrusted);
    let thread_id = ThreadId::new();
    app.bind_task_root(thread_id);
    app.configure_test_thread_quiet(thread_id);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    for mode in [ManagedWorktreeMode::New, ManagedWorktreeMode::Fork] {
        if mode == ManagedWorktreeMode::Fork {
            app.config.active_project.trust_level =
                Some(codex_protocol::config_types::TrustLevel::Trusted);
            crate::legacy_core::config::set_project_trust_level(
                &app.config.codex_home,
                app.config.cwd.as_path(),
                codex_protocol::config_types::TrustLevel::Untrusted,
            )
            .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?;
        }
        while events.try_recv().is_ok() {}
        app.handle_event(
            &mut tui,
            &mut app_server,
            AppEvent::StartManagedWorktree { mode, name: None },
        )
        .await?;
        drain_managed_worktree_start(&mut app, &mut app_server).await;
        let message = std::iter::from_fn(|| events.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) => {
                    Some(lines_to_single_string(&cell.display_lines(/*width*/ 100)))
                }
                _ => None,
            })
            .expect("source trust error");
        insta::allow_duplicates! {
            insta::assert_snapshot!(message, @"■ Cannot create a worktree from an explicitly untrusted source.");
        }
        assert!(!app.config.codex_home.join("worktrees").exists());
    }
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn worktree_creation_rejects_running_agent_and_terminal_before_allocation() -> Result<()> {
    let (mut app, mut events, _op_rx) = make_test_app_with_channels().await;
    let home = tempfile::tempdir()?;
    app.config.codex_home = home.path().to_path_buf().abs();
    app.config.active_project.trust_level = Some(codex_protocol::config_types::TrustLevel::Trusted);
    let primary = ThreadId::new();
    app.bind_task_root(primary);
    app.configure_test_thread_quiet(primary);
    let child = ThreadId::new();
    app.agents_mut().upsert(
        child, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
    );
    app.agents_mut().set_running(child, /*is_running*/ true);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    while events.try_recv().is_ok() {}

    let mut attempt = async |app: &mut App| -> Result<String> {
        app.handle_event(
            &mut tui,
            &mut server,
            AppEvent::StartManagedWorktree {
                mode: crate::app_event::ManagedWorktreeMode::New,
                name: None,
            },
        )
        .await?;
        drain_managed_worktree_start(app, &mut server).await;
        assert!(!app.pending_managed_worktree_creation);
        assert!(!home.path().join("worktrees").exists());
        Ok(std::iter::from_fn(|| events.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) => {
                    Some(lines_to_single_string(&cell.display_lines(/*width*/ 200)))
                }
                _ => None,
            })
            .expect("worktree creation error"))
    };
    insta::assert_snapshot!(attempt(&mut app).await?, @"■ Cannot change: another agent is running.");

    app.agents_mut().set_running(child, /*is_running*/ false);
    let terminal = codex_app_server_protocol::ThreadBackgroundTerminal {
        item_id: "call".into(),
        process_id: "42".into(),
        command: "sleep 60".into(),
        cwd: app.config.cwd.clone().into(),
        os_pid: None,
        cpu_percent: None,
        rss_kb: None,
    };
    let request = app.chat_widget.begin_background_terminal_restore();
    app.chat_widget
        .restore_background_terminals(request, vec![terminal]);
    let message = attempt(&mut app).await?;
    insta::assert_snapshot!(message.replace(&primary.to_string(), "<thread>"), @"■ A background terminal (session 42) in thread <thread> prevents changing the working directory.");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn turn_start_failure_is_shown_without_exiting() -> Result<()> {
    let (mut app, mut app_event_rx, mut op_rx) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let thread_id = ThreadId::from_string("123e4567-e89b-12d3-a456-426614174000")?;
    app_server.side_chat_fork_names.insert(thread_id, None);
    app.bind_thread_view(Some(thread_id));
    app.configure_test_thread(thread_id);
    while app_event_rx.try_recv().is_ok() {}

    app.chat_widget
        .restore_user_message_to_composer(UserMessage::from("hello"));
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let op = next_user_turn_op(&mut op_rx);
    while let Ok(event) = app_event_rx.try_recv() {
        app.handle_event(&mut tui, &mut app_server, event).await?;
        drain_managed_worktree_start(&mut app, &mut app_server).await;
    }

    let control = app
        .handle_event(&mut tui, &mut app_server, AppEvent::CodexOp(op))
        .await?;

    assert!(app_server.side_chat_fork_names.contains_key(&thread_id));
    assert!(matches!(control, AppRunControl::Continue));
    let error_cell = std::iter::from_fn(|| app_event_rx.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => Some(cell),
            _ => None,
        })
        .expect("turn/start failure should be added to history");
    let transcript = app
        .transcript_cells
        .iter()
        .map(|cell| lines_to_single_string(&cell.display_lines(/*width*/ 80)))
        .chain(std::iter::once(lines_to_single_string(
            &error_cell.display_lines(/*width*/ 80),
        )))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(transcript, @r"
    › hello

    ■ Failed to start turn: turn/start failed in TUI: turn/start failed: thread not found: 123e4567-e89b-12d3-a456-426614174000 (code -32600)
    ");

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn misalignment_policy_blocks_queued_turns_and_goal_resumption() -> Result<()> {
    let (mut app, _app_event_rx, mut op_rx) = make_test_app_with_channels().await;
    let checkout = tempfile::tempdir()?;
    app.config.cwd = AbsolutePathBuf::from_absolute_path(checkout.path())?;
    for args in [
        vec!["init", "--quiet"],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "initial",
        ],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(checkout.path())
                .status()?
                .success()
        );
    }
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let started = app_server.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    let session = started.session.clone();
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    app_server
        .thread_goal_set(
            thread_id,
            Some("Do not restart this stopped goal".to_string()),
            Some(ThreadGoalStatus::Blocked),
            /*token_budget*/ None,
        )
        .await?;
    app.chat_widget
        .restore_user_message_to_composer("queued before terminal failure".into());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let queued_turn = next_user_turn_op(&mut op_rx);
    let failed_turn = Turn {
        error: Some(AppServerTurnError {
            misalignment: None,
            message: "misalignment policy violation".to_string(),
            codex_error_info: Some(CodexErrorInfo::MisalignmentPolicyViolation),
            additional_details: None,
        }),
        ..test_turn("turn-1", TurnStatus::Failed, Vec::new())
    };
    app.enqueue_primary_thread_session(session, vec![failed_turn])
        .await?;
    let precaution = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    let AppServerRequestId::Integer(next_request_id) = app_server.next_request_id() else {
        unreachable!("embedded app-server request IDs are integers");
    };

    app.maybe_prompt_resume_paused_goal_after_resume(&mut app_server, thread_id)
        .await;
    for event in [
        AppEvent::CodexOp(queued_turn),
        AppEvent::CodexOp(crate::app_command::AppCommand::ExecApproval {
            id: "queued-approval".to_string(),
            turn_id: None,
            decision: codex_app_server_protocol::CommandExecutionApprovalDecision::Accept,
        }),
        AppEvent::SetThreadGoalStatus {
            thread_id,
            status: ThreadGoalStatus::Active,
        },
        AppEvent::SetThreadGoalDraft {
            thread_id,
            draft: crate::goal_files::GoalDraft {
                objective: "Do not replace this stopped goal".to_string(),
                ..Default::default()
            },
            mode: crate::app_event::ThreadGoalSetMode::ReplaceExisting,
        },
        AppEvent::StartSide {
            parent_thread_id: thread_id,
            user_message: Some("Do not fork this stopped thread".into()),
            mode: crate::app_event::SideStartMode::Reuse,
        },
        AppEvent::ForkCurrentSession { name: None },
        AppEvent::StartManagedWorktree {
            mode: crate::app_event::ManagedWorktreeMode::Fork,
            name: None,
        },
        AppEvent::OpenAgentPicker,
        AppEvent::SelectAgentThread(thread_id),
    ] {
        app.handle_event(&mut tui, &mut app_server, event).await?;
    }

    assert!(!app.config.codex_home.join("worktrees").exists());
    assert_eq!(
        app_server.next_request_id(),
        AppServerRequestId::Integer(next_request_id + 1)
    );
    assert_eq!(
        render_bottom_popup(&app.chat_widget, /*width*/ 80),
        precaution
    );
    assert_eq!(
        app_server
            .thread_goal_get(thread_id)
            .await?
            .goal
            .unwrap()
            .status,
        ThreadGoalStatus::Blocked
    );

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn misalignment_policy_in_parent_stops_active_side_conversation() -> Result<()> {
    let (mut app, _app_event_rx, mut op_rx) = make_test_app_with_channels().await;
    let parent_thread_id = ThreadId::new();
    let side_thread_id = ThreadId::new();
    app.bind_task_root(parent_thread_id);
    app.bind_thread_view(Some(side_thread_id));
    app.threads
        .side_threads
        .insert(side_thread_id, SideThreadState::new(parent_thread_id));
    app.configure_test_thread(side_thread_id);
    app.chat_widget
        .restore_user_message_to_composer("pending side turn".into());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    while op_rx.try_recv().is_ok() {}

    app.enqueue_thread_notification(
        parent_thread_id,
        ServerNotification::Error(ErrorNotification {
            error: AppServerTurnError {
                misalignment: None,
                message: "misalignment policy violation".to_string(),
                codex_error_info: Some(CodexErrorInfo::MisalignmentPolicyViolation),
                additional_details: None,
            },
            will_retry: false,
            thread_id: parent_thread_id.to_string(),
            turn_id: "parent-turn".to_string(),
        }),
    )
    .await?;

    assert!(app.chat_widget.has_misalignment_policy_violation());
    assert!(
        render_bottom_popup(&app.chat_widget, /*width*/ 80)
            .contains("Chat stopped as a precaution")
    );
    assert_matches!(op_rx.try_recv(), Ok(Op::Interrupt));

    Ok(())
}

#[tokio::test]
async fn launch_permissions_preserve_server_owned_constrained_profile() -> Result<()> {
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    app.harness_overrides.sandbox_mode =
        Some(codex_protocol::config_types::SandboxMode::DangerFullAccess);
    app.config
        .permissions
        .set_permission_profile(PermissionProfile::Disabled)?;
    app.remember_launch_permissions();
    let mut profile = PermissionProfile::workspace_write();
    let PermissionProfile::Managed {
        file_system: ManagedFileSystemPermissions::Restricted { entries, .. },
        ..
    } = &mut profile
    else {
        unreachable!("workspace-write uses managed permissions");
    };
    entries.push(FileSystemSandboxEntry {
        path: FileSystemPath::GlobPattern {
            pattern: "**/*.secret".into(),
        },
        access: FileSystemAccessMode::Deny,
        missing_path_behavior: None,
    });
    app.config.permissions.set_permission_profile(profile)?;
    app.harness_overrides.sandbox_mode =
        Some(codex_protocol::config_types::SandboxMode::WorkspaceWrite);
    app.remember_launch_permissions();
    assert_eq!(app.runtime_permission_profile_override, None);
    let mut server = start_config_write_test_app_server(&app).await?;
    let mut session = server.start_thread(&app.config).await?.session;
    let thread_id = session.thread_id;
    let cwd = session.cwd.clone();
    server
        .thread_settings_update(codex_app_server_protocol::ThreadSettingsUpdateParams {
            thread_id: thread_id.to_string(),
            permissions: Some(":read-only".into()),
            ..Default::default()
        })
        .await?;
    let update = next_thread_settings_updated(&mut server, thread_id).await;
    crate::app::thread_settings::apply_thread_settings_to_session(
        &mut session,
        &update.thread_settings,
        &cwd,
    );
    assert!(session.confirmed_permissions.unwrap().block_directory_fork);
    let selected = PermissionProfileSelection {
        profile_id: ":read-only".into(),
        approval_policy: Some(AskForApproval::OnRequest),
        approvals_reviewer: Some(ApprovalsReviewer::User),
        display_label: "Read only".into(),
    };
    let fresh = server
        .start_thread_in_directory(
            &app.local_settings,
            &app.config,
            Some(&selected),
            &[],
            /*persistent_available*/ false,
        )
        .await?;
    let confirmed = fresh.session.confirmed_permissions.unwrap();
    assert_eq!(confirmed.active, Some(ActivePermissionProfile::read_only()));
    assert!(confirmed.block_directory_fork);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn unsupported_legacy_permissions_are_shown_without_exiting() -> Result<()> {
    let (mut app, mut app_event_rx, mut op_rx) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let thread_id = ThreadId::new();
    app.bind_thread_view(Some(thread_id));
    app.configure_test_thread(thread_id);

    let extra_root = codex_utils_absolute_path::AbsolutePathBuf::resolve_path_against_base(
        "extra",
        app.config.cwd.as_path(),
    );
    let permission_profile = PermissionProfile::Managed {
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
                    path: FileSystemPath::Path {
                        path: extra_root.into(),
                    },
                    access: FileSystemAccessMode::Write,
                    missing_path_behavior: None,
                },
            ],
            glob_scan_max_depth: None,
        },
    };
    app.config
        .permissions
        .set_permission_profile(permission_profile.clone())?;
    app.chat_widget.set_permission_profile_with_active_profile(
        permission_profile,
        /*active_permission_profile*/ None,
    )?;
    app.runtime_permission_profile_override =
        Some(RuntimePermissionProfileOverride::from_config(&app.config));
    while app_event_rx.try_recv().is_ok() {}

    app.chat_widget
        .restore_user_message_to_composer(UserMessage::from("hello"));
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let op = next_user_turn_op(&mut op_rx);
    app.chat_widget
        .restore_user_message_to_composer(UserMessage::from("queued follow-up"));
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.chat_widget.has_queued_follow_up_messages());
    while let Ok(event) = app_event_rx.try_recv() {
        app.handle_event(&mut tui, &mut app_server, event).await?;
    }

    let control = app
        .handle_event(&mut tui, &mut app_server, AppEvent::CodexOp(op))
        .await?;

    assert!(matches!(control, AppRunControl::Continue));
    assert!(app.chat_widget.has_queued_follow_up_messages());
    let error_cell = std::iter::from_fn(|| app_event_rx.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => Some(cell),
            _ => None,
        })
        .expect("unsupported permissions should be added to history");
    insta::assert_snapshot!(
        lines_to_single_string(&error_cell.display_lines(/*width*/ 200)),
        @"■ Failed to start turn: the selected permission profile cannot be safely represented by the legacy app-server sandbox policy; select a named or legacy-compatible permission profile"
    );

    app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::SettingsSelectionSettled,
    )
    .await?;
    assert!(app.chat_widget.has_queued_follow_up_messages());

    app.config
        .permissions
        .set_permission_profile(PermissionProfile::read_only())?;
    app.chat_widget.set_permission_profile_with_active_profile(
        PermissionProfile::read_only(),
        /*active_permission_profile*/ None,
    )?;
    app.runtime_permission_profile_override =
        Some(RuntimePermissionProfileOverride::from_config(&app.config));
    app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::SettingsSelectionSettled,
    )
    .await?;
    assert!(!app.chat_widget.has_queued_follow_up_messages());

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn interrupt_after_steer_commit_follows_the_displayed_preview() -> Result<()> {
    for owned in [false, true] {
        for (show_preview, redraw, prepare_image) in [
            (true, false, false),
            (true, false, true),
            (true, true, false),
            (false, false, false),
        ] {
            let (mut app, mut events, mut ops) = make_test_app_with_channels().await;
            let id = ThreadId::new();
            let session = test_thread_session(id, app.config.cwd.to_path_buf());
            app.configure_test_session_quiet(session);
            app.chat_widget.handle_server_notification(
                turn_started_notification(id, "turn"),
                /*replay_kind*/ None,
            );
            let mut server =
                Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
            let mut tui = crate::tui::test_support::make_test_tui()?;
            tui.set_owned_screen(owned)?;
            let size = ratatui::layout::Size::new(/*width*/ 80, /*height*/ 24);
            tui.terminal.resize(size)?;

            app.chat_widget.apply_external_edit("Focus on setup".into());
            app.chat_widget.handle_key_event(KeyCode::Enter.into());
            let (client_id, content) = std::iter::from_fn(|| ops.try_recv().ok())
                .find_map(|op| match op {
                    Op::UserTurn {
                        client_user_message_id,
                        items,
                        ..
                    } => Some((client_user_message_id, items)),
                    _ => None,
                })
                .expect("submitted steer");
            if prepare_image {
                app.chat_widget.snapshot_local_images = true;
                let path = app.config.codex_home.join("image.png");
                image::RgbImage::new(/*width*/ 2, /*height*/ 2).save(&path)?;
                app.chat_widget
                    .attach_images([path.into()], ClipboardPasteContext::Composer);
                app.chat_widget.handle_key_event(KeyCode::Enter.into());
            }
            if show_preview {
                app.render_chat_widget_frame(&mut tui, size)?;
            }
            app.chat_widget.handle_server_notification(
                ServerNotification::ItemCompleted(
                    codex_app_server_protocol::ItemCompletedNotification::new(
                        id.to_string(),
                        "turn".into(),
                        ThreadItemPayload::UserMessage {
                            id: "user".into(),
                            client_id: Some(client_id),
                            content,
                        },
                        /*started_at_ms*/ None,
                        /*completed_at_ms*/ 0,
                    ),
                ),
                /*replay_kind*/ None,
            );
            if redraw {
                app.render_chat_widget_frame(&mut tui, size)?;
            }
            let esc = KeyEvent::from(KeyCode::Esc);
            let mut interrupted = || {
                std::iter::from_fn(|| events.try_recv().ok())
                    .chain(std::iter::from_fn(|| ops.try_recv().ok()).map(AppEvent::CodexOp))
                    .any(|event| matches!(event, AppEvent::CodexOp(Op::Interrupt)))
            };
            app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(esc))
                .await?;
            if show_preview && !redraw {
                let repeat = KeyEvent {
                    kind: crossterm::event::KeyEventKind::Repeat,
                    ..esc
                };
                app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(repeat))
                    .await?;
                assert!(!interrupted());
                assert!(app.chat_widget.queued_user_message_texts().is_empty());
                if !owned {
                    let pane = crate::chatwidget::tests::helpers::render_bottom_popup(
                        &app.chat_widget,
                        /*width*/ 80,
                    );
                    insta::allow_duplicates! {
                        insta::assert_snapshot!(pane.lines().last().unwrap().trim(), @"Message received. Ignored one interrupt.");
                    }
                }
                app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(esc))
                    .await?;
            }
            assert!(interrupted());
            if prepare_image {
                assert_eq!(app.chat_widget.queued_user_message_texts(), ["[Image #1]"]);
            }
            server.shutdown().await?;
            tui.set_owned_screen(/*owned*/ false)?;
        }
    }
    Ok(())
}
