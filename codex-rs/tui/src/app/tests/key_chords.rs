use super::App;
use super::AppEvent;
use super::AppServerSession;
use super::Result;
use super::RuntimeKeymap;
use super::ThreadId;
use super::TuiEvent;
use super::make_test_app;
use super::make_test_app_with_channels;
use super::start_config_write_test_app_server;
use super::test_thread_session;
use crate::app::owned_transcript::tests::buffer_text;
use crate::bottom_pane::SelectionItem;
use crate::bottom_pane::SelectionViewParams;
use crate::chatwidget::ReplayKind;
use crate::chatwidget::tests::helpers::render_bottom_popup;
use crate::chatwidget::tests::helpers::set_active_cell;
use crate::keymap::KeymapContext;
#[cfg(unix)]
use crate::pager_overlay::TranscriptHistoryState;
use crate::tui::Tui;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ToolRequestUserInputOption;
use codex_app_server_protocol::ToolRequestUserInputQuestion;
use codex_app_server_protocol::TurnStatus;
use codex_config::types::KeybindingSpec;
use codex_config::types::KeybindingsSpec;
use codex_config::types::TuiKeymap;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use crossterm::event::ModifierKeyCode;
use pretty_assertions::assert_eq;

async fn chord_app() -> Result<(Box<App>, Tui, AppServerSession)> {
    let mut app = make_test_app().await;
    let mut config = TuiKeymap::default();
    config.global.open_transcript = Some(KeybindingsSpec::One(KeybindingSpec(
        "ctrl-x ctrl-t".to_string(),
    )));
    config.chat.interrupt_turn = Some(KeybindingsSpec::One(KeybindingSpec(
        "ctrl-x ctrl-u".to_string(),
    )));
    config.list.move_down = Some(KeybindingsSpec::One(KeybindingSpec("ctrl-x j".to_string())));
    config.list.accept = Some(KeybindingsSpec::One(KeybindingSpec(
        "ctrl-x enter".to_string(),
    )));
    apply_keymap(&mut app, config)?;

    let app_server = start_config_write_test_app_server(&app).await?;
    let tui = crate::tui::test_support::make_test_tui()?;
    Ok((app, tui, app_server))
}

fn apply_keymap(app: &mut App, config: TuiKeymap) -> Result<()> {
    let runtime =
        RuntimeKeymap::from_config(&config).map_err(|error| color_eyre::eyre::eyre!(error))?;
    app.chat_widget.apply_keymap_update(config, &runtime);
    app.keymap = runtime;
    Ok(())
}

pub(super) async fn press(
    app: &mut App,
    tui: &mut Tui,
    app_server: &mut AppServerSession,
    key: KeyEvent,
) -> Result<()> {
    app.handle_tui_event(tui, app_server, TuiEvent::Key(key))
        .await?;
    Ok(())
}

const fn plain(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
}

fn show_passive_sidebar(app: &mut App) {
    use crate::app::sidebar::PaneFocus;
    use crate::app::sidebar::SidebarContent;

    app.sidebar_mut()
        .show(SidebarContent::Chooser, PaneFocus::Main);
}

const fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

const RUSSIAN_CTRL_C: KeyEvent = KeyEvent {
    base_layout: Some(('c', KeyModifiers::CONTROL)),
    ..ctrl('с')
};
const RUSSIAN_CTRL_D: KeyEvent = KeyEvent {
    base_layout: Some(('d', KeyModifiers::CONTROL)),
    ..ctrl('в')
};

#[tokio::test]
async fn kitty_control_keys_fall_back_when_the_layout_binding_is_inactive() -> Result<()> {
    let (mut app, mut events, mut operations) = make_test_app_with_channels().await;
    let mut app_server = start_config_write_test_app_server(&app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    apply_keymap(
        &mut app,
        toml::from_str("[list]\nmove_down = ['ctrl-с', 'ctrl-в']")?,
    )?;
    let thread_id = ThreadId::new();
    app.chat_widget.handle_server_notification(
        super::turn_started_notification(thread_id, "turn-1"),
        /*replay_kind*/ None,
    );

    press(&mut app, &mut tui, &mut app_server, RUSSIAN_CTRL_C).await?;
    assert!(matches!(operations.try_recv()?, super::Op::Interrupt));
    app.chat_widget.handle_server_notification(
        super::turn_completed_notification(thread_id, "turn-1", TurnStatus::Interrupted),
        /*replay_kind*/ None,
    );
    // Resolve the physical key before checking whether it belongs to a held action.
    app.chat_widget.set_view_transition_key_guard(
        crate::activation_key_guard::ActivationKeyGuard::for_task_action(
            crate::key_hint::ctrl(KeyCode::Char('d')),
            std::time::Instant::now(),
        ),
    );
    press(&mut app, &mut tui, &mut app_server, RUSSIAN_CTRL_D).await?;
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::Exit(_)))
    );
    press(&mut app, &mut tui, &mut app_server, KeyCode::Right.into()).await?;
    press(&mut app, &mut tui, &mut app_server, RUSSIAN_CTRL_D).await?;
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::Exit(super::ExitMode::ShutdownFirst)))
    );
    Ok(())
}

#[tokio::test]
async fn kitty_control_keys_dispatch_active_layout_bindings_before_fixed_shortcuts() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;
    let config = toml::from_str(
        r#"
            [global]
            toggle_raw_output = "ctrl-в"
            [composer]
            history_search_previous = "ctrl-с"
        "#,
    )?;
    apply_keymap(&mut app, config)?;

    press(&mut app, &mut tui, &mut app_server, RUSSIAN_CTRL_D).await?;
    assert!(app.chat_widget.raw_output_mode());
    press(&mut app, &mut tui, &mut app_server, RUSSIAN_CTRL_C).await?;
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("reverse-i-search:"));
    Ok(())
}

#[tokio::test]
async fn kitty_physical_ctrl_c_cancels_approval_with_safe_layout_accept_binding() -> Result<()> {
    let (mut app, mut events, _operations) = make_test_app_with_channels().await;
    let mut app_server = start_config_write_test_app_server(&app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    assert!(apply_keymap(&mut app, toml::from_str("[approval]\napprove = 'ctrl-с'")?).is_err());
    apply_keymap(&mut app, toml::from_str("[approval]\napprove = 'alt-y'")?)?;
    let thread_id = ThreadId::new();
    app.configure_test_thread(thread_id);
    app.bind_thread_view(Some(thread_id));
    app.chat_widget.handle_server_request(
        super::exec_approval_request(thread_id, "turn-1", "call-1", /*approval_id*/ None),
        /*replay_kind*/ None,
    );
    assert!(app.chat_widget.has_active_modal());
    assert!(
        app.chat_widget
            .keymap_contexts()
            .contains(KeymapContext::Approval)
    );

    press(&mut app, &mut tui, &mut app_server, RUSSIAN_CTRL_C).await?;
    let decisions = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::SubmitThreadOp {
                thread_id,
                op: super::Op::ExecApproval { decision, .. },
            } => Some((thread_id, decision)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        decisions,
        vec![(
            thread_id,
            codex_app_server_protocol::CommandExecutionApprovalDecision::Cancel
        )]
    );
    assert!(!app.chat_widget.has_active_modal());
    Ok(())
}

#[tokio::test]
async fn kitty_physical_ctrl_c_cannot_confirm_full_access_through_list_binding() -> Result<()> {
    for (base_layout, modifiers, expected_policy_updates, remains_open) in [
        (
            Some(('c', KeyModifiers::CONTROL)),
            KeyModifiers::CONTROL,
            0,
            false,
        ),
        (None, KeyModifiers::CONTROL, 0, true),
        (None, KeyModifiers::ALT, 2, false),
    ] {
        let (mut app, mut events, _operations) = make_test_app_with_channels().await;
        let mut app_server = start_config_write_test_app_server(&app).await?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        assert!(apply_keymap(&mut app, toml::from_str("[list]\naccept = 'ctrl-с'")?).is_err());
        apply_keymap(&mut app, toml::from_str("[list]\naccept = 'alt-y'")?)?;
        let preset = codex_utils_approval_presets::builtin_approval_presets()
            .into_iter()
            .find(|preset| preset.id == "full-access")
            .expect("full access preset");
        app.chat_widget.open_full_access_confirmation(
            preset, /*return_to_permissions*/ false, /*profile_selection*/ None,
        );
        assert!(
            render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Enable full access?")
        );
        assert!(
            app.chat_widget
                .keymap_contexts()
                .contains(KeymapContext::List)
        );
        while events.try_recv().is_ok() {}

        press(
            &mut app,
            &mut tui,
            &mut app_server,
            KeyEvent {
                base_layout,
                modifiers,
                ..ctrl(if modifiers == KeyModifiers::ALT {
                    'y'
                } else {
                    'с'
                })
            },
        )
        .await?;

        let policy_updates = std::iter::from_fn(|| events.try_recv().ok())
            .filter(|event| {
                matches!(
                    event,
                    AppEvent::UpdateAskForApprovalPolicy(_)
                        | AppEvent::UpdateActivePermissionProfile(_)
                )
            })
            .count();
        assert_eq!(policy_updates, expected_policy_updates);
        assert_eq!(app.chat_widget.has_active_modal(), remains_open);
    }
    Ok(())
}

#[tokio::test]
async fn kitty_physical_ctrl_c_cannot_approve_guardian_denial_through_list_binding() -> Result<()> {
    use codex_app_server_protocol as protocol;

    for (base_layout, modifiers, expected_approvals, remains_open) in [
        (
            Some(('c', KeyModifiers::CONTROL)),
            KeyModifiers::CONTROL,
            0,
            false,
        ),
        (None, KeyModifiers::CONTROL, 0, true),
        (None, KeyModifiers::ALT, 1, false),
    ] {
        let (mut app, mut events, _operations) = make_test_app_with_channels().await;
        let mut app_server = start_config_write_test_app_server(&app).await?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        assert!(apply_keymap(&mut app, toml::from_str("[list]\naccept = 'ctrl-с'")?).is_err());
        apply_keymap(&mut app, toml::from_str("[list]\naccept = 'alt-y'")?)?;
        let thread_id = ThreadId::new();
        app.configure_test_thread(thread_id);
        app.bind_thread_view(Some(thread_id));
        let cwd = app.config.cwd.clone().into();
        app.chat_widget.handle_server_notification(
            protocol::ServerNotification::ItemGuardianApprovalReviewCompleted(
                protocol::ItemGuardianApprovalReviewCompletedNotification {
                    thread_id: thread_id.to_string(),
                    turn_id: "turn-denied".to_string(),
                    started_at_ms: 0,
                    completed_at_ms: 1,
                    review_id: "denied-action".to_string(),
                    target_item_id: None,
                    decision_source: protocol::AutoReviewDecisionSource::Agent,
                    review: protocol::GuardianApprovalReview {
                        status: protocol::GuardianApprovalReviewStatus::Denied,
                        risk_level: None,
                        user_authorization: None,
                        rationale: Some("Requires explicit consent".to_string()),
                    },
                    action: protocol::GuardianApprovalReviewAction::Command {
                        source: protocol::GuardianCommandSource::Shell,
                        command: "echo guarded".to_string(),
                        cwd,
                    },
                },
            ),
            /*replay_kind*/ None,
        );
        app.chat_widget.open_auto_review_denials_popup();
        assert!(
            render_bottom_popup(&app.chat_widget, /*width*/ 80)
                .contains("Select a denied action to approve.")
        );
        while events.try_recv().is_ok() {}

        press(
            &mut app,
            &mut tui,
            &mut app_server,
            KeyEvent {
                base_layout,
                modifiers,
                ..ctrl(if modifiers == KeyModifiers::ALT {
                    'y'
                } else {
                    'с'
                })
            },
        )
        .await?;

        let approvals = std::iter::from_fn(|| events.try_recv().ok())
            .filter(|event| matches!(event, AppEvent::ApproveRecentAutoReviewDenial { thread_id: target, id } if *target == thread_id && id == "denied-action"))
            .count();
        assert_eq!(approvals, expected_approvals);
        assert_eq!(app.chat_widget.has_active_modal(), remains_open);
    }
    Ok(())
}

#[tokio::test]
async fn empty_thread_backend_chord_preserves_draft_until_first_submission() -> Result<()> {
    let (mut app, mut events, _operations) = make_test_app_with_channels().await;
    let session = test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf());
    app.configure_test_session(session);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.chat_widget
        .apply_external_edit("first draft".to_string());
    let host_lines = [
        ("Default", 80),
        ("asenvcfg_rust", 80),
        ("Team Rust", 80),
        ("Team Rust — shared development environment", 45),
    ]
    .map(|(environment, width)| {
        app.chat_widget
            .set_new_backend_control(Some("Cloud".into()), Some(environment.into()));
        render_bottom_popup(&app.chat_widget, width)
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("Cloud"))
            .unwrap()
            .to_owned()
    });
    insta::assert_snapshot!(host_lines.join("\n"), @"
    Cloud  ⌃x b cycle - Default  ⌃x e change
    Cloud  ⌃x b cycle - asenvcfg_rust  ⌃x e change
    Cloud  ⌃x b cycle - Team Rust  ⌃x e change
    Cloud  ⌃x b cycle - Team Rust…  ⌃x e change
    ");

    assert_eq!(app.route_key_chord_event(&mut tui, ctrl('x')), None);
    let key = app
        .route_key_chord_event(&mut tui, KeyCode::Char('e').into())
        .expect("environment chord dispatch");
    app.chat_widget.handle_key_event(key);
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::ChooseCloudEnvironment))
    );
    assert_eq!(app.chat_widget.composer_text_with_pending(), "first draft");

    // Cursor movement remains available while the backend selector is visible.
    let key = app.route_key_chord_event(&mut tui, ctrl('b')).unwrap();
    app.chat_widget.handle_key_event(key);
    app.chat_widget.handle_paste("!".to_string());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "first draf!t");

    assert_eq!(app.route_key_chord_event(&mut tui, ctrl('x')), None);
    let key = app
        .route_key_chord_event(&mut tui, KeyCode::Char('b').into())
        .expect("backend chord dispatch");
    app.chat_widget.handle_key_event(key);
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::CycleNewConversationBackend))
    );
    assert_eq!(app.chat_widget.composer_text_with_pending(), "first draf!t");

    // A single-key remap takes precedence over cursor movement in the same draft.
    let config = toml::from_str("[global]\nchange_host = 'ctrl-b'")?;
    app.keymap = RuntimeKeymap::from_config(&config).unwrap();
    app.update_chat_keymap(config);
    app.chat_widget.handle_key_event(ctrl('b'));
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::CycleNewConversationBackend))
    );

    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    assert!(
        !render_bottom_popup(&app.chat_widget, /*width*/ 80)
            .lines()
            .any(|line| line.trim_start().starts_with("Cloud"))
    );

    app.chat_widget.handle_key_event(ctrl('b'));
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::CycleNewConversationBackend))
    );
    Ok(())
}

