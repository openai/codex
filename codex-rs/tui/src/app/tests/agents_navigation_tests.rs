use super::view_routing_tests::live_app;
use super::*;
use pretty_assertions::assert_eq;

pub(super) async fn start_agent_thread_pair(
    app: &mut App,
    server: &mut AppServerSession,
) -> Result<(ThreadId, ThreadId)> {
    app.bind_test_backend(server.backend_id());
    let main = start_primary(app, server).await?.thread_id;
    let other = server.start_thread(&app.config).await?;
    let agent = other.session.thread_id;
    let store = &app.ensure_thread_channel(agent).store;
    store.lock().await.set_session(other.session, other.turns);
    Ok((main, agent))
}

#[tokio::test]
async fn passive_parent_receives_late_branch_headline_and_copy_feedback_once() -> Result<()> {
    use crate::bottom_pane::StatusLineItem;
    use crate::chatwidget::KeyEventAction::CopyLastResponse;
    use crate::workspace_messages::WorkspaceHeadlineFetchResult::Available;

    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    enable_side_retention(&mut app)?;
    tui.set_owned_screen(/*owned*/ true)?;
    let (parent, child) = start_agent_thread_pair(&mut app, &mut server).await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    app.threads
        .side_threads
        .insert(child, SideThreadState::new(parent));

    set_chatgpt_auth(&mut app.chat_widget);
    app.chat_widget.setup_status_line(
        vec![StatusLineItem::GitBranch, StatusLineItem::WorkspaceHeadline],
        /*use_theme_colors*/ false,
    );
    // Hold the parent's real request until the child has taken focus.
    let sender = app.chat_widget.event_sender().clone();
    let Some(AppEvent::RefreshStatusLineWorkspaceHeadline { request_id }) =
        app.route_thread_view_event(&tui, &server, events.try_recv()?)
    else {
        panic!("expected a workspace headline request");
    };
    let cwd = app.chat_widget.session_cwd().to_path_buf();
    app.handle_widget_key_action(&mut tui, CopyLastResponse("from parent".into()));
    app.select_agent_thread(&mut tui, &mut server, child)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;

    let (branch, headline) = ("late-parent-ref", "parent-news");
    sender.send(AppEvent::StatusLineBranchUpdated {
        cwd,
        branch: Some(branch.into()),
    });
    sender.send(AppEvent::StatusLineWorkspaceHeadlineUpdated {
        request_id,
        result: Ok(Available(Some(headline.into()))),
    });
    // The worker retains its last completion. Poll twice to catch duplicate feedback.
    for _ in 0..2 {
        app.finish_clipboard(&mut tui, &TuiEvent::Draw);
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    }
    let size = Size::new(/*width*/ 144, /*height*/ 30);
    let frame = side_frame(&mut app, &mut tui, size)?;
    let panes = app.conversation_frame.side_pane().unwrap();
    assert_eq!(panes.passive_thread, parent);
    let buffer = tui.terminal.previous_buffer();
    let passive = panes
        .passive
        .positions()
        .map(|pos| buffer[pos].symbol())
        .collect::<String>();
    for marker in [branch, headline, "Copied last message to clipboard"] {
        assert!(passive.contains(marker), "{marker}: {frame}");
        assert_eq!(frame.matches(marker).count(), 1, "{frame}");
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn selecting_loaded_threads_keeps_local_history_and_the_edit_position() -> Result<()> {
    use futures::FutureExt;

    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let (main, agent) = start_agent_thread_pair(&mut app, &mut server).await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;

    let note = plain_line_cell("Main thread note");
    app.transcript_cells.push(note.clone());
    app.chat_widget.insert_str("Review it.");
    app.chat_widget.handle_key_event(KeyCode::Left.into());
    app.select_agent_thread(&mut tui, &mut server, agent)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(app.current_displayed_thread_id(), Some(agent));
    assert!(app.chat_widget.composer_is_empty());
    app.chat_widget
        .add_plain_history_lines(vec![Line::from("Agent thread note")]);

    // The agent's insertion is still in the app queue when focus returns to main.
    let select = boxed_future!(app.select_agent_thread(&mut tui, &mut server, main));
    let ready = tokio::task::unconstrained(select).now_or_never();
    ready.expect("a loaded view should be selectable in one poll")?;
    assert_eq!(app.current_displayed_thread_id(), Some(main));
    let cells = &app.transcript_cells;
    assert!(cells.iter().any(|cell| Arc::ptr_eq(cell, &note)));
    app.chat_widget.insert_str(" again");
    let draft = app.chat_widget.composer_text_with_pending();
    assert_eq!(draft, "Review it again.");
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;

    let notes = |app: &mut App| {
        app.render_transcript_lines_for_reflow(/*width*/ 80)
            .lines
            .iter()
            .map(rendered_line_text)
            .filter(|line| line.ends_with("thread note"))
            .collect::<Vec<_>>()
    };
    assert_eq!(notes(&mut app), ["Main thread note"]);
    let select = boxed_future!(app.select_agent_thread(&mut tui, &mut server, agent));
    let ready = tokio::task::unconstrained(select).now_or_never();
    ready.expect("the agent view should remain loaded")?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(notes(&mut app), ["Agent thread note"]);
    // A queued external-editor launch must not leave a retained editor stuck active.
    let widget = &mut app.chat_widget;
    widget.set_external_editor_state(ExternalEditorState::Active);
    widget.event_sender().send(AppEvent::LaunchExternalEditor);
    app.select_agent_thread(&mut tui, &mut server, main).await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert!(app.thread_views.get(app.thread_view_key(agent)).is_none());
    app.select_agent_thread(&mut tui, &mut server, agent)
        .await?;
    assert_eq!(app.current_displayed_thread_id(), Some(agent));
    let state = app.chat_widget.external_editor_state();
    assert_eq!(state, ExternalEditorState::Closed);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn selecting_a_thread_after_lost_events_refreshes_it_and_keeps_the_draft() -> Result<()> {
    use codex_app_server_client::AppServerEvent;

    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let (main, agent) = start_agent_thread_pair(&mut app, &mut server).await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    app.chat_widget.insert_str("Unsent question");
    app.select_agent_thread(&mut tui, &mut server, agent)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert!(app.can_select_resident_view(main));
    let layers = app.config.config_layer_stack.clone();
    let changes = toml::toml! { developer_instructions = "Updated managed instructions" };
    app.config.config_layer_stack = layers.clone().with_session_config(changes.into())?;
    assert!(!app.can_select_resident_view(main));
    app.config.config_layer_stack = layers;
    assert!(app.can_select_resident_view(main));

    // Simulate losing the rename notification on the inactive thread's subscription.
    server.thread_set_name(main, "Renamed".into()).await?;
    app.handle_app_server_event(&server, AppServerEvent::Lagged { skipped: 1 })
        .await;
    app.select_agent_thread(&mut tui, &mut server, main).await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(app.chat_widget.thread_name().as_deref(), Some("Renamed"));
    let draft = app.chat_widget.composer_text_with_pending();
    assert_eq!(draft, "Unsent question");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn clearing_focus_keeps_unread_events_on_the_original_thread() -> Result<()> {
    let mut app = make_test_app().await;
    let first = ThreadId::new();
    let second = ThreadId::new();
    let owner = crate::backend_id::BackendId::new();
    app.ensure_thread_channel(first).backend_id = Some(owner);
    app.ensure_thread_channel(second);
    app.activate_thread_channel(first).await;
    app.enqueue_thread_notification(first, thread_closed_notification(first))
        .await?;

    app.clear_active_thread().await;
    assert!(app.active_thread_channel().is_none());
    assert_eq!(app.current_displayed_thread_id(), Some(first));
    assert_eq!(app.thread_views.current_key(), Some(owner.thread(first)));
    app.activate_thread_channel(second).await;
    assert!(!app.has_queued_thread_events());
    assert_eq!(app.current_displayed_thread_id(), Some(second));

    app.clear_active_thread().await;
    app.activate_thread_channel(first).await;
    let event = app.pop_active_thread_event().expect("queued event");
    let ThreadBufferedEvent::Notification(notification) = event else {
        panic!("expected the original notification");
    };
    let ServerNotification::ThreadClosed(closed) = *notification else {
        panic!("expected thread closure");
    };
    assert_eq!(closed.thread_id, first.to_string());
    Ok(())
}

#[tokio::test]
async fn agents_navigation_opens_the_command_center_on_every_target() -> Result<()> {
    let endpoint = crate::RemoteAppServerEndpoint::UnixSocket {
        socket_path: AbsolutePathBuf::relative_to_current_dir("codex.sock")?,
    };
    for target in [
        AppServerTarget::Embedded,
        AppServerTarget::Remote {
            endpoint: endpoint.clone(),
        },
        AppServerTarget::LocalDaemon {
            endpoint,
            allow_embedded_fallback: true,
        },
    ] {
        let (mut app, mut events, _op_rx) = make_test_app_with_channels().await;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let mut app_server = start_config_write_test_app_server(&app).await?;
        app.app_server_target = target;
        let init = app.chatwidget_init_for_forked_or_resumed_thread(
            &mut tui,
            app.config.clone(),
            /*initial_user_message*/ None,
        );
        app.replace_chat_widget(ChatWidget::new_with_app_event(init));
        while events.try_recv().is_ok() {}
        let composer = render_bottom_popup(&app.chat_widget, /*width*/ 96);
        let footer = composer.lines().last().expect("composer footer").trim();
        insta::allow_duplicates! {
            insta::assert_snapshot!(normalize_snapshot_paths(footer), @"← for agents · ? for shortcuts");
        }
        app.handle_tui_event(
            &mut tui,
            &mut app_server,
            TuiEvent::Key(KeyCode::Left.into()),
        )
        .await?;
        let event = events.try_recv()?;
        assert_matches!(event, AppEvent::OpenAgentsOverviewFromKey(_));
        app.handle_event(&mut tui, &mut app_server, event).await?;
        assert!(app.agents_overview_has_focus());
        app_server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn held_vim_open_key_cannot_trigger_a_remapped_stop() -> Result<()> {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut server = start_config_write_test_app_server(&app).await?;
    let config: codex_config::types::TuiKeymap =
        toml::from_str("[agents]\nstop = 'h'\n[vim_normal]\nmove_left = ['h', 'z x']")?;
    app.keymap = crate::keymap::RuntimeKeymap::from_config(&config)
        .map_err(|err| color_eyre::eyre::eyre!(err))?;
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_with_app_event(init));
    app.update_chat_keymap(config);
    app.chat_widget.toggle_vim_mode_and_notify();
    let mut route = |ch| app.route_key_chord_event(&mut tui, KeyCode::Char(ch).into());
    assert!(route('z').is_none());
    let motion = route('x').expect("completed Vim motion");
    assert!(crate::keymap::is_dispatch_token_event(motion));
    app.chat_widget.handle_key_event(motion);
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::OpenAgentsOverviewFromKey(_)))
    );
    let key = KeyCode::Char('h');
    assert_eq!(app.keymap.agents.stop, [crate::key_hint::plain(key)]);
    app.chat_widget.handle_key_event(key.into());
    let event = std::iter::from_fn(|| events.try_recv().ok())
        .find(|event| matches!(event, AppEvent::OpenAgentsOverviewFromKey(_)))
        .expect("Vim h opens agents");
    app.handle_event(&mut tui, &mut server, event).await?;
    assert!(app.agents_overview_has_focus());
    for kind in [KeyEventKind::Repeat, KeyEventKind::Press] {
        let held = KeyEvent::new_with_kind(key, KeyModifiers::NONE, kind);
        assert!(app.chat_widget.consume_view_transition_key_event(held));
    }
    for next in [KeyCode::Down, key] {
        assert!(
            !app.chat_widget
                .consume_view_transition_key_event(next.into())
        );
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn externally_archived_thread_keeps_advertised_agents_navigation() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    crate::app::test_support::use_modal_agents_overview(&mut app);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server = start_config_write_test_app_server(&app).await?;
    app.app_server_target = AppServerTarget::LocalDaemon {
        endpoint: crate::RemoteAppServerEndpoint::UnixSocket {
            socket_path: AbsolutePathBuf::relative_to_current_dir("codex.sock")?,
        },
        allow_embedded_fallback: true,
    };
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_with_app_event(init));
    app.chat_widget.remote_connection =
        crate::status::remote_connection::remote_connection_status_value(
            &app.app_server_target,
            /*server_version*/ None,
        );
    let id = ThreadId::new();
    app.bind_thread_view(Some(id));
    app.bind_task_root(id);
    app.configure_test_thread(id);
    app.ensure_thread_channel(id);
    app.handle_app_server_event(
        &app_server,
        codex_app_server_client::AppServerEvent::ServerNotification(Box::new(
            ServerNotification::ThreadArchived(ThreadArchivedNotification {
                thread_id: id.to_string(),
            }),
        )),
    )
    .await;
    while events.try_recv().is_ok() {}

    // The archived view retains its draft without accepting editing keys.
    app.chat_widget
        .restore_user_message_to_composer("ab".into());
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyCode::Char('!').into()),
    )
    .await?;
    assert_eq!(app.chat_widget.composer_text_with_pending(), "ab");
    assert!(app.chat_widget.no_modal_or_popup_active());
    for key in [
        KeyCode::End.into(),
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
    ] {
        app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Key(key))
            .await?;
    }
    assert_eq!(app.chat_widget.composer_text_with_pending(), "ab");
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 96).contains("command center"));
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Left,
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        )),
    )
    .await?;
    assert!(app.chat_widget.no_modal_or_popup_active());
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyCode::Left.into()),
    )
    .await?;
    assert!(!app.chat_widget.no_modal_or_popup_active());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "ab");
    insta::assert_snapshot!(
        "externally_archived_thread_agents",
        render_bottom_popup(&app.chat_widget, /*width*/ 96)
    );
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn provider_error_opens_command_center_with_left() -> Result<()> {
    for offline in [false, true] {
        let (mut app, _, _) = make_test_app_with_channels().await;
        app.chat_widget.insert_str("Retained draft");
        app.chat_widget.show_provider_error(
            codex_app_server_protocol::ModelProviderError::ModelProviderNotConfigured {
                model_provider: "missing".into(),
            },
            /*rejected_message_id*/ None,
        );
        app.reconnect.offline = offline;
        let mut app_server = start_config_write_test_app_server(&app).await?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.set_owned_screen(/*owned*/ true)?;
        assert!(render_bottom_popup(&app.chat_widget, /*width*/ 96).contains("← command center"));

        app.handle_tui_event(
            &mut tui,
            &mut app_server,
            TuiEvent::Key(KeyEvent::new_with_kind(
                KeyCode::Left,
                KeyModifiers::NONE,
                KeyEventKind::Repeat,
            )),
        )
        .await?;
        assert!(app.chat_widget.no_modal_or_popup_active());
        app.handle_tui_event(
            &mut tui,
            &mut app_server,
            TuiEvent::Key(KeyCode::Left.into()),
        )
        .await?;
        assert!(app.agents_overview_has_focus());
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "Retained draft"
        );
        tui.set_owned_screen(/*owned*/ false)?;
        app_server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn pending_windows_sandbox_setup_blocks_thread_replacement() -> Result<()> {
    use crate::app_event::WindowsSandboxEnableMode;

    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    app.chat_widget.windows_sandbox_local_server = true;
    while events.try_recv().is_ok() {}
    let mut app_server = start_config_write_test_app_server(&app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let current = ThreadId::new();
    let other = ThreadId::new();
    app.bind_thread_view(Some(current));
    app.bind_task_root(current);
    let preset = codex_utils_approval_presets::builtin_approval_presets()
        .into_iter()
        .find(|preset| preset.id == "auto")
        .expect("auto preset");
    app.windows_sandbox.pending_setup = Some((WindowsSandboxEnableMode::Elevated, preset, None));
    let prompt = crate::chatwidget::create_initial_user_message(
        Some("review this".to_string()),
        Vec::new(),
        Vec::new(),
    );
    app.chat_widget.initial_user_message = prompt.clone();

    app.select_agent_thread(&mut tui, &mut app_server, other)
        .await?;
    assert_eq!(app.active_thread_id(), Some(current));
    assert_eq!(app.chat_widget.initial_user_message, prompt);
    let cell = match events.try_recv() {
        Ok(AppEvent::InsertHistoryCell(cell)) => cell,
        other => panic!("expected setup navigation message, got {other:?}"),
    };
    let rendered = lines_to_single_string(&cell.display_lines(/*width*/ 100));
    insta::assert_snapshot!(rendered, @"• Finish Windows sandbox setup before switching threads.");

    app.chat_widget.initial_user_message = None;
    app.run_agents_overview_action(
        &mut tui,
        &mut app_server,
        current,
        crate::app_event::AgentsOverviewAction::Archive,
    )
    .await?;
    assert_eq!(app.active_thread_id(), Some(current));
    assert!(events.try_recv().is_err());

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn refresh_agent_picker_thread_liveness_prunes_closed_metadata_only_threads() -> Result<()> {
    let mut app = Box::pin(make_test_app()).await;
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await
    .expect("embedded app server");
    let thread_id = ThreadId::new();
    app.agents_mut().upsert(
        thread_id,
        Some("Ghost".to_string()),
        Some("worker".to_string()),
        /*is_closed*/ false,
    );

    let is_available =
        Box::pin(app.refresh_agent_picker_thread_liveness(&mut app_server, thread_id)).await;

    assert!(!is_available);
    assert_eq!(app.agents().get(&thread_id), None);
    assert!(!app.threads.thread_event_channels.contains_key(&thread_id));
    Ok(())
}

#[test]
fn thread_links_navigate_and_missing_threads_preserve_the_draft() -> Result<()> {
    // The real-server navigation scenarios need more stack in debug builds.
    std::thread::Builder::new()
        .name("thread-link-navigation".into())
        .stack_size(12 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(Box::pin(async {
                for scenario in [
                    "root",
                    "child",
                    "cloud child",
                    "grandchild",
                    "grandchild v1",
                    "archived",
                    "archived search result",
                    "archived child",
                    "archived tree",
                    "archived tree v2",
                ] {
                    let (mut app, mut events, _ops) = Box::pin(make_test_app_with_channels()).await;
                    std::fs::write(
                        app.local_settings.user_config_path.as_path(),
                        "[tui]\nresume_cwd = \"session\"\n",
                    )?;
                    app.cli_kv_overrides.push((
                        "projects".into(),
                        toml::Value::try_from(serde_json::json!({
                            test_path_buf("/").display().to_string(): {"trust_level": "trusted"},
                            app.config.cwd.display().to_string(): {"trust_level": "trusted"},
            }))?,
        ));
        let root = ThreadId::from_string(
            &app_test_support::create_fake_rollout(
                app.config.codex_home.as_path(),
                "2025-01-05T12-00-00",
                "2025-01-05T12:00:00Z",
                "Linked conversation",
                Some(app.config.model_provider_id.as_str()),
                /*git_info*/ None,
            )
            .expect("create linked rollout"),
        )?;
        let mut target = root;
        let mut intermediate = None;
        let mut rollouts = vec![app_test_support::rollout_path(
            app.config.codex_home.as_path(),
            "2025-01-05T12-00-00",
            &root.to_string(),
        )];
        let depth = match scenario {
            "child" | "cloud child" | "archived child" | "archived tree" | "archived tree v2" => 1,
            "grandchild" | "grandchild v1" => 2,
            _ => 0,
        };
        for depth in 1..=depth {
            target = ThreadId::from_string(
                &app_test_support::create_fake_parented_rollout_with_source(
                    app.config.codex_home.as_path(),
                    &format!("2025-01-05T12-00-0{depth}"),
                    "2025-01-05T12:00:01Z",
                    "Linked child",
                    Some(app.config.model_provider_id.as_str()),
                    /*git_info*/ None,
                    codex_protocol::protocol::SessionSource::SubAgent(
                        codex_protocol::protocol::SubAgentSource::ThreadSpawn {
                            parent_thread_id: target,
                            depth,
                            agent_path: None,
                            agent_nickname: Some(format!("agent-{depth}")),
                            agent_role: Some(format!("role-{depth}")),
                        },
                    ),
                    root.into(),
                    target,
                )
                .expect("create linked child rollout"),
            )?;
            if depth == 1 {
                intermediate = Some(target);
            }
            rollouts.push(app_test_support::rollout_path(
                app.config.codex_home.as_path(),
                &format!("2025-01-05T12-00-0{depth}"),
                &target.to_string(),
            ));
        }
        if scenario == "grandchild" || scenario == "archived tree v2" {
            for path in rollouts {
                let text = std::fs::read_to_string(&path)?;
                let (meta, rest) = text.split_once('\n').expect("rollout metadata");
                let mut meta: serde_json::Value = serde_json::from_str(meta)?;
                meta["payload"]["multi_agent_version"] =
                    serde_json::to_value(MultiAgentVersion::V2)?;
                std::fs::write(path, format!("{meta}\n{rest}"))?;
            }
        }
        let (mut app_server, proxy) = if scenario == "cloud child" {
            let (server, _requests, proxy) = Box::pin(
                session_lifecycle_requests::start_recording_app_server_with_history(
                    &app.config,
                    session_lifecycle_requests::HistoryCapabilities::Current,
                    /*blocked_thread_list*/ None,
                    /*failed_thread_name*/ None,
                    crate::ThreadParamsMode::Cloud,
                    LoaderOverrides::without_managed_config_for_tests(),
                ),
            ).await?;
            (server, Some(proxy))
        } else {
            (Box::pin(start_config_write_test_app_server(&app)).await?, None)
        };
        app.bind_test_backend(app_server.backend_id());
        if scenario == "cloud child" {
            app.app_server_target = AppServerTarget::Cloud;
            app.backend_registry.observe(app_server.backend_id(), root);
            app.threads.overview.threads.insert(
                root,
                Some(app_server.thread_read(root, /*include_turns*/ false).await?),
            );
        }
        if scenario.starts_with("archived") {
            app_server.thread_archive(target).await?;
            if scenario.starts_with("archived tree") {
                app_server.thread_archive(root).await?;
            }
        }
        let mut tui = crate::tui::test_support::make_test_tui()?;
        while events.try_recv().is_ok() {}

        let root_key = app_server.backend_id().thread(root);
        if matches!(scenario, "root" | "child" | "cloud child") {
            app.chat_widget.apply_external_edit("keep my draft".into());
            let _outcome = app.threads.overview.start_archive(root_key, [root].into());
            Box::pin(thread_links::open_thread_link(&mut app, &mut tui, &mut app_server, target)).await?;
            assert_eq!(
                (
                    app.root_thread_id(),
                    app.active_thread_id(),
                    app.chat_widget.composer_text_with_pending(),
                ),
                (None, None, "keep my draft".to_string()),
            );
            app.threads.overview.pending_archives.remove(&root_key);
            while events.try_recv().is_ok() {}
        }

        if scenario == "child" {
            // Restore a Tab-queued follow-up when the link passes through its parent.
            app.app_event_tx = AppEventSender::for_app(app.app_event_tx.channel());
            let action = crate::bottom_pane::QueuedInputAction::Plain;
            app.chat_widget.queue_user_message_with_options("For parent".into(), action, Vec::new());
            let input = app.chat_widget.capture_thread_input_state().unwrap();
            app.threads.input_states.insert(app_server.backend_id().thread(root), input);
        }
        let event = if scenario == "archived search result" {
            // Search sees the archive while the displayed writer snapshot still lacks its history.
            let session = test_thread_session(target, app.config.cwd.to_path_buf());
            app.enqueue_primary_thread_session(session, Vec::new()).await?;
            archived_thread::show_read_only_thread(&mut app, target, crate::chatwidget::ReadOnlyThread::ExternalWriter);
            app.backend_registry.observe(app_server.backend_id(), target);
            app.threads.overview.archived_threads.insert(target);
            AppEvent::SelectAgentsOverviewThread { thread_id: target }
        } else {
            app.open_url_in_browser(format!("codex://threads/{target}"));
            let event = events.try_recv()?;
            assert_matches!(&event, AppEvent::OpenThreadLink { thread_id } if *thread_id == target);
            event
        };
        Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
        assert_eq!(
            (app.root_thread_id(), app.active_thread_id()),
            (Some(root), Some(target))
        );
        if scenario == "child" {
            let input = app.snapshot_for_replay(root).await.unwrap().input_state.unwrap();
            assert!(input.has_unsent_input());
            assert!(!input.has_unconfirmed_messages());
        }
        if scenario.starts_with("grandchild") {
            let intermediate = intermediate.expect("grandchild has an intermediate parent");
            assert_eq!(
                app.agents().ordered_threads().iter().map(|(id, entry)| (
                    *id, entry.agent_nickname.as_deref(), entry.agent_role.as_deref()
                )).collect::<Vec<_>>(),
                vec![(root, None, None), (intermediate, Some("agent-1"), Some("role-1")), (target, Some("agent-2"), Some("role-2"))]
            );
        }
        if depth > 0 && !scenario.starts_with("archived") {
            // Follow the link again with its parent already loaded.
            Box::pin(app.select_agent_thread(&mut tui, &mut app_server, root)).await?;
            Box::pin(thread_links::open_thread_link(&mut app, &mut tui, &mut app_server, target)).await?;
            assert_eq!(
                (app.root_thread_id(), app.active_thread_id()),
                (Some(root), Some(target))
            );
        }
        if scenario == "root" {
            for exiting in [false, true] {
                app.ensure_thread_channel(root).mark_replay_only();
                app.chat_widget.show_external_writer_thread();
                app.pending_shutdown_exit_thread_id = exiting.then_some(root);
                app.enqueue_thread_notification(root, thread_closed_notification(root)).await?;
                Box::pin(app.select_agent_thread(&mut tui, &mut app_server, root)).await?;
                assert_eq!(app.threads.thread_event_channels[&root].attachment(), ThreadEventAttachment::Live);
                let mut saw_exit = false;
                while let Ok(event) = events.try_recv() {
                    if matches!(event, AppEvent::Exit(ExitMode::Immediate)) {
                        saw_exit = true;
                    } else {
                        Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
                    }
                }
                assert_eq!(saw_exit, exiting);
            }
            app.pending_shutdown_exit_thread_id = None;
        }
        if scenario == "grandchild" {
            let intermediate = intermediate.expect("grandchild has an intermediate parent");
            Box::pin(app.select_agent_thread(&mut tui, &mut app_server, intermediate)).await?;
            app.ensure_thread_channel(intermediate).mark_replay_only();

            // Following a descendant reattaches the displayed replay-only ancestor.
            Box::pin(thread_links::open_thread_link(&mut app, &mut tui, &mut app_server, target)).await?;
            Box::pin(app.select_agent_thread(&mut tui, &mut app_server, intermediate)).await?;
            assert_eq!(app.active_thread_id(), Some(intermediate));
            while app.pop_active_thread_event().is_some() {}
            let event = ThreadBufferedEvent::Notification(Box::new(
                agent_message_delta_notification(intermediate, "turn", "item", "fresh delivery"),
            ));
            let store = Arc::clone(&app.ensure_thread_channel(intermediate).store);
            app.deliver_view_event(intermediate, &store, event);
            let ThreadBufferedEvent::Notification(notification) =
                app.pop_active_thread_event().expect("queued event")
            else {
                panic!("expected an agent message notification");
            };
            let ServerNotification::AgentMessageDelta(delta) = *notification else {
                panic!("expected an agent message delta");
            };
            assert_eq!(
                (delta.thread_id, delta.turn_id, delta.item_id, delta.delta),
                (intermediate.to_string(), "turn".into(), "item".into(), "fresh delivery".into())
            );
            Box::pin(app.select_agent_thread(&mut tui, &mut app_server, target)).await?;
        }
        if scenario == "archived search result" {
            let snapshot = app.snapshot_for_replay(target).await.unwrap();
            assert!(serde_json::to_string(&snapshot.turns)?.contains("Linked conversation"));
        }
        if scenario.starts_with("archived") {
            assert!(app.chat_widget.is_archived_view());
            insta::allow_duplicates! {
                insta::assert_snapshot!(render_bottom_popup(&app.chat_widget, /*width*/ 100), @r"
                  This thread was archived                                                          u to unarchive
                  Press U to unarchive this thread and continue here.

                   u unarchive   ←/esc command center   ⌃c/q exit   ⌃t transcript
                ");
            }
            // Opening a link must not restore the conversation.
            assert!(
                Box::pin(app_server.resume_thread(
                    &app.local_settings,
                    app.config.clone(),
                    target,
                    crate::app_server_session::ResumeModelSettings::PreserveExistingThread
                ))
                .await
                .is_err()
            );
            app.chat_widget
                .restore_user_message_to_composer("archived draft".into());
            Box::pin(app.handle_key_event(&mut tui, &mut app_server, KeyCode::Char('u').into()))
                .await;
            assert!(!app.chat_widget.is_archived_view());
            if scenario == "archived search result" {
                // Both caches missed the restore. Enter must still find the live conversation.
                app.threads.overview.archived_threads.insert(target);
                archived_thread::show_read_only_thread(&mut app, target, crate::chatwidget::ReadOnlyThread::Archived);
                Box::pin(app.select_agents_overview_thread(&mut tui, &mut app_server, target)).await?;
                assert!(!app.chat_widget.is_read_only_view());
            }
            if scenario.starts_with("archived tree") {
                assert!(
                    Box::pin(app_server.resume_thread(
                        &app.local_settings,
                        app.config.clone(),
                        root,
                        crate::app_server_session::ResumeModelSettings::PreserveExistingThread
                    ))
                    .await
                    .is_err()
                );
            }
            assert_eq!(
                app.chat_widget.composer_text_with_pending(),
                "archived draft"
            );
            assert_eq!(
                (app.root_thread_id(), app.active_thread_id()),
                (Some(root), Some(target))
            );
        }
        app.chat_widget.apply_external_edit("keep my draft".into());

        for destination in [target, ThreadId::new()] {
            while events.try_recv().is_ok() {}
            app.open_url_in_browser(format!("codex://threads/{destination}"));
            let event = events.try_recv()?;
            Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
            assert_eq!(
                (
                    app.active_thread_id(),
                    app.chat_widget.composer_text_with_pending()
                ),
                (Some(target), "keep my draft".to_string()),
            );
        }
        if scenario == "grandchild" {
            let closed = ThreadBufferedEvent::Notification(Box::new(thread_closed_notification(target)));
            let _outcome = app.threads.overview.start_archive(root_key, [root].into());
            app.ensure_thread_channel(target).pending_events.push_front(closed);
            assert!(app.has_queued_thread_events());
            assert!(app.pop_active_thread_event().is_none());
            app.threads.overview.pending_archives.remove(&root_key);
            let closed = app.pop_active_thread_event().expect("return to the live root");
            Box::pin(app.handle_active_thread_event(&mut tui, &mut app_server, closed)).await?;
            assert_eq!(app.thread_views.current_key(), Some(app_server.backend_id().thread(root)));
        }
        if matches!(scenario, "child" | "cloud child" | "grandchild v1") {
            use crate::app::view_navigation::Direction;
            let root = if scenario == "grandchild v1" {
                // Visit the same child under its parent as a standalone task.
                let parent = intermediate.expect("grandchild has an intermediate parent");
                let resume = AppEvent::ResumeSessionByIdOrName(parent.to_string());
                Box::pin(app.handle_event(&mut tui, &mut app_server, resume)).await?;
                Box::pin(app.select_agent_thread(&mut tui, &mut app_server, target)).await?;
                assert_eq!(
                    (app.root_thread_id(), app.active_thread_id()),
                    (Some(parent), Some(target))
                );
                parent
            } else {
                root
            };
            let other = crate::tests::write_session_rollout(
                app.config.codex_home.as_path(),
                "2025-01-05T12-00-02",
                "2025-01-05T12:00:02Z",
                "Other task",
                &app.config.model_provider_id,
                app.config.cwd.as_path(),
            )?;
            // Archiving the intervening task makes the linked and directly resumed
            // visits to this child adjacent. Only their task roots differ.
            app.record_main_view();
            tui.pause_events();
            for event in [
                AppEvent::ResumeSessionByIdOrName(other.to_string()),
                AppEvent::ResumeSessionByIdOrName(target.to_string()),
                AppEvent::OpenAgentsOverview,
                AppEvent::RunAgentsOverviewAction {
                    thread_id: other,
                    action: crate::app_event::AgentsOverviewAction::Archive,
                },
            ] {
                Box::pin(app.handle_event(&mut tui, &mut app_server, event)).await?;
                app.record_main_view();
            }
            app.drain_archives(&mut tui, &mut app_server).await?;
            let mut backends = crate::app::backend_sessions::BackendSessions::new(app_server);
            for (direction, expected_root) in [
                (Direction::Back, target),
                (Direction::Back, root),
                (Direction::Forward, target),
            ] {
                if expected_root == root {
                    // Stay on the standalone visit while the child is being archived.
                    let child = root_key.backend_id.thread(target);
                    let _outcome = app.threads.overview.start_archive(child, [target].into());
                    Box::pin(app.navigate_views(&mut tui, &mut backends, direction)).await?;
                    assert_eq!(app.root_thread_id(), Some(target));
                    app.threads.overview.pending_archives.remove(&child);
                }
                Box::pin(app.navigate_views(&mut tui, &mut backends, direction)).await?;
                app.record_main_view();
                assert!(!app.agents_overview_has_focus());
                assert_eq!(
                    (app.root_thread_id(), app.active_thread_id()),
                    (Some(expected_root), Some(target))
                );
                assert_eq!(app.chat_widget.composer_text_with_pending(), "keep my draft");
            }
            backends.shutdown().await?;
        } else {
            app_server.shutdown().await?;
        }
        if let Some(proxy) = proxy {
            proxy.await??;
        }
    }
    Ok(())
            }))
        })?
        .join()
        .expect("thread-link navigation test panicked")
}

#[tokio::test]
async fn collab_history_resolves_replayed_and_live_names_in_background() -> Result<()> {
    let (mut app, mut rx, _ops) = Box::pin(make_test_app_with_channels()).await;
    let root = ThreadId::new();
    let receiver_thread_id = ThreadId::from_string(
        &app_test_support::create_fake_parented_rollout_with_source(
            app.config.codex_home.as_path(),
            "2026-01-01T00-00-01",
            "2026-01-01T00:00:01Z",
            "Child",
            Some(&app.config.model_provider_id),
            /*git_info*/ None,
            RolloutSessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: root,
                depth: 1,
                agent_path: None,
                agent_nickname: Some("Kepler".into()),
                agent_role: Some("explorer".into()),
            }),
            root.into(),
            root,
        )
        .expect("create child rollout"),
    )?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.bind_test_backend(server.backend_id());
    app.bind_task_root(root);

    let call = |id: &str, tool, status| ThreadItemPayload::CollabAgentToolCall {
        id: id.to_string(),
        tool,
        status,
        sender_thread_id: root.to_string(),
        receiver_thread_ids: vec![receiver_thread_id.to_string()],
        prompt: None,
        model: None,
        reasoning_effort: None,
        agents_states: HashMap::new(),
    };
    let spawn = call(
        "spawn-1",
        codex_app_server_protocol::CollabAgentTool::SpawnAgent,
        codex_app_server_protocol::CollabAgentToolCallStatus::Completed,
    );
    app.chat_widget.replay_thread_turns(
        vec![test_turn("saved-turn", TurnStatus::Completed, vec![spawn])],
        ReplayKind::ResumeInitialMessages,
    );
    let completion = loop {
        let event = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), rx.recv())
            .await?
            .expect("app event channel");
        if matches!(event, AppEvent::AgentPickerThreadsLoaded { .. }) {
            break event;
        }
        Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
    };
    let (widget, _, _, _) = boxed_future!(make_chatwidget_manual_with_sender()).await;
    let mut parked = crate::app::thread_views::ThreadView::new(widget);
    parked.transcript_cells = app.transcript_cells.clone();
    let parked_key = app.thread_view_key(ThreadId::new());
    app.thread_views.insert(parked_key, parked);
    // The wait is queued before the name arrives, but inserted after the lookup completes.
    app.handle_thread_event_now(ThreadBufferedEvent::Notification(Box::new(
        ServerNotification::ItemStarted(ItemStartedNotification::new(
            root.to_string(),
            "turn-1".to_string(),
            call(
                "wait-1",
                codex_app_server_protocol::CollabAgentTool::Wait,
                codex_app_server_protocol::CollabAgentToolCallStatus::InProgress,
            ),
            /*started_at_ms*/ 0,
        )),
    )));

    assert_eq!(
        app.agents().get(&receiver_thread_id),
        Some(&AgentPickerThreadEntry {
            agent_nickname: None,
            agent_role: None,
            agent_path: None,
            is_running: false,
            is_closed: false,
        })
    );
    app.enqueue_thread_notification(
        receiver_thread_id,
        thread_closed_notification(receiver_thread_id),
    )
    .await?;
    Box::pin(app.handle_event(&mut tui, &mut server, completion)).await?;
    assert!(app.agents().get(&receiver_thread_id).unwrap().is_closed);
    drain_app_events(&mut app, &mut tui, &mut server, &mut rx).await?;
    let text = |lines: Vec<crate::terminal_hyperlinks::HyperlinkLine>| {
        lines
            .iter()
            .map(rendered_line_text)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let transcript = text(app.render_transcript_lines_for_reflow(/*width*/ 80).lines);
    insta::assert_snapshot!(transcript, @r"
    • Spawned Kepler [explorer]

    • Waiting for Kepler [explorer]
    ");
    let parked = app
        .thread_views
        .get(parked_key)
        .expect("parked conversation");
    assert_eq!(
        text(parked.transcript_cells[0].transcript_hyperlink_lines(/*width*/ 80)),
        "• Spawned Kepler [explorer]"
    );
    assert_eq!(
        text(tui.pending_history_lines_for_test()),
        format!("• Spawned {receiver_thread_id}\n\n• Waiting for Kepler [explorer]")
    );
    server.shutdown().await?;
    Ok(())
}
