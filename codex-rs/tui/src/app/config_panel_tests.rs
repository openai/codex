//! Config-panel persistence and delayed notification-preview behavior.

use super::*;
use crate::AppServerTarget;
use crate::app::test_support::make_test_app;
use crate::app_event::AppEvent;
use crate::chatwidget::tests::make_chatwidget_manual_with_sender;
use crate::chatwidget::tests::render_bottom_popup;
use crate::config_panel::ConfigEditor;
use crate::config_panel::ConfigEditorHandoff;
use codex_protocol::config_types::TrustLevel;
use pretty_assertions::assert_eq;
use tokio::sync::mpsc::UnboundedReceiver;

fn open_effects_editor(app: &mut App) {
    let handoff = ConfigEditorHandoff::new(
        ConfigEditor::Effects,
        crate::key_hint::plain(KeyCode::Enter),
    );
    handoff.mark_activation_inactive();
    app.chat_widget.open_config_editor(
        handoff,
        crate::config_panel::ResumeCurrentAvailability::Available,
    );
}

#[tokio::test]
async fn reasoning_summary_saves_explicit_auto_for_new_chats() -> Result<()> {
    use codex_protocol::config_types::ReasoningSummary;

    let mut app = Box::pin(make_test_app()).await;
    let profile = tempfile::tempdir()?;
    let path = profile.path().join("work.config.toml");
    std::fs::write(&path, "")?;
    app.loader_overrides.user_config_path = Some(path.clone().abs());
    app.loader_overrides.user_config_profile = Some("work".parse()?);
    app.app_server_target = AppServerTarget::LocalDaemon {
        allow_embedded_fallback: true,
        endpoint: crate::RemoteAppServerEndpoint::UnixSocket {
            socket_path: profile.path().join("daemon.sock").abs(),
        },
    };
    app.config = app
        .rebuild_config_for_cwd(app.config.cwd.to_path_buf())
        .await?;
    let server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let current = app.chat_widget.config_ref().model_reasoning_summary;
    app.chat_widget.open_config_panel();
    app.update_reasoning_summary(&server, /*requested*/ None)
        .await;
    assert_eq!(
        app.chat_widget.config_panel_reasoning_summary,
        Some((server.backend_id(), None))
    );
    assert!(
        !std::fs::read_to_string(&app.local_settings.user_config_path)
            .unwrap_or_default()
            .contains("model_reasoning_summary")
    );

    app.update_reasoning_summary(&server, Some(ReasoningSummary::Auto))
        .await;
    let saved: toml::Value = toml::from_str(&std::fs::read_to_string(
        &app.local_settings.user_config_path,
    )?)?;
    assert_eq!(saved["model_reasoning_summary"].as_str(), Some("auto"));
    assert_eq!(
        app.chat_widget.config_ref().model_reasoning_summary,
        current
    );
    assert_eq!(
        app.chat_widget.config_panel_reasoning_summary,
        Some((server.backend_id(), Some(ReasoningSummary::Auto)))
    );

    std::fs::write(&path, "model_reasoning_summary = 'concise'\n")?;
    app.config = app
        .rebuild_config_for_cwd(app.config.cwd.to_path_buf())
        .await?;
    std::fs::write(
        &path,
        "default_permissions = 'server-only'\nmodel_reasoning_summary = 'detailed'\n",
    )?;
    app.update_reasoning_summary(&server, Some(ReasoningSummary::Concise))
        .await;
    assert_eq!(
        app.chat_widget.config_panel_reasoning_summary,
        Some((server.backend_id(), Some(ReasoningSummary::Detailed)))
    );
    let panel = render_bottom_popup(&app.chat_widget, /*width*/ 100);
    insta::assert_snapshot!(panel.lines().find(|line| line.contains("Saved")).unwrap().trim(),
        @"Saved · overridden by config or launch setting");
    app.update_reasoning_summary(&server, Some(ReasoningSummary::Detailed))
        .await;
    let panel = render_bottom_popup(&app.chat_widget, /*width*/ 100);
    insta::assert_snapshot!(panel.lines().find(|line| line.contains("Saved")).unwrap().trim(),
        @"Saved · new chats may use cached settings if reload fails");
    server.shutdown().await?;
    Ok(())
}

fn next_config_preference(rx: &mut UnboundedReceiver<AppEvent>) -> Result<ConfigPreference> {
    let AppEvent::SaveConfigPreference(preference) = rx.try_recv()? else {
        panic!("expected config preference save");
    };
    Ok(preference)
}