#[tokio::test]
async fn vim_buffer_jumps_route_default_chords_in_normal_and_operator_contexts() -> Result<()> {
    for (input, command, expected) in [
        ("one\ntwo\nthree", "gg", "!one\ntwo\nthree"),
        ("one\ntwo\nthree", "dgg", "!"),
        ("ag bg", "0fg", "a!g bg"),
        ("ag bg", "0dfg", "! bg"),
        ("one two three", "02g\x1bdw", "!two three"),
        ("one two three", "02gdw", "!two three"),
    ] {
        let (mut app, mut tui, mut app_server) = chord_app().await?;
        app.chat_widget.toggle_vim_mode_and_notify();
        app.chat_widget.insert_str(input);

        for (index, key) in command.chars().enumerate() {
            press(
                &mut app,
                &mut tui,
                &mut app_server,
                if key == '\x1b' {
                    KeyCode::Esc
                } else {
                    KeyCode::Char(key)
                }
                .into(),
            )
            .await?;
            if key == 'g' && index + 1 < command.len() {
                assert!(app.key_chord_matcher.is_pending());
            }
        }

        assert!(!app.key_chord_matcher.is_pending());
        app.chat_widget.insert_str("!");
        assert_eq!(app.chat_widget.composer_text_with_pending(), expected);
    }
    Ok(())
}

#[tokio::test]
async fn vim_count_survives_only_completed_chords() -> Result<()> {
    for (command, expected) in [
        ("02gzz", "a!bcdef"),
        ("02XXzz", "a!bcdef"),
        ("02zz", "ab!cdef"),
    ] {
        let (mut app, mut tui, mut app_server) = chord_app().await?;
        let config: TuiKeymap = toml::from_str("[vim_normal]\nmove_right = 'z z'")?;
        let runtime =
            RuntimeKeymap::from_config(&config).map_err(|error| color_eyre::eyre::eyre!(error))?;
        app.chat_widget.apply_keymap_update(config, &runtime);
        app.keymap = runtime;
        app.chat_widget.toggle_vim_mode_and_notify();
        app.chat_widget.insert_str("abcdef");
        for (index, key) in command.chars().enumerate() {
            let event = match key {
                'X' => ctrl('x'), // Pressing the leader twice cancels the chord.
                _ => KeyCode::Char(key).into(),
            };
            press(&mut app, &mut tui, &mut app_server, event).await?;
            if command == "02zz" && index == 2 {
                for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
                    let event =
                        KeyEvent::new_with_kind(KeyCode::Char(key), KeyModifiers::NONE, kind);
                    assert_eq!(app.route_key_chord_event(&mut tui, event), None);
                }
            }
        }
        app.chat_widget.insert_str("!");
        assert_eq!(app.chat_widget.composer_text_with_pending(), expected);
    }
    Ok(())
}

#[tokio::test]
async fn focus_loss_cancels_count_with_pending_vim_chord() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;
    app.chat_widget.toggle_vim_mode_and_notify();
    app.chat_widget.insert_str("one two three");
    let key = |ch| TuiEvent::Key(KeyCode::Char(ch).into());
    for event in [
        key('0'),
        key('2'),
        key('g'),
        TuiEvent::FocusLost,
        key('d'),
        key('w'),
    ] {
        app.handle_tui_event(&mut tui, &mut app_server, event)
            .await?;
    }
    assert_eq!(app.chat_widget.composer_text_with_pending(), "two three");
    Ok(())
}

#[tokio::test]
async fn vim_count_clears_when_a_chord_times_out() -> Result<()> {
    for expire_on_draw in [false, true] {
        let (mut app, mut tui, mut app_server) = chord_app().await?;
        app.chat_widget.toggle_vim_mode_and_notify();
        app.chat_widget.insert_str("one two three");
        for key in "02gdw".chars() {
            if key == 'd' {
                tokio::time::pause();
                tokio::time::advance(crate::keymap::KEY_CHORD_TIMEOUT).await;
                if expire_on_draw {
                    app.expire_pending_key_chord(&tui);
                }
                tokio::time::resume();
            }
            press(
                &mut app,
                &mut tui,
                &mut app_server,
                KeyCode::Char(key).into(),
            )
            .await?;
        }
        assert_eq!(app.chat_widget.composer_text_with_pending(), "two three");
    }
    Ok(())
}

fn shortcut_panel(tui: &Tui) -> ratatui::buffer::Buffer {
    let mut panel =
        ratatui::buffer::Buffer::empty(tui.shortcut_hud_area.expect("visible chord guide"));
    for pos in panel.area.positions() {
        panel[pos] = tui.terminal.previous_buffer()[pos].clone();
    }
    panel
}

#[tokio::test]
async fn global_chord_keeps_hints_and_completes_before_deadline() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;
    // This test exercises the legacy inline HUD as well as the owned-screen HUD.
    app.config
        .features
        .disable(codex_features::Feature::TuiWorkspace)?;

    let config = toml::from_str(
        r#"
        [global]
        open_transcript = "f12 ctrl-t"
        open_external_editor = "f12 e"
        copy = "f12 c"
        open_agents = "f12 a"
        toggle_vim_mode = "f12 v"
        toggle_fast_mode = "f12 f"
        clear_terminal = "f12 k"
    "#,
    )?;
    app.keymap = RuntimeKeymap::from_config(&config).expect("valid custom prefix");
    app.update_chat_keymap(config);
    tui.set_owned_screen(/*owned*/ true)?;
    tokio::time::pause();
    press(&mut app, &mut tui, &mut app_server, KeyCode::F(12).into()).await?;
    assert!(app.key_chord_matcher.is_pending());
    assert!(app.overlay.is_none());
    app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Draw)
        .await?;
    assert_eq!(tui.shortcut_hud_area, None);
    tokio::time::advance(crate::keymap::CHORD_REVEAL_DELAY).await;
    app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Draw)
        .await?;
    let panel = shortcut_panel(&tui);
    insta::assert_snapshot!("pending_custom_chord", buffer_text(&panel));
    let narrow_size = ratatui::layout::Size::new(/*width*/ 36, /*height*/ 9);
    app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Resize(narrow_size))
        .await?;
    let narrow = buffer_text(tui.terminal.previous_buffer());
    assert!(
        narrow.contains("… more shortcuts") && narrow.contains("Esc cancel"),
        "{narrow}"
    );
    tui.set_owned_screen(/*owned*/ false)?;
    let inline_size = ratatui::layout::Size::new(/*width*/ 36, /*height*/ 5);
    app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Resize(inline_size))
        .await?;
    assert_eq!(tui.shortcut_hud_area, Some(tui.terminal.viewport_area));
    insta::assert_snapshot!(
        "pending_custom_chord_inline",
        buffer_text(tui.terminal.previous_buffer())
    );
    tokio::time::advance(std::time::Duration::from_millis(/*millis*/ 650)).await;
    app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Draw)
        .await?;
    assert!(!app.key_chord_matcher.is_pending());
    assert_eq!(tui.shortcut_hud_area, None);

    press(&mut app, &mut tui, &mut app_server, KeyCode::F(12).into()).await?;
    press(&mut app, &mut tui, &mut app_server, ctrl('t')).await?;
    assert!(!app.key_chord_matcher.is_pending());
    assert!(app.overlay.is_some());
    Ok(())
}

#[tokio::test]
async fn command_center_focus_releases_held_shortcut_modifiers() -> Result<()> {
    let (mut app, mut tui, mut server) = chord_app().await?;
    for key in [KeyCode::Char('?'), KeyCode::Tab] {
        press(&mut app, &mut tui, &mut server, key.into()).await?;
    }
    let keyboard = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    let shift = KeyEvent::new(
        KeyCode::Modifier(ModifierKeyCode::LeftShift),
        KeyModifiers::SHIFT,
    );
    press(&mut app, &mut tui, &mut server, shift).await?;
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Modifiers: Shift"));

    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.agents_overview.workspace.replace_view(view);
    app.agents_overview.workspace.focus_center();
    assert!(!app.shortcut_guide_owns_input(&tui));
    // A queued press must not reactivate the hidden keyboard.
    press(&mut app, &mut tui, &mut server, shift).await?;
    app.focus_workspace_composer(&mut tui);
    assert!(app.shortcut_guide_owns_input(&tui));
    assert_eq!(
        render_bottom_popup(&app.chat_widget, /*width*/ 80),
        keyboard
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn queued_modifier_report_preserves_shortcut_guide_chord() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;
    let config = toml::from_str("[global]\nopen_external_editor = 'ctrl-x ctrl-shift-e'")?;
    apply_keymap(&mut app, config)?;

    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyCode::Char('?').into(),
    )
    .await?;
    assert!(app.chat_widget.shortcut_overlay_visible());
    assert!(!app.chat_widget.shortcut_guide_is_keyboard());
    press(&mut app, &mut tui, &mut app_server, KeyCode::Tab.into()).await?;
    assert!(app.chat_widget.shortcut_guide_is_keyboard());
    press(&mut app, &mut tui, &mut app_server, ctrl('x')).await?;
    assert!(app.key_chord_matcher.is_pending());

    let shift = KeyEvent::new(
        KeyCode::Modifier(ModifierKeyCode::LeftShift),
        KeyModifiers::SHIFT,
    );
    press(&mut app, &mut tui, &mut app_server, shift).await?;
    let completion = KeyEvent::new(
        KeyCode::Char('E'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    press(&mut app, &mut tui, &mut app_server, completion).await?;
    assert_eq!(
        app.chat_widget.external_editor_state(),
        super::ExternalEditorState::Requested
    );
    Ok(())
}

#[tokio::test]
async fn completed_global_chords_toggle_output_and_request_external_editor() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;
    let config = toml::from_str(
        "[global]\ntoggle_raw_output = [\"ctrl-x r\", \"pageup\"]\nopen_external_editor = [\"ctrl-x e\"]",
    )?;
    app.keymap = RuntimeKeymap::from_config(&config).expect("valid global chords");
    app.update_chat_keymap(config);

    for key in [ctrl('x'), KeyCode::Char('r').into()] {
        press(&mut app, &mut tui, &mut app_server, key).await?;
    }
    assert!(app.chat_widget.raw_output_mode());
    tui.set_owned_screen(/*owned*/ true)?;
    press(&mut app, &mut tui, &mut app_server, KeyCode::PageUp.into()).await?;
    assert!(!app.chat_widget.raw_output_mode());
    let config = toml::from_str(
        "[composer]\nsubmit = 'pageup'\n[editor]\nmove_line_start = 'pagedown'\n[global]\nopen_external_editor = 'ctrl-x e'",
    )?;
    app.keymap = RuntimeKeymap::from_config(&config).expect("valid composer and editor bindings");
    app.update_chat_keymap(config);
    app.chat_widget.apply_external_edit("draft".to_string());
    assert!(!app.handle_owned_transcript_event(
        &mut tui,
        &mut app_server,
        &TuiEvent::Key(KeyCode::PageUp.into()),
    )?);
    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyCode::PageDown.into(),
    )
    .await?;
    app.chat_widget.insert_str("X");
    assert_eq!(app.chat_widget.composer_text_with_pending(), "Xdraft");
    tui.set_owned_screen(/*owned*/ false)?;

    for key in [ctrl('x'), KeyCode::Char('e').into()] {
        press(&mut app, &mut tui, &mut app_server, key).await?;
    }
    assert_eq!(
        app.chat_widget.external_editor_state(),
        super::ExternalEditorState::Requested
    );
    Ok(())
}

#[tokio::test]
async fn disconnected_command_popup_accepts_the_composer_submit_chord() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut server = start_config_write_test_app_server(&app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let config = toml::from_str("[composer]\nsubmit = 'ctrl-x enter'")?;
    app.keymap = RuntimeKeymap::from_config(&config).expect("valid submit chord");
    app.update_chat_keymap(config);
    app.reconnect.offline = true;
    for ch in "/warnings".chars() {
        press(&mut app, &mut tui, &mut server, KeyCode::Char(ch).into()).await?;
    }
    press(&mut app, &mut tui, &mut server, ctrl('x')).await?;
    assert!(app.key_chord_matcher.is_pending());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "/warnings");
    press(&mut app, &mut tui, &mut server, KeyCode::Enter.into()).await?;
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::OpenWarnings))
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn composer_submit_chord_works_with_slash_argument_popup() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;
    let config = toml::from_str("[composer]\nsubmit = 'ctrl-x enter'")?;
    app.keymap = RuntimeKeymap::from_config(&config).expect("valid composer submit chord");
    app.update_chat_keymap(config);
    app.chat_widget.set_raw_output_mode(/*enabled*/ true);
    app.chat_widget.apply_external_edit("/raw off".to_owned());
    assert!(!app.chat_widget.no_modal_or_popup_active());

    let before_prefix = std::time::Instant::now();
    press(&mut app, &mut tui, &mut app_server, ctrl('x')).await?;
    assert!(app.key_chord_matcher.is_pending());
    assert!(
        app.chat_widget
            .composer_draft_snapshot()
            .last_composer_activity_at
            .is_some_and(|activity| activity >= before_prefix)
    );
    assert!(app.chat_widget.raw_output_mode());
    press(&mut app, &mut tui, &mut app_server, KeyCode::Enter.into()).await?;
    assert!(!app.chat_widget.raw_output_mode());
    Ok(())
}

#[tokio::test]
async fn wrong_second_stroke_passes_through_but_escape_is_consumed() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;

    press(&mut app, &mut tui, &mut app_server, ctrl('x')).await?;
    let wrong_second = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
    assert_eq!(
        app.route_key_chord_event(&mut tui, wrong_second),
        Some(wrong_second)
    );

    press(&mut app, &mut tui, &mut app_server, ctrl('x')).await?;
    let escape = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(app.route_key_chord_event(&mut tui, escape), None);
    assert!(!app.key_chord_matcher.is_pending());
    assert!(!app.backtrack.primed);
    Ok(())
}

#[tokio::test]
async fn config_editor_chord_preserves_physical_completion_key_until_release() -> Result<()> {
    let (mut app, mut events, _op_rx) = make_test_app_with_channels().await;
    let mut config = TuiKeymap::default();
    config.list.accept = Some(KeybindingsSpec::One(KeybindingSpec(
        "enter enter".to_string(),
    )));
    let runtime =
        RuntimeKeymap::from_config(&config).map_err(|error| color_eyre::eyre::eyre!(error))?;
    app.chat_widget.apply_keymap_update(config, &runtime);
    app.keymap = runtime;
    app.reconnect.offline = true;
    let mut app_server = start_config_write_test_app_server(&app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.chat_widget.open_config_panel();
    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyCode::Char('/').into(),
    )
    .await?;
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Paste("terminal title".to_string()),
    )
    .await?;

    for _ in 0..2 {
        press(&mut app, &mut tui, &mut app_server, KeyCode::Enter.into()).await?;
    }
    let handoff = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            crate::app_event::AppEvent::OpenConfigEditor(handoff) => Some(handoff),
            _ => None,
        })
        .expect("config editor handoff");
    assert_eq!(
        handoff.activation_key,
        crate::key_hint::plain(KeyCode::Enter)
    );
    assert!(handoff.active_at().is_some());

    app.chat_widget.open_config_editor(
        handoff,
        crate::config_panel::ResumeCurrentAvailability::Available,
    );
    assert!(
        render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Configure Terminal Title")
    );
    let repeat = KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat);
    app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Key(repeat))
        .await?;
    let release =
        KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Release);
    app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Key(release))
        .await?;
    for _ in 0..2 {
        press(&mut app, &mut tui, &mut app_server, KeyCode::Enter.into()).await?;
    }
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, crate::app_event::AppEvent::TerminalTitleSetup { .. }))
    );
    Ok(())
}

#[tokio::test]
async fn queued_config_handoff_observes_a_consumed_chord_prefix() -> Result<()> {
    let (mut app, mut events, _op_rx) = make_test_app_with_channels().await;
    let mut config = TuiKeymap::default();
    config.list.move_down = Some(KeybindingsSpec::One(KeybindingSpec("ctrl-x j".to_string())));
    let runtime =
        RuntimeKeymap::from_config(&config).map_err(|error| color_eyre::eyre::eyre!(error))?;
    app.chat_widget.apply_keymap_update(config, &runtime);
    app.keymap = runtime;
    let mut app_server = start_config_write_test_app_server(&app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.chat_widget.open_config_panel();
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Paste("terminal title".to_string()),
    )
    .await?;

    press(&mut app, &mut tui, &mut app_server, KeyCode::Enter.into()).await?;
    let handoff = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            crate::app_event::AppEvent::OpenConfigEditor(handoff) => Some(handoff),
            _ => None,
        })
        .expect("config editor handoff");
    assert!(handoff.active_at().is_some());

    press(&mut app, &mut tui, &mut app_server, ctrl('x')).await?;
    assert_eq!(handoff.active_at(), None);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_terminal_recovers_vim_escape_before_normal_commands() -> Result<()> {
    for (key, expected) in [
        (KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT), "ab"),
        (
            KeyEvent::new(KeyCode::Char('D'), KeyModifiers::ALT | KeyModifiers::SHIFT),
            "ab",
        ),
        (KeyEvent::new(KeyCode::Char('h'), KeyModifiers::ALT), "abc"),
        (KeyEvent::new(KeyCode::Char('l'), KeyModifiers::ALT), "abc"),
    ] {
        let (mut app, mut tui, mut app_server) = chord_app().await?;
        app.chat_widget.toggle_vim_mode_and_notify();
        app.chat_widget.insert_str("abc");
        press(
            &mut app,
            &mut tui,
            &mut app_server,
            KeyCode::Char('i').into(),
        )
        .await?;

        let opener = crate::key_hint::KeyBinding::from_event(key);
        let guard = crate::activation_key_guard::ActivationKeyGuard::for_task_action(
            opener,
            std::time::Instant::now(),
        );
        app.chat_widget.set_view_transition_key_guard(guard);
        press(&mut app, &mut tui, &mut app_server, key).await?;
        assert_eq!(app.chat_widget.composer_text_with_pending(), "abc");
        let other = KeyCode::Down.into();
        assert!(!app.chat_widget.consume_view_transition_key_event(other));

        press(&mut app, &mut tui, &mut app_server, key).await?;

        assert_eq!(app.chat_widget.composer_text_with_pending(), expected);
        assert!(
            !app.chat_widget
                .should_handle_vim_insert_escape(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        );
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_terminal_preserves_default_and_configured_editor_alt_bindings() -> Result<()> {
    for (key, expected) in [
        ('b', "!abc def"),
        ('f', "abc! def"),
        ('d', "! def"),
        ('k', "!"),
    ] {
        let (mut app, mut tui, mut app_server) = chord_app().await?;
        if key == 'k' {
            let mut config = TuiKeymap::default();
            config.editor.kill_line_end =
                Some(KeybindingsSpec::One(KeybindingSpec("alt-k".to_string())));
            let runtime = RuntimeKeymap::from_config(&config)
                .map_err(|error| color_eyre::eyre::eyre!(error))?;
            app.chat_widget.apply_keymap_update(config, &runtime);
            app.keymap = runtime;
        }
        app.chat_widget.toggle_vim_mode_and_notify();
        app.chat_widget.insert_str("abc def");
        let insert = KeyCode::Char('i').into();
        press(&mut app, &mut tui, &mut app_server, insert).await?;
        press(&mut app, &mut tui, &mut app_server, ctrl('a')).await?;
        press(
            &mut app,
            &mut tui,
            &mut app_server,
            KeyEvent::new(KeyCode::Char(key), KeyModifiers::ALT),
        )
        .await?;

        assert!(
            app.chat_widget
                .should_handle_vim_insert_escape(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        );
        app.chat_widget.insert_str("!");
        assert_eq!(app.chat_widget.composer_text_with_pending(), expected);
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_terminal_preserves_active_global_alt_shortcuts() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;
    app.chat_widget.toggle_vim_mode_and_notify();
    app.chat_widget.insert_str("abc");
    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyCode::Char('i').into(),
    )
    .await?;

    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT),
    )
    .await?;

    assert!(app.chat_widget.raw_output_mode());
    assert!(
        app.chat_widget
            .should_handle_vim_insert_escape(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn owned_transcript_alt_jumps_preserve_legacy_vim_insert_and_draft() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;
    app.local_settings.tui.keymap =
        toml::from_str("[global]\nhide_all_sidebars = ['alt-< o', 'alt-> o', 'ctrl-space o']")?;
    super::enable_side_retention(&mut app)?;
    app.enhanced_keys_supported = false;
    tui.set_owned_screen(/*owned*/ true)?;
    app.transcript_cells = vec![std::sync::Arc::new(
        crate::history_cell::PlainHistoryCell::new(vec!["Earlier transcript".into()]),
    )];
    app.chat_widget.toggle_vim_mode_and_notify();
    app.chat_widget.insert_str("draft");
    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyCode::Char('i').into(),
    )
    .await?;

    let area = ratatui::layout::Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 80, /*height*/ 4,
    );
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    app.render_transcript(area, &mut buffer);

    press(&mut app, &mut tui, &mut app_server, ctrl(' ')).await?;
    assert!(app.transcript_view.has_active_interaction());
    app.end_transcript_selection();
    for modifiers in [KeyModifiers::ALT, KeyModifiers::ALT | KeyModifiers::SHIFT] {
        app.transcript_view.history = TranscriptHistoryState::Partial;
        for (character, following, history) in [
            ('<', false, TranscriptHistoryState::LoadingBeginning),
            ('>', true, TranscriptHistoryState::LoadingOlder),
        ] {
            press(
                &mut app,
                &mut tui,
                &mut app_server,
                KeyEvent::new(KeyCode::Char(character), modifiers),
            )
            .await?;
            assert_eq!(
                (
                    app.transcript_view.is_following(),
                    app.transcript_view.history,
                    app.chat_widget.composer_text_with_pending(),
                    app.chat_widget
                        .should_handle_vim_insert_escape(KeyEvent::new(
                            KeyCode::Esc,
                            KeyModifiers::NONE,
                        )),
                ),
                (following, history, "draft".to_string(), true)
            );
        }
    }
    tui.set_owned_screen(/*owned*/ false)?;
    app_server.shutdown().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_terminal_preserves_configured_composer_alt_shortcuts() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;
    let mut config = TuiKeymap::default();
    config.composer.history_search_previous =
        Some(KeybindingsSpec::One(KeybindingSpec("alt-q".to_string())));
    let runtime =
        RuntimeKeymap::from_config(&config).map_err(|error| color_eyre::eyre::eyre!(error))?;
    app.chat_widget.apply_keymap_update(config, &runtime);
    app.keymap = runtime;
    app.chat_widget.toggle_vim_mode_and_notify();
    app.chat_widget.insert_str("abc");
    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyCode::Char('i').into(),
    )
    .await?;

    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT),
    )
    .await?;

    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("reverse-i-search:"));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_fallbacks_preserve_active_chord_strokes() -> Result<()> {
    for (binding, prefix, completion) in [
        ("ctrl-в ctrl-с", RUSSIAN_CTRL_D, RUSSIAN_CTRL_C),
        (
            "alt-q r",
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT),
            KeyCode::Char('r').into(),
        ),
        (
            "ctrl-x alt-h",
            ctrl('x'),
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::ALT),
        ),
    ] {
        let (mut app, mut tui, mut app_server) = chord_app().await?;
        let mut config = TuiKeymap::default();
        config.global.toggle_raw_output =
            Some(KeybindingsSpec::One(KeybindingSpec(binding.to_string())));
        let runtime =
            RuntimeKeymap::from_config(&config).map_err(|error| color_eyre::eyre::eyre!(error))?;
        app.chat_widget.apply_keymap_update(config, &runtime);
        app.keymap = runtime;
        app.chat_widget.toggle_vim_mode_and_notify();
        app.chat_widget.insert_str("abc");
        press(
            &mut app,
            &mut tui,
            &mut app_server,
            KeyCode::Char('i').into(),
        )
        .await?;

        press(&mut app, &mut tui, &mut app_server, prefix).await?;
        assert!(app.key_chord_matcher.is_pending());
        press(&mut app, &mut tui, &mut app_server, completion).await?;

        assert!(app.chat_widget.raw_output_mode());
        assert!(!app.key_chord_matcher.is_pending());
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_terminal_preserves_image_paste_without_reading_clipboard() -> Result<()> {
    for mode in ['i', 'R'] {
        let (mut app, mut tui, mut app_server) = chord_app().await?;
        app.chat_widget.toggle_vim_mode_and_notify();
        app.chat_widget.insert_str("abc");
        press(
            &mut app,
            &mut tui,
            &mut app_server,
            KeyCode::Char(mode).into(),
        )
        .await?;
        for key in [
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Char('V'), KeyModifiers::ALT | KeyModifiers::SHIFT),
        ] {
            assert!(!app.should_recover_vim_insert_escape(&tui, key));
        }
        assert!(app.should_recover_vim_insert_escape(
            &tui,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT,)
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn legacy_terminal_preserves_agent_shortcuts_without_editor_word_bindings() -> Result<()> {
    for mode in ['i', 'R'] {
        let (mut app, mut tui, mut app_server) = chord_app().await?;
        let mut config = TuiKeymap::default();
        config.editor.move_word_left = Some(KeybindingsSpec::Many(vec![]));
        config.editor.move_word_right = Some(KeybindingsSpec::Many(vec![]));
        let runtime =
            RuntimeKeymap::from_config(&config).map_err(|error| color_eyre::eyre::eyre!(error))?;
        app.chat_widget.apply_keymap_update(config, &runtime);
        app.keymap = runtime;
        app.chat_widget.toggle_vim_mode_and_notify();
        press(
            &mut app,
            &mut tui,
            &mut app_server,
            KeyCode::Char(mode).into(),
        )
        .await?;

        for key in ['b', 'f'] {
            let event = KeyEvent::new(KeyCode::Char(key), KeyModifiers::ALT);
            assert!(!app.should_recover_vim_insert_escape(&tui, event));
        }
        app.chat_widget.insert_str("abc");
        for key in ['b', 'f'] {
            let event = KeyEvent::new(KeyCode::Char(key), KeyModifiers::ALT);
            assert!(app.should_recover_vim_insert_escape(&tui, event));
        }
    }
    Ok(())
}

#[tokio::test]
async fn vim_escape_recovery_preserves_enhanced_terminals_and_altgr() -> Result<()> {
    for (enhanced_keys_supported, modifiers) in [
        (true, KeyModifiers::ALT),
        (false, KeyModifiers::ALT | KeyModifiers::CONTROL),
    ] {
        let (mut app, mut tui, mut app_server) = chord_app().await?;
        app.enhanced_keys_supported = enhanced_keys_supported;
        app.chat_widget.toggle_vim_mode_and_notify();
        app.chat_widget.insert_str("abc");
        press(
            &mut app,
            &mut tui,
            &mut app_server,
            KeyCode::Char('i').into(),
        )
        .await?;

        press(
            &mut app,
            &mut tui,
            &mut app_server,
            KeyEvent::new(KeyCode::Char('x'), modifiers),
        )
        .await?;

        assert!(
            app.chat_widget
                .should_handle_vim_insert_escape(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        );
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn recovered_vim_escape_cancels_a_pending_key_chord_first() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;
    app.chat_widget.toggle_vim_mode_and_notify();
    app.chat_widget.insert_str("abc");
    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyCode::Char('i').into(),
    )
    .await?;
    press(&mut app, &mut tui, &mut app_server, ctrl('x')).await?;
    assert!(app.key_chord_matcher.is_pending());

    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
    )
    .await?;

    assert!(!app.key_chord_matcher.is_pending());
    press(&mut app, &mut tui, &mut app_server, KeyCode::Left.into()).await?;
    assert_eq!(app.chat_widget.composer_text_with_pending(), "abcx");
    assert!(
        app.chat_widget
            .should_handle_vim_insert_escape(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
    );
    Ok(())
}

#[tokio::test]
async fn physical_dispatch_band_events_are_dropped() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;
    let (code, modifiers) = app
        .keymap
        .app
        .open_transcript
        .last()
        .expect("configured chord appends a dispatch token")
        .parts();

    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyEvent::new(code, modifiers),
    )
    .await?;

    assert!(app.overlay.is_none());
    Ok(())
}

#[tokio::test]
async fn physical_chords_route_list_and_mixed_request_input_modals() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;
    app.chat_widget.show_selection_view(SelectionViewParams {
        view_id: Some("list"),
        items: ["First", "Second"]
            .into_iter()
            .map(|name| SelectionItem {
                name: name.to_string(),
                dismiss_on_select: true,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    });
    assert_eq!(
        app.chat_widget.selected_index_for_present_view("list"),
        Some(0)
    );

    press(&mut app, &mut tui, &mut app_server, ctrl('x')).await?;
    assert!(app.key_chord_matcher.is_pending());
    assert_eq!(
        app.chat_widget.selected_index_for_present_view("list"),
        Some(0)
    );
    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyCode::Char('j').into(),
    )
    .await?;
    assert_eq!(
        app.chat_widget.selected_index_for_present_view("list"),
        Some(1)
    );

    press(&mut app, &mut tui, &mut app_server, ctrl('x')).await?;
    press(&mut app, &mut tui, &mut app_server, KeyCode::Enter.into()).await?;
    assert_eq!(
        app.chat_widget.selected_index_for_present_view("list"),
        None
    );

    app.chat_widget
        .handle_request_user_input_now(crate::bottom_pane::UserInputRequest {
            thread_id: codex_protocol::ThreadId::new(),
            request_id: codex_app_server_protocol::RequestId::Integer(1),
            questions: vec![ToolRequestUserInputQuestion {
                id: "choice".to_string(),
                header: "Pick one".to_string(),
                question: "Choose an option.".to_string(),
                is_other: false,
                is_secret: false,
                options: Some(
                    ["First", "Second"]
                        .into_iter()
                        .map(|label| ToolRequestUserInputOption {
                            label: label.to_string(),
                            description: label.to_string(),
                        })
                        .collect(),
                ),
            }],
            is_blocking: true,
        });
    let contexts = app.chat_widget.keymap_contexts();
    assert!(contexts.contains(KeymapContext::Chat));
    assert!(contexts.contains(KeymapContext::List));
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("› 1. First"));

    press(&mut app, &mut tui, &mut app_server, ctrl('x')).await?;
    assert!(app.key_chord_matcher.is_pending());
    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyCode::Char('j').into(),
    )
    .await?;
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("› 2. Second"));

    press(&mut app, &mut tui, &mut app_server, ctrl('x')).await?;
    press(&mut app, &mut tui, &mut app_server, ctrl('u')).await?;
    assert!(app.chat_widget.can_launch_external_editor());
    Ok(())
}