#[tokio::test]
async fn config_toggle_save_uses_host_config_and_applies_live_while_offline() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let local_cwd = root.path().join("local");
    let session_cwd = root.path().join("session");
    std::fs::create_dir_all(&home)?;
    for (cwd, auto_recap) in [(&local_cwd, false), (&session_cwd, true)] {
        std::fs::create_dir_all(cwd.join(".codex"))?;
        std::fs::write(
            cwd.join(".codex/config.toml"),
            format!("[tui]\nauto_recap = {auto_recap}\n"),
        )?;
    }
    let local_cwd = AbsolutePathBuf::from_absolute_path(std::fs::canonicalize(local_cwd)?)?;
    let session_cwd = AbsolutePathBuf::from_absolute_path(std::fs::canonicalize(session_cwd)?)?;
    ConfigEditsBuilder::new(&home)
        .set_project_trust_level(local_cwd.to_path_buf(), TrustLevel::Trusted)
        .set_project_trust_level(session_cwd.to_path_buf(), TrustLevel::Trusted)
        .apply()
        .await
        .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?;
    let loader_overrides = LoaderOverrides::without_managed_config_for_tests();
    let config = ConfigBuilder::default()
        .codex_home(home)
        .harness_overrides(ConfigOverrides {
            cwd: Some(local_cwd.to_path_buf()),
            ..Default::default()
        })
        .loader_overrides(loader_overrides.clone())
        .build()
        .await?;
    assert!(!config.tui_auto_recap);

    let mut app = Box::pin(make_test_app()).await;
    app.config = config.clone();
    app.local_settings = crate::test_support::client_settings(&config);
    app.launch_cwd = local_cwd.to_path_buf();
    app.config.cwd = session_cwd.clone();
    app.loader_overrides = loader_overrides;
    app.app_server_target = AppServerTarget::Remote {
        endpoint: crate::RemoteAppServerEndpoint::WebSocket {
            websocket_url: "ws://127.0.0.1:8765".to_string(),
            auth_token: None,
        },
    };
    app.reconnect.offline = true;

    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut session_config = config;
    session_config.cwd = session_cwd.clone();
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        session_config,
        /*initial_user_message*/ None,
    );
    app.chat_widget = ChatWidget::new_with_app_event(init);
    app.local_settings.tui.auto_recap = true;
    app.chat_widget.local_settings.tui.auto_recap = true;
    // Resolving execution settings would fail, but local preferences remain editable.
    app.cli_kv_overrides = vec![("model_provider".into(), "missing-provider".into())];

    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::SaveConfigPreference(ConfigPreference::Toggle {
            setting: ConfigToggle::AutomaticRecaps,
            enabled: false,
        }),
    ))
    .await?;

    app.chat_widget.handle_key_event(KeyCode::Char('a').into());
    assert!(app.chat_widget.is_in_paste_burst());
    Box::pin(app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::SaveConfigPreference(ConfigPreference::Toggle {
            setting: ConfigToggle::PasteDetection,
            enabled: false,
        }),
    ))
    .await?;

    assert_eq!(
        (
            app.local_settings.tui.auto_recap,
            app.chat_widget.local_settings.tui.auto_recap,
            app.chat_widget.config_panel_tui.auto_recap,
            app.local_settings.tui.disable_paste_burst,
            app.chat_widget.local_settings.tui.disable_paste_burst,
        ),
        (false, false, false, Some(true), Some(true)),
    );
    assert!(!app.chat_widget.is_in_paste_burst());
    app.chat_widget.handle_key_event(KeyCode::Char('b').into());
    assert!(!app.chat_widget.is_in_paste_burst());
    let saved: toml::Value = toml::from_str(&std::fs::read_to_string(
        &app.local_settings.user_config_path,
    )?)?;
    assert_eq!(saved["tui"]["auto_recap"].as_bool(), Some(false));
    assert_eq!(saved["tui"]["disable_paste_burst"].as_bool(), Some(true));
    assert_eq!(app.launch_cwd, local_cwd.to_path_buf());
    assert_eq!(
        (&app.config.cwd, &app.chat_widget.config_ref().cwd),
        (&session_cwd, &session_cwd),
    );

    std::fs::write(
        local_cwd.join(".codex/config.toml"),
        "show_raw_agent_reasoning = true\n",
    )?;
    let (_, show_raw_agent_reasoning) = app.load_local_settings().await?;
    assert!(!show_raw_agent_reasoning);

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn command_center_auto_close_saves_and_applies_immediately() -> Result<()> {
    let (mut app, mut events, _ops) = crate::app::tests::make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.chat_widget.open_config_panel();
    app.chat_widget.handle_key_event(KeyCode::Char('/').into());
    app.chat_widget.handle_paste("agents sidebar".into());

    for enabled in [true, false] {
        app.chat_widget.handle_key_event(KeyCode::Enter.into());
        let preference = next_config_preference(&mut events)?;
        app.save_config_preference(&mut tui, preference).await;

        let saved: toml::Value = toml::from_str(&std::fs::read_to_string(
            &app.local_settings.user_config_path,
        )?)?;
        assert_eq!(
            (
                saved["tui"]["close_command_center_on_chat_switch"].as_bool(),
                app.local_settings.tui.close_command_center_on_chat_switch,
            ),
            (Some(enabled), enabled),
        );
    }
    Ok(())
}