#[tokio::test]
async fn dashboard_chord_hint_survives_refresh_and_clears_on_cancel() -> Result<()> {
    let mut app = make_test_app().await;
    app.agents_overview
        .view_state
        .lock()
        .unwrap()
        .server_version_notice = Some("Older server".into());
    app.keymap =
        RuntimeKeymap::from_config(&toml::from_str("[agents]\nnew_task = [\"ctrl-x n\"]")?)
            .unwrap();
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let before = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    assert_eq!(app.route_key_chord_event(&mut tui, ctrl('x')), None);
    let _ = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    tokio::time::pause();
    tokio::time::advance(crate::keymap::CHORD_REVEAL_DELAY).await;
    app.render_chat_widget_frame(
        &mut tui,
        ratatui::layout::Size::new(/*width*/ 80, /*height*/ 24),
    )?;
    assert!(buffer_text(tui.terminal.previous_buffer()).contains("New Task"));
    assert_eq!(
        app.route_key_chord_event(&mut tui, KeyCode::Esc.into()),
        None
    );
    assert_eq!(render_bottom_popup(&app.chat_widget, /*width*/ 80), before);
    Ok(())
}

#[tokio::test]
async fn command_center_chords_do_not_capture_search_text() -> Result<()> {
    let mut app = make_test_app().await;
    app.keymap = RuntimeKeymap::from_config(&toml::from_str(
        "[agents]\nnew_task = 'n n'\n[ list ]\naccept = 'ctrl-x enter'",
    )?)
    .unwrap();
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    app.chat_widget.handle_key_event(KeyCode::Char('/').into());
    for key in "new".chars() {
        let event = KeyCode::Char(key).into();
        assert_eq!(app.route_key_chord_event(&mut tui, event), Some(event));
        app.chat_widget.handle_key_event(event);
    }
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Search › new"));
    assert_eq!(app.route_key_chord_event(&mut tui, ctrl('x')), None);
    assert!(app.key_chord_matcher.is_pending());
    app.route_key_chord_event(&mut tui, KeyCode::Esc.into());
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    assert_eq!(
        app.route_key_chord_event(&mut tui, KeyCode::Char('n').into()),
        None
    );
    assert!(app.key_chord_matcher.is_pending());
    Ok(())
}

#[tokio::test]
async fn preset_menu_keys_take_precedence_over_transcript_find() -> Result<()> {
    let mut app = make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.configure_test_thread(ThreadId::new());
    app.transcript_view.begin_search();

    app.chat_widget.open_quick_dial_menu();
    assert_eq!(
        app.route_key_chord_event(&mut tui, KeyCode::Esc.into()),
        None
    );
    assert!(app.transcript_view.is_search_editing());

    app.chat_widget.open_quick_dial_menu();
    assert_eq!(
        app.route_key_chord_event(&mut tui, KeyCode::Char('n').into()),
        None
    );
    assert!(app.transcript_view.is_search_editing());
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("New preset"));
    Ok(())
}