#[tokio::test]
async fn mouse_scroll_speed_save_updates_local_settings_and_config_file() -> Result<()> {
    let mut app = Box::pin(make_test_app()).await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.save_config_preference(&mut tui, ConfigPreference::MouseScrollSpeed(1.5))
        .await;
    app.prepare_conversation(
        ratatui::layout::Rect::new(
            /*x*/ 0, /*y*/ 0, /*width*/ 80, /*height*/ 24,
        ),
        /*conversation_inset*/ None,
        &tui.frame_requester(),
    );

    let saved: toml::Value = toml::from_str(&std::fs::read_to_string(
        &app.local_settings.user_config_path,
    )?)?;
    assert_eq!(
        (
            saved["tui"]["mouse_scroll_speed"].as_float(),
            app.local_settings.tui.mouse_scroll_speed,
            app.chat_widget.config_panel_tui.mouse_scroll_speed,
            app.transcript_view.mouse_scroll_speed,
        ),
        (Some(1.5), Some(1.5), Some(1.5), 1.5),
    );
    Ok(())
}

#[tokio::test]
async fn effects_editor_refresh_preserves_pending_toggles() -> Result<()> {
    let (mut app, mut rx, _ops) = crate::app::tests::make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.local_settings.tui.animations = false;
    app.chat_widget.local_settings.tui.animations = false;
    app.chat_widget.config_panel_tui.animations = false;
    open_effects_editor(&mut app);

    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let first_preference = next_config_preference(&mut rx)?;
    app.save_config_preference(&mut tui, first_preference).await;

    insta::assert_snapshot!(
        "effects_picker_after_animation_save",
        render_bottom_popup(&app.chat_widget, /*width*/ 80)
    );

    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let second_preference = next_config_preference(&mut rx)?;
    app.save_config_preference(&mut tui, second_preference)
        .await;
    let third_preference = next_config_preference(&mut rx)?;
    assert_eq!(
        third_preference,
        ConfigPreference::Toggle {
            setting: ConfigToggle::Animations,
            enabled: true,
        }
    );
    app.save_config_preference(&mut tui, third_preference).await;
    assert!(app.chat_widget.config_panel_tui.animations);
    Ok(())
}

#[tokio::test]
async fn effects_editor_preserves_pending_stars_while_disabled() -> Result<()> {
    let (mut app, mut rx, _ops) = crate::app::tests::make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.local_settings.tui.animations = true;
    app.local_settings.tui.effects.starfield = true;
    app.chat_widget.local_settings.tui.animations = true;
    app.chat_widget.local_settings.tui.effects.starfield = true;
    app.chat_widget.config_panel_tui.animations = true;
    app.chat_widget.config_panel_tui.effects.starfield = true;
    open_effects_editor(&mut app);

    for shortcut in ['1', '2', '2'] {
        app.chat_widget
            .handle_key_event(KeyCode::Char(shortcut).into());
    }
    let animations_off = next_config_preference(&mut rx)?;
    assert_eq!(
        animations_off,
        ConfigPreference::Toggle {
            setting: ConfigToggle::Animations,
            enabled: false,
        }
    );
    app.save_config_preference(&mut tui, animations_off).await;

    app.chat_widget.handle_key_event(KeyCode::Char('1').into());
    for _ in 0..3 {
        let preference = next_config_preference(&mut rx)?;
        app.save_config_preference(&mut tui, preference).await;
    }

    assert_eq!(
        (
            app.chat_widget.config_panel_tui.animations,
            app.chat_widget.config_panel_tui.effects.starfield,
        ),
        (true, true),
    );
    app.chat_widget.handle_key_event(KeyCode::Char('2').into());
    assert_eq!(
        next_config_preference(&mut rx)?,
        ConfigPreference::Toggle {
            setting: ConfigToggle::ComposerStars,
            enabled: false,
        }
    );
    Ok(())
}

#[tokio::test]
async fn effects_editor_reset_clears_pending_toggle_state() -> Result<()> {
    let (mut app, mut rx, _ops) = crate::app::tests::make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.local_settings.tui.animations = true;
    app.local_settings.tui.effects.starfield = true;
    app.chat_widget.local_settings.tui.animations = true;
    app.chat_widget.local_settings.tui.effects.starfield = true;
    app.chat_widget.config_panel_tui.animations = true;
    app.chat_widget.config_panel_tui.effects.starfield = true;
    open_effects_editor(&mut app);

    app.chat_widget.handle_key_event(KeyCode::Char('1').into());
    app.chat_widget.handle_key_event(KeyCode::Char('2').into());
    let _animations_off = next_config_preference(&mut rx)?;
    let stars_off = next_config_preference(&mut rx)?;

    app.chat_widget.refresh_config_panel(/*notice*/ None);
    app.save_config_preference(&mut tui, stars_off).await;

    assert!(!app.chat_widget.config_panel_tui.effects.starfield);
    app.chat_widget.handle_key_event(KeyCode::Char('2').into());
    assert_eq!(
        next_config_preference(&mut rx)?,
        ConfigPreference::Toggle {
            setting: ConfigToggle::ComposerStars,
            enabled: true,
        }
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn notification_test_delay_rejects_cancelled_and_rescheduled_timers() -> Result<()> {
    let (mut app, mut rx, _ops) = crate::app::tests::make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let notification_generation = |event| match event {
        AppEvent::SendConfigTestNotification { generation } => generation,
        _ => panic!("expected notification preview timer"),
    };
    tui.set_notification_settings(
        codex_config::types::NotificationMethod::Bel,
        codex_config::types::NotificationCondition::Unfocused,
    );
    app.chat_widget.open_config_panel();
    app.chat_widget.handle_key_event(KeyCode::Right.into());
    app.chat_widget.handle_key_event(KeyCode::Char('/').into());
    app.chat_widget.handle_paste("test notification".into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    assert!(matches!(
        rx.try_recv().expect("test notification action"),
        AppEvent::TestConfigNotification
    ));
    app.schedule_config_notification_test();
    app.schedule_config_notification_test();
    tokio::task::yield_now().await;
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(rx.try_recv().is_err());

    tokio::time::advance(std::time::Duration::from_secs(/*secs*/ 4)).await;
    assert!(rx.try_recv().is_err());
    tokio::time::advance(std::time::Duration::from_secs(/*secs*/ 1)).await;
    tokio::task::yield_now().await;
    let generation = notification_generation(rx.try_recv().expect("scheduled preview"));
    assert!(rx.try_recv().is_err());

    app.send_config_notification_test(&mut tui, generation);
    let AppEvent::InsertHistoryCell(cell) = rx.try_recv()? else {
        panic!("expected notification result in history");
    };
    assert!(
        cell.display_lines(/*width*/ 120)
            .iter()
            .any(|line| line.to_string().starts_with("• Test sent · "))
    );

    app.schedule_config_notification_test();
    let cancelled_generation = app
        .config_notification_test_pending
        .expect("pending preview");
    tokio::task::yield_now().await;
    let (replacement, _, mut replacement_events, _) = make_chatwidget_manual_with_sender().await;
    app.replace_chat_widget(replacement);
    assert!(app.config_notification_test_pending.is_none());
    app.schedule_config_notification_test();
    let rescheduled_generation = app
        .config_notification_test_pending
        .expect("rescheduled preview");
    assert_ne!(cancelled_generation, rescheduled_generation);
    tokio::task::yield_now().await;
    tokio::time::advance(std::time::Duration::from_secs(/*secs*/ 5)).await;
    tokio::task::yield_now().await;
    let mut timer_generations = Vec::new();
    for _ in 0..2 {
        timer_generations.push(notification_generation(
            rx.try_recv().expect("preview timer"),
        ));
    }
    timer_generations.sort_unstable();
    assert_eq!(
        timer_generations,
        vec![cancelled_generation, rescheduled_generation]
    );

    app.send_config_notification_test(&mut tui, cancelled_generation);
    assert_eq!(
        app.config_notification_test_pending,
        Some(rescheduled_generation)
    );
    assert!(rx.try_recv().is_err());
    assert!(replacement_events.try_recv().is_err());
    app.send_config_notification_test(&mut tui, rescheduled_generation);
    assert!(matches!(
        replacement_events.try_recv(),
        Ok(AppEvent::InsertHistoryCell(_))
    ));

    app.schedule_config_notification_test();
    app.save_config_preference(
        &mut tui,
        ConfigPreference::Toggle {
            setting: ConfigToggle::Notifications,
            enabled: false,
        },
    )
    .await;
    tokio::time::advance(std::time::Duration::from_secs(/*secs*/ 5)).await;
    tokio::task::yield_now().await;
    let generation = notification_generation(rx.try_recv().expect("cancelled preview timer"));
    app.send_config_notification_test(&mut tui, generation);
    assert!(rx.try_recv().is_err());
    Ok(())
}