#[tokio::test]
async fn transcript_fixed_keys_take_precedence_over_pager_chord_prefixes() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;
    app.keymap = RuntimeKeymap::from_config(&serde_json::from_value(serde_json::json!({
        "global": {
            "copy": ["ctrl-x ctrl-u"],
            "find_transcript": ["ctrl-space f"]
        },
        "pager": {
            "scroll_up": ["ctrl-space x", "ctrl-home x", "ctrl-end x"],
            "close_transcript": ["ctrl-x ctrl-u"]
        }
    }))?)
    .expect("valid pager chords");
    app.chat_widget.insert_str("draft");
    for owned in [true, false] {
        tui.set_owned_screen(owned)?;
        app.open_transcript_overlay(&mut tui);
        for code in [KeyCode::Home, KeyCode::End, KeyCode::Char(' ')] {
            let key = KeyEvent::new(code, KeyModifiers::CONTROL);
            assert_eq!(app.route_key_chord_event(&mut tui, key), Some(key));
            assert!(!app.key_chord_matcher.is_pending());
        }
        if let Some(crate::pager_overlay::Overlay::Transcript(overlay)) = &mut app.overlay {
            overlay.begin_select_mode();
            let fixed = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL);
            assert_eq!(app.route_key_chord_event(&mut tui, fixed), Some(fixed));
            assert!(!app.key_chord_matcher.is_pending());
            press(
                &mut app,
                &mut tui,
                &mut app_server,
                KeyCode::Char('q').into(),
            )
            .await?;
        }
        press(&mut app, &mut tui, &mut app_server, ctrl('x')).await?;
        press(&mut app, &mut tui, &mut app_server, ctrl('u')).await?;
        assert!(app.overlay.is_none());
        assert!(!app.transcript_view.is_detailed());
        assert_eq!(app.chat_widget.composer_text_with_pending(), "draft");
    }
    app.transcript_cells = vec![std::sync::Arc::new(
        crate::history_cell::PlainHistoryCell::new(
            (0..50).map(|_| "transcript row".into()).collect(),
        ),
    )];
    tui.set_owned_screen(/*owned*/ true)?;
    let home = KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL);
    for (binding, keys) in [
        ("ctrl-home", vec![home]),
        ("ctrl-home ctrl-u", vec![home, ctrl('u')]),
        ("ctrl-x ctrl-home", vec![ctrl('x'), home]),
    ] {
        app.keymap = RuntimeKeymap::from_config(&toml::from_str(&format!(
            "[pager]\nclose_transcript = '{binding}'\n[global]\nopen_external_editor = '{binding}'"
        ))?)
        .expect("valid close binding");
        app.open_transcript_overlay(&mut tui);
        app.render_owned_transcript(
            &mut tui,
            ratatui::layout::Size::new(/*width*/ 80, /*height*/ 12),
        )?;
        app.scroll_transcript(/*rows*/ -10);
        assert!(app.transcript_view.can_return_to_latest());
        for key in &keys {
            press(&mut app, &mut tui, &mut app_server, *key).await?;
        }
        assert!(!app.transcript_view.is_detailed());
        assert_eq!(app.chat_widget.composer_text_with_pending(), "draft");
        for key in keys {
            press(&mut app, &mut tui, &mut app_server, key).await?;
        }
        assert_eq!(
            app.chat_widget.external_editor_state(),
            crate::chatwidget::ExternalEditorState::Requested
        );
        app.reset_external_editor_state(&mut tui);
    }
    for voice in ["f9", "f9 v"] {
        app.keymap = RuntimeKeymap::from_config(&toml::from_str(&format!(
            "[chat]\ntoggle_voice = '{voice}'\n[pager]\nclose_transcript = 'f9'"
        ))?)
        .unwrap();
        app.open_transcript_overlay(&mut tui);
        press(&mut app, &mut tui, &mut app_server, KeyCode::F(9).into()).await?;
        assert!(!app.transcript_view.is_detailed());
        assert!(!app.key_chord_matcher.is_pending());
    }
    app.keymap = RuntimeKeymap::from_config(&toml::from_str(
        "[global]\nfind_transcript = 'f6 f'\n[pager]\nscroll_down = 'f6'",
    )?)
    .expect("valid pager motion and global chord");
    app.transcript_cells = vec![std::sync::Arc::new(
        crate::history_cell::PlainHistoryCell::new(
            (0..10).map(|row| row.to_string().into()).collect(),
        ),
    )];
    tui.set_owned_screen(/*owned*/ true)?;
    app.render_owned_transcript(
        &mut tui,
        ratatui::layout::Size::new(/*width*/ 80, /*height*/ 12),
    )?;
    assert!(app.begin_transcript_selection());
    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyCode::Char('g').into(),
    )
    .await?;
    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyCode::Char('v').into(),
    )
    .await?;
    let before = app.selected_transcript_text();
    press(&mut app, &mut tui, &mut app_server, KeyCode::F(6).into()).await?;
    assert_ne!(app.selected_transcript_text(), before);
    assert!(!app.key_chord_matcher.is_pending());
    super::enable_side_retention(&mut app)?;
    let parent = ThreadId::new();
    app.bind_thread_view(Some(parent));
    app.threads
        .side_threads
        .insert(ThreadId::new(), super::SideThreadState::new(parent));
    app.keymap = RuntimeKeymap::for_session(
        &toml::from_str("[pager]\nscroll_up = 'f6 u'\nscroll_down = 'f6 d'")?,
        /*workspace*/ true,
    )
    .unwrap();
    for (stroke, expected) in [('u', before), ('d', app.selected_transcript_text())] {
        press(&mut app, &mut tui, &mut app_server, KeyCode::F(6).into()).await?;
        press(
            &mut app,
            &mut tui,
            &mut app_server,
            KeyCode::Char(stroke).into(),
        )
        .await?;
        assert_eq!(app.selected_transcript_text(), expected);
    }
    // The mark is on row 0. Start each counted motion from row 9.
    for (expire, suffix, expected) in [
        (false, "u", "0\n1\n2\n3\n4\n5"),
        (false, "5k", "0\n1\n2\n3\n4"),
        (true, "k", "0\n1\n2\n3\n4\n5\n6\n7\n8"),
    ] {
        for key in [plain('G'), plain('4'), KeyCode::F(6).into()] {
            press(&mut app, &mut tui, &mut app_server, key).await?;
        }
        assert!(app.key_chord_matcher.is_pending());
        if expire {
            tokio::time::pause();
            tokio::time::advance(crate::keymap::KEY_CHORD_TIMEOUT).await;
            app.expire_pending_key_chord(&tui);
            tokio::time::resume();
        }
        for ch in suffix.chars() {
            press(&mut app, &mut tui, &mut app_server, plain(ch)).await?;
        }
        assert_eq!(app.selected_transcript_text().as_deref(), Some(expected));
    }
    tui.set_owned_screen(/*owned*/ false)?;
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn selection_after_live_commit_uses_the_refreshed_frame() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;
    let config: TuiKeymap = toml::from_str(
        "[global]\ntoggle_side_conversation = []\nfind_transcript = 'ctrl-7 j'\n[pager]\nscroll_down = 'ctrl-7 j'",
    )?;
    let runtime =
        RuntimeKeymap::from_config(&config).map_err(|error| color_eyre::eyre::eyre!(error))?;
    app.chat_widget.apply_keymap_update(config, &runtime);
    app.keymap = runtime;
    let area = ratatui::layout::Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 40, /*height*/ 12,
    );
    let mut overlay =
        crate::pager_overlay::TranscriptOverlay::new(Vec::new(), app.keymap.pager.clone());
    overlay.sync_live_tail(
        /*width*/ 40,
        /*key*/ None,
        |_| Some(vec!["committed output".into()]),
    );
    overlay.render(area, &mut ratatui::buffer::Buffer::empty(area));
    overlay.insert_cell(std::sync::Arc::new(
        crate::history_cell::PlainHistoryCell::new(vec!["committed output".into()]),
    ));
    overlay.begin_select_mode();
    app.overlay = Some(crate::pager_overlay::Overlay::Transcript(overlay));
    // The active cell has completed, but no Draw has reached the overlay yet.
    assert!(matches!(
        &app.overlay,
        Some(crate::pager_overlay::Overlay::Transcript(overlay)) if overlay.is_select_mode()
    ));
    press(&mut app, &mut tui, &mut app_server, ctrl('/')).await?;
    assert!(app.key_chord_matcher.is_pending());
    let repeat = KeyEvent::new_with_kind(
        KeyCode::Char('/'),
        KeyModifiers::CONTROL,
        KeyEventKind::Repeat,
    );
    press(&mut app, &mut tui, &mut app_server, repeat).await?;
    assert!(app.key_chord_matcher.is_pending());
    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyCode::Char('j').into(),
    )
    .await?;
    let Some(crate::pager_overlay::Overlay::Transcript(overlay)) = &mut app.overlay else {
        panic!("overlay closed")
    };
    assert!(overlay.has_active_interaction() && !overlay.is_search_editing());
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    overlay.render(area, &mut buffer);
    let text = buffer
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect::<String>();
    assert_eq!(text.matches("committed output").count(), 1);
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
    )
    .await?;
    set_active_cell(
        &mut app.chat_widget,
        Box::new(crate::history_cell::StreamingAgentTailCell::new(
            vec!["live continuation wraps at the resized width".into()],
            /*is_first_line*/ false,
        )),
    );
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        TuiEvent::Resize(ratatui::layout::Size::new(
            /*width*/ 20, /*height*/ 12,
        )),
    )
    .await?;
    app.close_transcript_overlay(&mut tui);
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn pane_direction_without_neighbor_preserves_fresh_typing() -> Result<()> {
    let (mut app, mut tui, mut app_server) = chord_app().await?;
    super::enable_side_retention(&mut app)?;
    tui.set_owned_screen(/*owned*/ true)?;

    press(&mut app, &mut tui, &mut app_server, ctrl('x')).await?;
    press(
        &mut app,
        &mut tui,
        &mut app_server,
        KeyCode::Char('h').into(),
    )
    .await?;
    for ch in "hello".chars() {
        press(
            &mut app,
            &mut tui,
            &mut app_server,
            KeyCode::Char(ch).into(),
        )
        .await?;
    }
    // Flush the burst of typed characters before inspecting the draft.
    press(&mut app, &mut tui, &mut app_server, KeyCode::End.into()).await?;

    assert_eq!(app.chat_widget.composer_text_with_pending(), "hello");
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn conversation_only_preserves_vim_commands_and_inactive_shortcuts() -> Result<()> {
    let (mut app, mut tui, mut server) = chord_app().await?;
    app.local_settings.tui.keymap =
        toml::from_str("[global]\nhide_all_sidebars = ['leader o', 'alt-x o', 'alt-v o']")?;
    super::enable_side_retention(&mut app)?;
    app.update_chat_keymap(app.local_settings.tui.keymap.clone());
    tui.set_owned_screen(/*owned*/ true)?;
    app.enhanced_keys_supported = false;
    let paste = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT);
    assert_eq!(app.route_key_chord_event(&mut tui, paste), Some(paste));
    assert!(matches!(
        app.chat_widget.handle_key_event(paste),
        crate::chatwidget::KeyEventAction::PasteImage { .. }
    ));
    show_passive_sidebar(&mut app);
    assert_eq!(app.route_key_chord_event(&mut tui, paste), None);
    assert!(app.key_chord_matcher.is_pending());
    let only = plain('o');
    press(&mut app, &mut tui, &mut server, only).await?;
    assert!(app.sidebar_is_hidden());
    app.chat_widget.toggle_vim_mode_and_notify();
    app.chat_widget.insert_str("aobc");
    let alt_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT);
    for pending in ["", "r", "df"] {
        show_passive_sidebar(&mut app);
        press(&mut app, &mut tui, &mut server, plain('0')).await?;
        for key in pending.chars().map(plain).chain([ctrl('x'), only, only]) {
            press(&mut app, &mut tui, &mut server, key).await?;
        }
        assert!(app.sidebar_is_hidden());
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "aobc",
            "{pending}"
        );
        if !pending.is_empty() {
            assert!(app.chat_widget.side_draft().1.is_vim_operator_pending());
            press(&mut app, &mut tui, &mut server, KeyCode::Esc.into()).await?;
        }
    }

    press(&mut app, &mut tui, &mut server, plain('i')).await?;
    show_passive_sidebar(&mut app);
    for key in [alt_x, only] {
        press(&mut app, &mut tui, &mut server, key).await?;
    }
    assert!(app.sidebar_is_hidden());
    #[cfg(unix)]
    {
        // Escape followed by x can arrive as Alt-X on legacy terminals.
        press(&mut app, &mut tui, &mut server, alt_x).await?;
        assert!(!app.key_chord_matcher.is_pending());
        assert_eq!(app.chat_widget.composer_text_with_pending(), "obc");
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn offline_quit_after_focusing_the_composer_from_command_center() -> Result<()> {
    let (mut app, mut tui, mut server) = chord_app().await?;
    super::enable_side_retention(&mut app)?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.enhanced_keys_supported = false;
    app.configure_test_thread(ThreadId::new());
    app.open_agents_overview(&server);
    app.reconnect.offline = true;
    app.chat_widget.pause_for_disconnect();
    assert!(app.workspace_center_owns_input());
    for key in [ctrl('x'), plain('c')] {
        press(&mut app, &mut tui, &mut server, key).await?;
    }
    assert!(!app.workspace_center_owns_input());
    let quit = app
        .handle_tui_event(&mut tui, &mut server, TuiEvent::Key(ctrl('c')))
        .await?;
    assert!(matches!(
        quit,
        crate::app::AppRunControl::Exit(crate::app::ExitReason::UserRequested)
    ));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn conversation_only_guide_requires_a_visible_action() -> Result<()> {
    let (mut app, mut tui, mut server) = chord_app().await?;
    app.local_settings.tui.keymap = toml::from_str("global.hide_all_sidebars = 'f12 o'")?;
    super::enable_side_retention(&mut app)?;
    tui.set_owned_screen(/*owned*/ true)?;
    let size = ratatui::layout::Size::new(/*width*/ 120, /*height*/ 16);
    tokio::time::pause();
    for open in [false, true] {
        if open {
            show_passive_sidebar(&mut app);
        }
        press(&mut app, &mut tui, &mut server, KeyCode::F(12).into()).await?;
        tokio::time::advance(crate::keymap::CHORD_REVEAL_DELAY).await;
        super::side_frame(&mut app, &mut tui, size)?;
        assert!(app.key_chord_matcher.is_pending());
        assert_eq!(tui.shortcut_hud_area.is_some(), open);
        if open {
            insta::assert_snapshot!(
                "conversation_only_chord",
                buffer_text(&shortcut_panel(&tui))
            );
        }
        press(&mut app, &mut tui, &mut server, plain('o')).await?;
        assert!(!app.key_chord_matcher.is_pending());
    }
    tokio::time::resume();
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn conversation_only_hides_both_panes_and_returns_typing_to_the_draft() -> Result<()> {
    use crate::app::owned_transcript::tests::mouse;
    use crossterm::event::MouseButton;
    use crossterm::event::MouseEventKind;

    let open_both = [ctrl('x'), plain('t'), ctrl('x'), plain('a')];
    let mut app = make_test_app().await;
    super::enable_side_retention(&mut app)?;
    app.local_settings.tui.animations = false;
    let mut server = start_config_write_test_app_server(&app).await?;
    let size = ratatui::layout::Size::new(/*width*/ 185, /*height*/ 18);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(size)?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.configure_test_thread(ThreadId::new());
    app.chat_widget.insert_str("ab");
    for key in std::iter::once(KeyCode::Left.into()).chain(open_both) {
        Box::pin(press(&mut app, &mut tui, &mut server, key)).await?;
    }
    super::side_frame(&mut app, &mut tui, size)?;
    assert!(app.workspace_center_owns_input());
    assert!(app.conversation_frame.panel_area().is_some());

    let only = plain('o');
    let repeat = KeyEvent {
        kind: KeyEventKind::Repeat,
        ..only
    };
    for key in [ctrl('x'), only, repeat, plain('X'), KeyCode::Right.into()] {
        Box::pin(press(&mut app, &mut tui, &mut server, key)).await?;
    }
    super::side_frame(&mut app, &mut tui, size)?;
    assert!(!app.agents_overview.workspace.is_open());
    assert!(app.sidebar_is_hidden());
    assert_eq!(app.conversation_area(size.into()).width, size.width);
    assert_eq!(app.chat_widget.composer_text_with_pending(), "aXb");

    show_passive_sidebar(&mut app);
    app.transcript_view.begin_search();
    for key in [ctrl('x'), only] {
        Box::pin(press(&mut app, &mut tui, &mut server, key)).await?;
    }
    assert!(app.sidebar_is_hidden());
    assert!(!app.transcript_view.has_active_interaction());

    // Hiding a passive sidebar and repeating the shortcut both keep the same editor.
    show_passive_sidebar(&mut app);
    for expected in ["aXbo", "aXboo"] {
        for key in [ctrl('x'), only, repeat, only, KeyCode::End.into()] {
            Box::pin(press(&mut app, &mut tui, &mut server, key)).await?;
        }
        assert!(app.sidebar_is_hidden());
        assert_eq!(app.chat_widget.composer_text_with_pending(), expected);
    }

    // Command Center can park a completion or an active history query.
    for (trigger, expected) in [(ctrl('r'), ""), (plain('/'), "/")] {
        app.chat_widget.apply_external_edit(String::new());
        for key in open_both
            .into_iter()
            .chain([ctrl('x'), plain('c'), trigger])
        {
            Box::pin(press(&mut app, &mut tui, &mut server, key)).await?;
        }
        app.chat_widget.flush_pending_composer_input();
        super::side_frame(&mut app, &mut tui, size)?;
        assert!(!app.chat_widget.no_modal_or_popup_active());
        let center = app.conversation_frame.command_center.unwrap();
        let left = MouseEventKind::Down(MouseButton::Left);
        let click = mouse(left, center.x + 1, center.bottom() - 3);
        Box::pin(app.handle_tui_event(&mut tui, &mut server, click)).await?;
        assert!(app.workspace_center_owns_input());
        for key in [ctrl('x'), only] {
            Box::pin(press(&mut app, &mut tui, &mut server, key)).await?;
        }
        assert!(!app.agents_overview.workspace.is_open());
        assert!(app.sidebar_is_hidden());
        assert!(!app.chat_widget.no_modal_or_popup_active());
        assert_eq!(app.chat_widget.composer_text_with_pending(), expected);
        Box::pin(press(&mut app, &mut tui, &mut server, KeyCode::Esc.into())).await?;
    }

    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn conversation_only_allows_fresh_typing_but_guards_action_keys() -> Result<()> {
    let (mut app, mut tui, mut server) = chord_app().await?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.local_settings.tui.keymap = toml::from_str(
        "global.open_agents = 'o'
         global.hide_all_sidebars = ['leader o', 'leader enter', 'leader tab', 'f12 ,', 'leader shift-!', 'leader shift-@', 'leader ?', 'leader z', 'leader %']
         approval.open_thread = []
         composer.toggle_shortcuts = ['?', 'z']
         editor.kill_whole_line = 'z'",
    )?;
    super::enable_side_retention(&mut app)?;
    app.update_chat_keymap(app.local_settings.tui.keymap.clone());
    let only = plain('o');
    let f12 = KeyEvent::from(KeyCode::F(12));
    let bang = KeyEvent::new(KeyCode::Char('!'), KeyModifiers::SHIFT);
    app.chat_widget
        .set_feature_enabled(codex_features::Feature::MentionsV2, /*enabled*/ true);
    let at = KeyEvent::new(KeyCode::Char('@'), KeyModifiers::SHIFT);
    for (prefix, suffix, text, expected) in [
        (ctrl('x'), only, "draft", "draft"),
        (ctrl('x'), KeyCode::Enter.into(), "draft", "draft"),
        (ctrl('x'), KeyCode::Tab.into(), "draft", "draft"),
        (ctrl('x'), bang, "", ""),
        (ctrl('x'), bang, "!", "!!"),
        (ctrl('x'), at, "", ""),
        (ctrl('x'), at, "!", "!@"),
        (ctrl('x'), plain('?'), "draft", "draft?"),
        (ctrl('x'), plain('z'), "draft", "draft"),
        (f12, plain(','), "draft", "draft,"),
    ] {
        app.chat_widget.apply_external_edit(text.into());
        show_passive_sidebar(&mut app);
        for key in [prefix, suffix, suffix] {
            Box::pin(press(&mut app, &mut tui, &mut server, key)).await?;
        }
        app.chat_widget.flush_pending_composer_input();
        assert!(app.sidebar_is_hidden());
        assert!(!app.agents_overview.workspace.is_open());
        assert_eq!(app.chat_widget.composer_text_with_pending(), expected);
    }
    // Releasing Shift first changes the reported character, but not the physical key.
    let percent = KeyEvent {
        base_layout: Some(('5', KeyModifiers::SHIFT)),
        ..plain('%')
    };
    let held = KeyEvent {
        base_layout: Some(('5', KeyModifiers::NONE)),
        kind: KeyEventKind::Repeat,
        ..plain('5')
    };
    app.configure_test_thread(ThreadId::new());
    app.chat_widget.apply_external_edit("draft".into());
    app.open_agents_overview(&server);
    assert!(app.workspace_center_owns_input());
    for key in [ctrl('x'), percent] {
        press(&mut app, &mut tui, &mut server, key).await?;
    }
    assert!(!app.agents_overview.workspace.is_open());
    press(&mut app, &mut tui, &mut server, held).await?;
    app.chat_widget.flush_pending_composer_input();
    assert_eq!(app.chat_widget.composer_text_with_pending(), "draft");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn kitty_command_c_held_guard_follows_the_physical_key_across_shift() -> Result<()> {
    let shifted = KeyEvent {
        base_layout: Some(('c', KeyModifiers::SUPER | KeyModifiers::SHIFT)),
        ..KeyEvent::new(KeyCode::Char('ฉ'), KeyModifiers::SUPER)
    };
    let unshifted = KeyEvent {
        base_layout: Some(('c', KeyModifiers::SUPER)),
        ..KeyEvent::new(KeyCode::Char('แ'), KeyModifiers::SUPER)
    };
    let directions = [
        ('แ', unshifted, 'ฉ', shifted),
        ('ฉ', shifted, 'แ', unshifted),
    ];
    let actions = [
        ("focus_pane_right", ""),
        ("focus_main_composer", ""),
        ("hide_all_sidebars", "leader "),
    ];
    let cases = actions.into_iter().flat_map(|(action, prefix)| {
        directions
            .into_iter()
            .map(move |direction| (action, prefix, direction))
    });
    for (action, prefix, (press_char, press_key, repeat_char, repeat_key)) in cases {
        let binding = format!(
            "global.{action} = '{prefix}cmd-{press_char}'\neditor.delete_backward = 'cmd-{repeat_char}'"
        );
        let (mut app, mut tui, mut server) = chord_app().await?;
        tui.set_owned_screen(/*owned*/ true)?;
        app.local_settings.tui.keymap = toml::from_str(&binding)?;
        super::enable_side_retention(&mut app)?;
        app.update_chat_keymap(app.local_settings.tui.keymap.clone());
        app.configure_test_thread(ThreadId::new());
        app.chat_widget.apply_external_edit("draft".into());
        app.open_agents_overview(&server);
        assert!(app.workspace_center_owns_input());

        if !prefix.is_empty() {
            press(&mut app, &mut tui, &mut server, ctrl('x')).await?;
        }
        press(&mut app, &mut tui, &mut server, press_key).await?;
        assert!(!app.workspace_center_owns_input(), "{binding}");
        if action == "hide_all_sidebars" {
            assert!(!app.agents_overview.workspace.is_open(), "{binding}");
        }
        press(
            &mut app,
            &mut tui,
            &mut server,
            KeyEvent {
                kind: KeyEventKind::Repeat,
                ..repeat_key
            },
        )
        .await?;
        app.chat_widget.flush_pending_composer_input();
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "draft",
            "{binding}"
        );
        press(
            &mut app,
            &mut tui,
            &mut server,
            KeyEvent {
                kind: KeyEventKind::Release,
                ..repeat_key
            },
        )
        .await?;
        press(&mut app, &mut tui, &mut server, repeat_key).await?;
        app.chat_widget.flush_pending_composer_input();
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "draf",
            "{binding}"
        );
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn kitty_command_c_side_chat_focus_guards_the_parent_draft_across_shift() -> Result<()> {
    use super::agents_navigation_tests::start_agent_thread_pair;
    use super::view_routing_tests::live_app;
    use crate::app::sidebar::PaneFocus;
    use crate::app::sidebar::SidebarContent;

    let shifted = KeyEvent {
        base_layout: Some(('c', KeyModifiers::SUPER | KeyModifiers::SHIFT)),
        ..KeyEvent::new(KeyCode::Char('ฉ'), KeyModifiers::SUPER)
    };
    let unshifted = KeyEvent {
        base_layout: Some(('c', KeyModifiers::SUPER)),
        ..KeyEvent::new(KeyCode::Char('แ'), KeyModifiers::SUPER)
    };
    for (press_char, press_key, repeat_char, repeat_key) in [
        ('แ', unshifted, 'ฉ', shifted),
        ('ฉ', shifted, 'แ', unshifted),
    ] {
        let binding = format!(
            "global.focus_main_composer = 'cmd-{press_char}'\neditor.delete_backward = 'cmd-{repeat_char}'"
        );
        let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
        app.local_settings.tui.keymap = toml::from_str(&binding)?;
        super::enable_side_retention(&mut app)?;
        app.update_chat_keymap(app.local_settings.tui.keymap.clone());
        tui.set_owned_screen(/*owned*/ true)?;
        let (parent, child) = start_agent_thread_pair(&mut app, &mut server).await?;
        super::drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        app.threads
            .side_threads
            .insert(child, super::SideThreadState::new(parent));
        app.chat_widget.apply_external_edit("draft".into());
        app.sidebar_mut()
            .show(SidebarContent::Chat(child), PaneFocus::Main);
        app.select_agent_thread(&mut tui, &mut server, child)
            .await?;
        super::drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        assert!(!app.agents_overview.workspace.is_open());
        assert_eq!(app.current_displayed_thread_id(), Some(child));

        Box::pin(press(&mut app, &mut tui, &mut server, press_key)).await?;
        assert_eq!(app.current_displayed_thread_id(), Some(parent));
        assert_eq!(app.chat_widget.composer_text_with_pending(), "draft");
        for (kind, expected) in [
            (KeyEventKind::Repeat, "draft"),
            (KeyEventKind::Release, "draft"),
            (KeyEventKind::Press, "draf"),
        ] {
            let event = KeyEvent { kind, ..repeat_key };
            Box::pin(press(&mut app, &mut tui, &mut server, event)).await?;
            app.chat_widget.flush_pending_composer_input();
            assert_eq!(
                app.chat_widget.composer_text_with_pending(),
                expected,
                "{binding}, {kind:?}"
            );
        }
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn kitty_command_c_view_navigation_guards_the_draft_across_shift() -> Result<()> {
    use crate::app::view_navigation::Direction;

    let directions = [("back", Direction::Back), ("forward", Direction::Forward)];
    let shifted = KeyEvent {
        base_layout: Some(('c', KeyModifiers::SUPER | KeyModifiers::SHIFT)),
        ..KeyEvent::new(KeyCode::Char('ฉ'), KeyModifiers::SUPER)
    };
    let unshifted = KeyEvent {
        base_layout: Some(('c', KeyModifiers::SUPER)),
        ..KeyEvent::new(KeyCode::Char('แ'), KeyModifiers::SUPER)
    };
    let shift_changes = [
        ('แ', unshifted, 'ฉ', shifted),
        ('ฉ', shifted, 'แ', unshifted),
    ];
    for (action, direction) in directions {
        for (press_char, press_key, repeat_char, repeat_key) in shift_changes {
            let binding = format!(
                "global.{action} = 'cmd-{press_char}'\neditor.delete_backward = 'cmd-{repeat_char}'"
            );
            let (mut app, mut tui, mut server) = chord_app().await?;
            tui.set_owned_screen(/*owned*/ true)?;
            app.local_settings.tui.keymap = toml::from_str(&binding)?;
            super::enable_side_retention(&mut app)?;
            app.update_chat_keymap(app.local_settings.tui.keymap.clone());
            app.configure_test_thread(ThreadId::new());
            app.chat_widget.apply_external_edit("draft".into());
            assert!(!app.agents_overview.workspace.is_open());
            assert_eq!(app.active_side_parent_thread_id(), None);

            press(&mut app, &mut tui, &mut server, press_key).await?;
            assert!(
                matches!(
                    (app.navigation.pending.take(), direction),
                    (Some(Direction::Back), Direction::Back)
                        | (Some(Direction::Forward), Direction::Forward)
                ),
                "{binding}"
            );
            for (kind, expected) in [
                (KeyEventKind::Repeat, "draft"),
                (KeyEventKind::Release, "draft"),
                (KeyEventKind::Press, "draf"),
            ] {
                let event = KeyEvent { kind, ..repeat_key };
                press(&mut app, &mut tui, &mut server, event).await?;
                app.chat_widget.flush_pending_composer_input();
                assert_eq!(
                    app.chat_widget.composer_text_with_pending(),
                    expected,
                    "{binding}, {kind:?}"
                );
            }
            server.shutdown().await?;
        }
    }
    Ok(())
}

async fn observe_kitty_list_repeat(
    app: &mut App,
    tui: &mut Tui,
    server: &mut AppServerSession,
    repeat_key: KeyEvent,
) -> Result<[String; 3]> {
    let mut drafts = [String::new(), String::new(), String::new()];
    for (kind, draft) in [
        KeyEventKind::Repeat,
        KeyEventKind::Release,
        KeyEventKind::Press,
    ]
    .into_iter()
    .zip(&mut drafts)
    {
        Box::pin(press(app, tui, server, KeyEvent { kind, ..repeat_key })).await?;
        app.chat_widget.flush_pending_composer_input();
        *draft = app.chat_widget.composer_text_with_pending();
    }
    Ok(drafts)
}

fn kitty_list_shift_changes() -> [(char, KeyEvent, char, KeyEvent); 2] {
    let shifted = KeyEvent {
        base_layout: Some(('c', KeyModifiers::SUPER | KeyModifiers::SHIFT)),
        ..KeyEvent::new(KeyCode::Char('ฉ'), KeyModifiers::SUPER)
    };
    let unshifted = KeyEvent {
        base_layout: Some(('c', KeyModifiers::SUPER)),
        ..KeyEvent::new(KeyCode::Char('แ'), KeyModifiers::SUPER)
    };
    [
        ('แ', unshifted, 'ฉ', shifted),
        ('ฉ', shifted, 'แ', unshifted),
    ]
}

#[tokio::test]
async fn kitty_command_c_list_sidebar_chooser_cancel_guards_draft() -> Result<()> {
    let mut drafts = Vec::new();
    for (press_char, press_key, repeat_char, repeat_key) in kitty_list_shift_changes() {
        let binding = format!(
            "list.cancel = 'cmd-{press_char}'\neditor.delete_backward = 'cmd-{repeat_char}'"
        );
        let (mut app, mut tui, mut server) = chord_app().await?;
        app.local_settings.tui.keymap = toml::from_str(&binding)?;
        super::enable_side_retention(&mut app)?;
        app.update_chat_keymap(app.local_settings.tui.keymap.clone());
        tui.set_owned_screen(/*owned*/ true)?;
        let parent = ThreadId::new();
        app.configure_test_thread(parent);
        app.chat_widget.apply_external_edit("draft".into());
        use crate::app::sidebar::PaneFocus;
        use crate::app::sidebar::SidebarContent;
        let pane = app.sidebar_mut();
        pane.show(SidebarContent::Chooser, PaneFocus::Sidebar);
        assert!(pane.selected_chat().is_none());
        assert!(pane.recent_tab(/*excluding*/ None).is_none());
        assert!(pane.creation.is_none() && pane.opening.is_none());
        assert_eq!(app.chooser_focus(), Some(PaneFocus::Sidebar));
        Box::pin(press(&mut app, &mut tui, &mut server, press_key)).await?;
        assert_eq!(app.current_displayed_thread_id(), Some(parent));
        assert!(app.sidebar_is_hidden());
        drafts.push(
            Box::pin(observe_kitty_list_repeat(
                &mut app,
                &mut tui,
                &mut server,
                repeat_key,
            ))
            .await?,
        );
        server.shutdown().await?;
    }
    for draft in &drafts {
        let mut expected_fresh = draft[1].clone();
        expected_fresh.pop();
        assert_eq!(draft[2], expected_fresh, "a fresh press after release");
    }
    assert_eq!(
        drafts,
        vec![["draft".to_string(), "draft".to_string(), "draf".to_string()]; 2],
        "press order: unshifted, shifted; output order: repeat, release, fresh press"
    );
    Ok(())
}

#[tokio::test]
async fn kitty_command_c_list_archive_confirmation_cancel_guards_draft() -> Result<()> {
    let mut drafts = Vec::new();
    for (press_char, press_key, repeat_char, repeat_key) in kitty_list_shift_changes() {
        let binding = format!(
            "list.cancel = 'cmd-{press_char}'\neditor.delete_backward = 'cmd-{repeat_char}'"
        );
        let (mut app, mut tui, mut server) = chord_app().await?;
        app.local_settings.tui.keymap = toml::from_str(&binding)?;
        super::enable_side_retention(&mut app)?;
        app.update_chat_keymap(app.local_settings.tui.keymap.clone());
        tui.set_owned_screen(/*owned*/ true)?;
        app.configure_test_thread(ThreadId::new());
        app.chat_widget.apply_external_edit("draft".into());
        app.chat_widget
            .show_archive_confirmation(/*side_thread_id*/ None, "test".into());
        render_bottom_popup(&app.chat_widget, /*width*/ 80);
        assert!(app.chat_widget.has_active_view());
        Box::pin(press(&mut app, &mut tui, &mut server, press_key)).await?;
        assert!(!app.chat_widget.has_active_view());
        assert!(app.chat_widget.queued_prompt_needs_draw());
        app.chat_widget.begin_prompt_draw();
        assert!(!app.chat_widget.queued_prompt_needs_draw());
        drafts.push(
            Box::pin(observe_kitty_list_repeat(
                &mut app,
                &mut tui,
                &mut server,
                repeat_key,
            ))
            .await?,
        );
        server.shutdown().await?;
    }
    for draft in &drafts {
        let mut expected_fresh = draft[1].clone();
        expected_fresh.pop();
        assert_eq!(draft[2], expected_fresh, "a fresh press after release");
    }
    assert_eq!(
        drafts,
        vec![["draft".to_string(), "draft".to_string(), "draf".to_string()]; 2],
        "press order: unshifted, shifted; output order: repeat, release, fresh press"
    );
    Ok(())
}

#[tokio::test]
async fn sidebar_chooser_resize_survives_startup_thread_assignment() -> Result<()> {
    let (mut app, mut tui, mut server) = chord_app().await?;
    super::enable_side_retention(&mut app)?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.local_settings.tui.animations = false;
    let size = ratatui::layout::Size::new(/*width*/ 165, /*height*/ 12);
    tui.terminal = crate::tui::Terminal::with_screen_size_and_cursor_position_for_test(
        ratatui::backend::CrosstermBackend::new(std::io::stdout()),
        size,
        Default::default(),
    );
    assert_eq!(app.sidebar_parent(), None);
    for stroke in [
        ctrl('x'),
        KeyCode::Char('t').into(),
        ctrl('x'),
        KeyCode::Char('r').into(),
    ] {
        Box::pin(press(&mut app, &mut tui, &mut server, stroke)).await?;
    }
    app.activate_thread_channel(ThreadId::new()).await;
    let frame = super::side_frame(&mut app, &mut tui, size)?;
    assert_eq!(app.conversation_frame.panel_area().unwrap().width, 55);
    let (_, footer) = frame.lines().last().unwrap().split_once('│').unwrap();
    insta::assert_snapshot!(footer.trim(), @"←/→ resize · Enter/Esc done");
    assert!(
        app.handle_pane_resize(&tui, &TuiEvent::Key(KeyCode::Enter.into()))
            .await
    );
    assert!(app.pane_resize.is_none());
    let frame = super::side_frame(&mut app, &mut tui, size)?;
    let body = frame
        .lines()
        .skip(1)
        .filter_map(|row| row.split_once('│'))
        .map(|(_, sidebar)| sidebar.trim())
        .filter(|row| !row.is_empty())
        .take(3)
        .collect::<Vec<_>>();
    insta::assert_snapshot!(body.join("\n"), @"
    Open in sidebar
    You can start a side chat after your first message
    in the main chat.
    ");
    Box::pin(press(&mut app, &mut tui, &mut server, ctrl('x'))).await?;
    Box::pin(press(
        &mut app,
        &mut tui,
        &mut server,
        KeyCode::Enter.into(),
    ))
    .await?;
    assert_eq!(
        app.chooser_focus(),
        Some(crate::app::sidebar::PaneFocus::Sidebar)
    );
    assert!(app.sidebar().unwrap().creation.is_none());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn focused_sidebar_chooser_keeps_tab_with_shortcut_guide_open() -> Result<()> {
    use crate::app::sidebar::PaneFocus;
    use crate::app::sidebar::SidebarContent;

    let mut app = make_test_app().await;
    app.local_settings.tui.keymap = toml::from_str(r#"list.move_down = "tab""#)?;
    super::enable_side_retention(&mut app)?;
    app.update_chat_keymap(app.local_settings.tui.keymap.clone());
    let mut server = start_config_write_test_app_server(&app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.configure_test_thread(ThreadId::new());
    app.chat_widget.replay_thread_turns(
        vec![super::test_turn(
            "parent-turn",
            TurnStatus::Completed,
            Vec::new(),
        )],
        ReplayKind::ResumeInitialMessages,
    );

    press(&mut app, &mut tui, &mut server, KeyCode::Char('?').into()).await?;
    assert!(app.chat_widget.shortcut_overlay_visible());
    let second_chat = ThreadId::new();
    let pane = app.sidebar_mut();
    pane.update_saved_chats(vec![ThreadId::new().into(), second_chat.into()]);
    pane.show(SidebarContent::Chooser, PaneFocus::Sidebar);

    press(&mut app, &mut tui, &mut server, KeyCode::Tab.into()).await?;
    let pane = app.sidebar().expect("open sidebar chooser");
    assert_eq!(pane.chat_tabs().choice(pane.choice), Some(second_chat));
    assert!(app.chat_widget.shortcut_overlay_visible());

    server.shutdown().await?;
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn sidebar_chooser_preserves_the_parent_draft_and_starts_a_side_chat() -> Result<()> {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut server = start_config_write_test_app_server(&app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.local_settings.tui.keymap = toml::from_str("[list]\naccept = ['f5 g']")?;
    super::enable_side_retention(&mut app)?;
    tui.set_owned_screen(/*owned*/ true)?;
    let parent = ThreadId::new();
    server.remember_thread_history_mode(parent, ThreadHistoryMode::Legacy);
    app.configure_test_thread(parent);
    app.chat_widget.replay_thread_turns(
        vec![super::test_turn(
            "parent-turn",
            TurnStatus::Completed,
            Vec::new(),
        )],
        ReplayKind::ResumeInitialMessages,
    );
    app.chat_widget.local_settings.tui.status_line = Some(vec!["model-with-reasoning".into()]);
    app.chat_widget.refresh_status_line();
    app.chat_widget.insert_str("parent draft");

    let size = ratatui::layout::Size::new(120, 12);
    let terminal_at = |size| {
        crate::tui::Terminal::with_screen_size_and_cursor_position_for_test(
            ratatui::backend::CrosstermBackend::new(std::io::stdout()),
            size,
            Default::default(),
        )
    };
    tui.terminal = terminal_at(size);
    app.local_settings.tui.animations = true;
    tokio::time::pause();
    let open_chooser = [ctrl('x'), KeyCode::Char('s').into()];
    // The second opening reverses a half-finished close.
    for (key, widths) in [(KeyCode::Esc, [1, 20, 40]), (KeyCode::Enter, [20, 30, 40])] {
        for stroke in open_chooser {
            Box::pin(press(&mut app, &mut tui, &mut server, stroke)).await?;
        }
        for (elapsed, width) in [0, 90, 90].into_iter().zip(widths) {
            tokio::time::advance(std::time::Duration::from_millis(elapsed)).await;
            super::side_frame(&mut app, &mut tui, size)?;
            assert_eq!(app.conversation_frame.panel_area().unwrap().width, width);
            if key == KeyCode::Esc && elapsed == 90 && width == 20 {
                let divider = app.conversation_frame.divider_area().unwrap();
                for kind in [
                    crossterm::event::MouseEventKind::Moved,
                    crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                ] {
                    let event = TuiEvent::Mouse(crossterm::event::MouseEvent {
                        kind,
                        column: divider.x,
                        row: divider.y,
                        modifiers: KeyModifiers::NONE,
                    });
                    Box::pin(app.handle_tui_event(&mut tui, &mut server, event)).await?;
                    assert!(tui.link_hover.shape == crate::tui::PointerShape::Default);
                    assert!(app.divider_drag.is_none());
                    assert_eq!(
                        app.chooser_focus(),
                        Some(crate::app::sidebar::PaneFocus::Sidebar)
                    );
                }
            }
        }
        if key == KeyCode::Esc {
            let frame = super::side_frame(&mut app, &mut tui, size)?;
            insta::assert_snapshot!("sidebar_new_chat", frame);
            let mut destinations = Vec::new();
            for direction in ['h', 'l'] {
                Box::pin(press(&mut app, &mut tui, &mut server, ctrl('x'))).await?;
                tokio::time::advance(crate::keymap::CHORD_REVEAL_DELAY).await;
                let frame = super::side_frame(
                    &mut app,
                    &mut tui,
                    ratatui::layout::Size::new(size.width, /*height*/ 24),
                )?;
                let labels = ["Pane left", "Pane right", "Previous tab", "Next tab"]
                    .into_iter()
                    .filter(|label| frame.contains(*label))
                    .collect::<Vec<_>>()
                    .join(", ");
                destinations.push(labels);
                Box::pin(press(
                    &mut app,
                    &mut tui,
                    &mut server,
                    KeyCode::Char(direction).into(),
                ))
                .await?;
            }
            insta::assert_snapshot!(destinations.join("\n"), @"
            Pane left
            Pane right
            ");
            super::side_frame(&mut app, &mut tui, size)?;
            app.begin_pane_resize(&mut tui)?;
            let resizing = super::side_frame(&mut app, &mut tui, size)?;
            let footer = resizing.lines().last().unwrap().split_once('│').unwrap().1;
            insta::assert_snapshot!(footer.trim(), @"←/→ resize · Enter/Esc done");
            Box::pin(press(
                &mut app,
                &mut tui,
                &mut server,
                KeyCode::Enter.into(),
            ))
            .await?;
            for stroke in [
                ctrl('x'),
                KeyCode::Char('c').into(),
                KeyEvent::new_with_kind(
                    KeyCode::Char('c'),
                    KeyModifiers::NONE,
                    KeyEventKind::Repeat,
                ),
                KeyCode::Char('c').into(),
                KeyCode::Char('!').into(),
                KeyCode::Left.into(), // Flush buffered typing before the focus change.
            ] {
                Box::pin(press(&mut app, &mut tui, &mut server, stroke)).await?;
            }
            assert!(super::side_frame(&mut app, &mut tui, size)?.contains("Open in sidebar"));
            app.keymap = RuntimeKeymap::for_session(
                &toml::from_str("[global]\nresize_panes = ['8','f12 r']")?,
                /*workspace*/ true,
            )
            .unwrap();
            let narrow = ratatui::layout::Size::new(/*width*/ 80, /*height*/ 12);
            // Navigation can request a fresh backend sample between keystrokes.
            tui.terminal = terminal_at(narrow);
            super::side_frame(&mut app, &mut tui, narrow)?;
            assert!(app.conversation_frame.panel_area().is_none());
            let prefix = KeyEvent::from(KeyCode::F(12));
            assert_eq!(app.route_key_chord_event(&mut tui, prefix), Some(prefix));
            for code in [KeyCode::End, KeyCode::Char('8'), KeyCode::End] {
                Box::pin(press(&mut app, &mut tui, &mut server, code.into())).await?;
            }
            assert_eq!(
                app.chat_widget.composer_text_with_pending(),
                "parent draft!8"
            );
            assert!(!app.key_chord_matcher.is_pending());
            app.chat_widget.apply_external_edit("parent draft!".into());
            super::enable_side_retention(&mut app)?;
            tui.terminal = terminal_at(size);
            super::side_frame(&mut app, &mut tui, size)?;
            for stroke in open_chooser {
                Box::pin(press(&mut app, &mut tui, &mut server, stroke)).await?;
            }
        }
        let strokes = if key == KeyCode::Esc {
            &[KeyCode::Esc][..]
        } else {
            &[KeyCode::F(5), KeyCode::Char('g')]
        };
        for stroke in strokes {
            Box::pin(press(&mut app, &mut tui, &mut server, (*stroke).into())).await?;
        }
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "parent draft!"
        );
        let dispatched = std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::StartSide { parent_thread_id, .. } if parent_thread_id == parent));
        assert_eq!(dispatched, key == KeyCode::Enter);
        if key == KeyCode::Esc {
            super::side_frame(&mut app, &mut tui, size)?;
            tokio::time::advance(std::time::Duration::from_millis(90)).await;
            super::side_frame(&mut app, &mut tui, size)?;
            assert_eq!(app.conversation_frame.panel_area().unwrap().width, 20);
        }
    }
    let first_prompt = crate::chatwidget::UserMessage {
        remote_image_urls: vec!["https://example.com/image.png".into()],
        .."first prompt".into()
    };
    let sibling = ThreadId::new();
    app.sidebar_mut().chat_ready(sibling);
    app.threads
        .side_threads
        .insert(sibling, crate::app::side::SideThreadState::new(parent));
    let request = uuid::Uuid::new_v4();
    app.sidebar_mut().creation = Some(crate::app::sidebar::SideCreation {
        saved: None,
        owner: server.backend_id(),
        state: crate::app::sidebar::CreationState::Waiting {
            request,
            started: std::time::Instant::now(),
        },
        message: Some(first_prompt),
    });
    app.finish_side_creation(
        &mut tui,
        &mut server,
        parent,
        request,
        Err("The side conversation could not be prepared.".into()),
    )
    .await;
    app.sidebar_mut().show(
        crate::app::sidebar::SidebarContent::Chooser,
        crate::app::sidebar::PaneFocus::Main,
    );
    app.handle_start_side(
        &mut tui,
        &mut server,
        parent,
        Some("second prompt".into()),
        crate::app_event::SideStartMode::New,
    )
    .await?;
    let narrow = super::side_frame(&mut app, &mut tui, ratatui::layout::Size::new(30, 8))?;
    insta::assert_snapshot!("sidebar_failed_creation", narrow);
    super::side_frame(&mut app, &mut tui, size)?;
    app.begin_pane_resize(&mut tui)?;
    assert!(app.pane_resize.is_some());
    let resizing = super::side_frame(&mut app, &mut tui, size)?;
    let hints: Vec<_> = resizing
        .lines()
        .filter_map(|row| row.split_once('│'))
        .map(|(_, sidebar)| sidebar.trim())
        .filter(|row| !row.is_empty())
        .collect();
    insta::assert_snapshot!(hints.join("\n"), @"The side conversation could not be
prepared.
←/→ resize · Enter/Esc done");
    Box::pin(press(
        &mut app,
        &mut tui,
        &mut server,
        KeyCode::Enter.into(),
    ))
    .await?;
    assert!(app.sidebar().unwrap().creation.is_some());
    Box::pin(press(&mut app, &mut tui, &mut server, KeyCode::Esc.into())).await?;
    assert!(
        super::side_frame(&mut app, &mut tui, ratatui::layout::Size::new(30, 8))?
            .contains("Open in sidebar")
    );
    let draft = app.chat_widget.composer_draft_snapshot();
    assert!(draft.remote_image_urls.is_empty());
    insta::assert_snapshot!(draft.text, @"second prompt
parent draft!");
    // Page navigation uses the whole chooser viewport and clamps at both ends.
    let pane = app.sidebar_mut();
    for _ in 0..4 {
        pane.chat_ready(ThreadId::new());
    }
    pane.show(
        crate::app::sidebar::SidebarContent::Chooser,
        crate::app::sidebar::PaneFocus::Sidebar,
    );
    pane.choice = 2;
    let id = pane.chat_tabs().choice(/*index*/ 2).unwrap();
    pane.latest_prompts.insert(id, "Latest request".into());
    let two_rows = ratatui::layout::Size::new(/*width*/ 120, /*height*/ 12);
    tui.terminal = terminal_at(two_rows);
    super::side_frame(&mut app, &mut tui, two_rows)?;
    for (key, expected) in [
        (KeyCode::PageDown, 5),
        (KeyCode::PageDown, 5),
        (KeyCode::PageUp, 0),
        (KeyCode::PageUp, 0),
    ] {
        Box::pin(press(&mut app, &mut tui, &mut server, key.into())).await?;
        assert_eq!(app.sidebar().unwrap().choice, expected);
    }
    Box::pin(press(&mut app, &mut tui, &mut server, ctrl('c'))).await?;
    assert_eq!(app.chooser_focus(), None);
    assert_eq!(app.chat_widget.composer_text_with_pending(), draft.text);
    tokio::time::resume();
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn key_capture_rejects_unusable_list_shortcuts_through_app() -> Result<()> {
    let (mut app, mut rx, _op_rx) = make_test_app_with_channels().await;
    let mut app_server = start_config_write_test_app_server(&app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    for (key, warning) in [
        (RUSSIAN_CTRL_C, "Ctrl+C, which exits list pickers"),
        (KeyCode::Char('\u{200b}').into(), "Only printable keys"),
        (KeyCode::Char('\u{202e}').into(), "Only printable keys"),
    ] {
        app.thread_views
            .current_mut()
            .chat_widget
            .open_keymap_capture(
                "list".into(),
                "move_down".into(),
                crate::app_event::KeymapEditIntent::ReplaceAll,
                crate::app_event::KeymapCaptureMode::SingleKey,
                &app.keymap,
            );
        press(&mut app, &mut tui, &mut app_server, key).await?;
        assert!(rx.try_recv().is_err(), "invalid shortcut must not be saved");
        assert!(!app.chat_widget.no_modal_or_popup_active());
        assert!(render_bottom_popup(&app.chat_widget, /*width*/ 100).contains(warning));
        press(
            &mut app,
            &mut tui,
            &mut app_server,
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::ALT),
        )
        .await?;
        let AppEvent::KeymapCaptured {
            context,
            action,
            key,
            ..
        } = rx.try_recv()?
        else {
            panic!("expected the replacement shortcut");
        };
        assert_eq!(
            (context.as_str(), action.as_str(), key.as_str()),
            ("list", "move_down", "alt-j")
        );
        assert!(app.chat_widget.no_modal_or_popup_active());
    }
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn key_capture_receives_voice_shortcut_and_chord_prefix() -> Result<()> {
    let (mut app, mut rx, _op_rx) = super::make_test_app_with_channels().await;
    let mut app_server = start_config_write_test_app_server(&app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    super::enable_side_retention(&mut app)?;
    tui.set_owned_screen(/*owned*/ true)?;
    let parent = ThreadId::new();
    app.bind_thread_view(Some(parent));
    let child = ThreadId::new();
    app.threads
        .side_threads
        .insert(child, super::SideThreadState::new(parent));
    let f8 = KeyCode::F(8).into();
    let f12 = KeyCode::F(12).into();
    for (config, key, expected) in [
        ("", RUSSIAN_CTRL_C, "ctrl-с"),
        ("", RUSSIAN_CTRL_D, "ctrl-в"),
        ("", f8, "f8"),
        ("[chat]\ntoggle_voice = 'f8 v'", f8, "f8"),
        ("[global]\nhide_pane = 'f12'", f12, "f12"),
        ("[global]\nhide_all_sidebars = 'f12 o'", f12, "f12"),
        ("[global]\nfocus_main_composer = 'f12'", f12, "f12"),
        ("[global]\nfocus_sidebar_content = 'f12 s'", f12, "f12"),
        ("[global]\nfocus_pane_left = 'f12 h'", f12, "f12"),
        ("[global]\nfocus_pane_right = 'f12 l'", f12, "f12"),
    ] {
        app.keymap =
            RuntimeKeymap::for_session(&toml::from_str(config)?, /*workspace*/ true).unwrap();
        app.thread_views
            .current_mut()
            .chat_widget
            .open_keymap_capture(
                "composer".into(),
                "submit".into(),
                crate::app_event::KeymapEditIntent::ReplaceAll,
                crate::app_event::KeymapCaptureMode::SingleKey,
                &app.keymap,
            );
        press(&mut app, &mut tui, &mut app_server, key).await?;
        assert!(
            matches!(rx.try_recv()?, crate::app_event::AppEvent::KeymapCaptured { key: captured, .. } if captured == expected)
        );
    }
    // A printable remap belongs to the composer unless this session and thread own a pane.
    app.keymap = RuntimeKeymap::for_session(
        &toml::from_str("[global]\nhide_pane = '%'")?,
        /*workspace*/ true,
    )
    .unwrap();
    for (thread, enabled, owned, offline, draft) in [
        (parent, true, true, false, ""),
        (ThreadId::new(), true, true, false, "%"),
        (parent, false, true, false, "%"),
        (parent, true, false, false, "%"),
        (parent, true, true, true, "%"),
    ] {
        app.bind_thread_view(Some(thread));
        app.config
            .features
            .set_enabled(codex_features::Feature::TuiWorkspace, enabled)?;
        tui.set_owned_screen(owned)?;
        app.reconnect.offline = offline;
        app.chat_widget.apply_external_edit(String::new());
        for key in [KeyCode::Char('%'), KeyCode::Right] {
            press(&mut app, &mut tui, &mut app_server, key.into()).await?;
        }
        assert_eq!(app.chat_widget.composer_text_with_pending(), draft);
    }

    // Offline, the same printable binding focuses the local composer but cannot switch threads.
    let mut stopped = app_server.request_view();
    app_server.shutdown().await?;
    app.local_settings.tui.keymap = toml::from_str("[global]\nfocus_main_composer = '%'")?;
    super::enable_side_retention(&mut app)?;
    app.bind_thread_view(Some(ThreadId::new()));
    app.reconnect.offline = true;
    app.chat_widget.apply_external_edit("draft".into());
    app.transcript_view.begin_search();
    for key in [KeyCode::Char('%'), KeyCode::Char('!'), KeyCode::Right] {
        press(&mut app, &mut tui, &mut stopped, key.into()).await?;
    }
    assert!(!app.transcript_view.has_active_interaction());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "draft!");
    app.bind_thread_view(Some(child));
    for key in [KeyCode::Char('%'), KeyCode::Right] {
        press(&mut app, &mut tui, &mut stopped, key.into()).await?;
    }
    assert_eq!(app.chat_widget.composer_text_with_pending(), "draft!%");
    // Bare letters and arrows still edit the draft.
    for key in [
        KeyCode::Char('h'),
        KeyCode::Left,
        KeyCode::Char('l'),
        KeyCode::Right,
        KeyCode::Char('!'),
        KeyCode::Right,
    ] {
        press(&mut app, &mut tui, &mut stopped, key.into()).await?;
    }
    assert_eq!(app.chat_widget.composer_text_with_pending(), "draft!%lh!");
    Ok(())
}
