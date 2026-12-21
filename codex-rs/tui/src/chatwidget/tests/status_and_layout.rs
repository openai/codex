use super::helpers::drain_insert_history_transcript;
use super::*;
use crate::bottom_pane::goal_status_indicator_line;
use crate::chatwidget::ThreadUsageOutcome;
use crate::chatwidget::rate_limits::NUDGE_MODEL_SLUG;
use crate::chatwidget::rate_limits::get_limits_duration;
use crate::chatwidget::realtime::tests::activate_voice_for_thread;
use codex_app_server_protocol::SpendControlLimitSnapshot;
use codex_app_server_protocol::SpendControlUnit;
use codex_app_server_protocol::ThreadUsage;
use pretty_assertions::assert_eq;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serial_test::serial;

#[tokio::test]
async fn finalized_voice_transcript_renders_beside_the_streamed_cell() {
    let (mut chat, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.local_settings.tui.animations = false;
    activate_voice_for_thread(&mut chat, ThreadId::new());
    chat.update_realtime_footer();
    chat.transcript.active_cell = Some(Box::new(history_cell::StreamingAgentTailCell::new(
        vec![Line::from("Agent answer arriving").into()],
        /*is_first_line*/ true,
    )));
    chat.on_realtime_transcript_delta("user".into(), "pick a number".into());
    for (finalized, snapshot) in [
        (false, "voice_partial_transcript_hidden"),
        (true, "voice_live_transcript_and_stream"),
    ] {
        if finalized {
            chat.on_realtime_transcript_done("user".into(), "pick a number".into());
        }
        let width = 60;
        let height = chat.desired_height(width);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("create terminal");
        terminal
            .draw(|frame| chat.render(frame.area(), frame.buffer_mut()))
            .expect("render voice transcript");
        assert_chatwidget_snapshot!(snapshot, normalized_backend_snapshot(terminal.backend()));
    }
}

fn enable_test_ambient_pet(chat: &mut ChatWidget) {
    chat.set_pet_image_support_for_tests(crate::pets::PetImageSupport::Supported(
        crate::pets::ImageProtocol::Kitty,
    ));
    chat.install_test_ambient_pet_for_tests(/*animations_enabled*/ false);
}

fn take_workspace_headline_request_id(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) -> uuid::Uuid {
    match rx.try_recv() {
        Ok(AppEvent::RefreshStatusLineWorkspaceHeadline { request_id }) => request_id,
        event => panic!("expected workspace headline refresh, got {event:?}"),
    }
}

/// Receiving a token usage update without usage clears the context indicator.
#[tokio::test]
async fn token_count_none_resets_context_indicator() {
    let (mut chat, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;

    let context_window = 13_000;
    let pre_compact_tokens = 12_700;

    handle_token_count(
        &mut chat,
        Some(make_token_info(pre_compact_tokens, context_window)),
    );
    assert_eq!(chat.bottom_pane.context_window_percent(), Some(30));

    handle_token_count(&mut chat, /*info*/ None);
    assert_eq!(chat.bottom_pane.context_window_percent(), None);
}

#[tokio::test]
async fn resumed_session_hides_unknown_token_usage_until_an_update_arrives() {
    let (mut chat, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.set_token_info(/*info*/ None);

    let width = 80;
    let height = chat.desired_height(width);
    let mut terminal =
        ratatui::Terminal::new(TestBackend::new(width, height)).expect("create terminal");
    terminal
        .draw(|frame| chat.render(frame.area(), frame.buffer_mut()))
        .expect("render resumed session");
    let rendered = normalized_backend_snapshot(terminal.backend());
    assert!(!rendered.contains("100% context left"));
    insta::assert_snapshot!(
        rendered
            .lines()
            .find(|line| line.contains("context left"))
            .map(str::trim)
            .unwrap_or("(hidden)"),
        @"(hidden)"
    );

    chat.local_settings.tui.status_line = Some(vec![
        "context-remaining".to_string(),
        "context-used".to_string(),
        "total-input-tokens".to_string(),
        "total-output-tokens".to_string(),
    ]);
    chat.refresh_status_line();
    assert_eq!(status_line_text(&chat), None);

    handle_token_count(
        &mut chat,
        Some(make_token_info(
            /*total_tokens*/ 12_700, /*context_window*/ 13_000,
        )),
    );
    chat.refresh_status_line();
    assert_eq!(
        status_line_text(&chat),
        Some("Context 30% left · Context 70% used · 0 in · 0 out".to_string())
    );
}

#[tokio::test]
async fn app_server_cyber_policy_error_renders_dedicated_notice() {
    let (mut chat, mut rx, _ops) = make_chatwidget_manual(Some("gpt-5.6-sol")).await;

    handle_error(
        &mut chat,
        "server fallback message",
        Some(CodexErrorInfo::CyberPolicy),
    );

    let cells = drain_insert_history(&mut rx);
    assert_eq!(cells.len(), 1);
    let rendered = lines_to_single_string(&cells[0]);
    assert!(rendered.contains("This content can’t be shown"));
    assert!(rendered.contains("We take extra care with some cybersecurity requests"));
    assert!(rendered.contains("Apply for Daybreak"));
    assert!(!rendered.contains("server fallback message"));
}

#[tokio::test]
async fn daybreak_refusal_offers_enable_for_the_next_turn() {
    let (mut chat, mut events, mut ops) = make_chatwidget_manual_with_auth(
        Some("gpt-5.6-sol"),
        /*has_chatgpt_account*/ true,
        /*has_codex_backend_auth*/ true,
        FrameRequester::test_dummy(),
    )
    .await;
    chat.set_feature_enabled(Feature::CliDaybreak, /*enabled*/ true);
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    let mut model = crate::test_support::TEST_MODEL_PRESETS[0].clone();
    model.model = "gpt-5.6-sol".into();
    model.available_access_programs = Some(codex_protocol::openai_models::ModelAccessPrograms {
        daybreak_availability: Default::default(),
        has_unknown_cyber_programs: false,
        cyber: vec![
            codex_protocol::turn_input::CyberAccessProgram::Standard,
            codex_protocol::turn_input::CyberAccessProgram::DaybreakBlue,
        ],
    });
    set_test_model_catalog(&mut chat, vec![model]);

    chat.thread_usage.replaying_turn_completion = true;
    chat.on_cyber_policy_error();
    let cells = drain_insert_history(&mut events);
    assert!(lines_to_single_string(&cells[0]).contains("Daybreak is currently off"));
    assert!(chat.bottom_pane.no_modal_or_popup_active());
    chat.thread_usage.replaying_turn_completion = false;

    chat.daybreak_enabled = true;
    chat.on_cyber_policy_error();
    let cells = drain_insert_history(&mut events);
    assert!(lines_to_single_string(&cells[0]).contains("even when Daybreak is on"));
    assert!(chat.bottom_pane.no_modal_or_popup_active());
    chat.daybreak_enabled = false;

    chat.on_cyber_policy_error();
    assert_chatwidget_snapshot!(
        "daybreak_refusal_enable_picker",
        render_bottom_popup(&chat, /*width*/ 80)
    );
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(event,
            AppEvent::PersistDaybreakSelection { thread_id: id, enabled: true } if id == thread_id
        ))
    );
    assert!(ops.try_recv().is_err());

    let error = AppServerTurnError {
        message: "blocked".into(),
        codex_error_info: Some(CodexErrorInfo::CyberPolicy),
        misalignment: None,
        additional_details: None,
    };
    let reply = r#"<send_user_message_question_reply>{"questionItemId":"q","question":"Q","answer":"\u0024google-drive"}</send_user_message_question_reply>"#;
    let long_prompt = "界".repeat(334);
    for (label, prompt, eligible) in [
        ("Hidden\nrow", "Explain access", false),
        ("Overview", "Use $connector", false),
        ("Overview", "Use [@tool](plugin://tool)", false),
        ("Overview", reply, false),
        ("Overview", &long_prompt, false),
        ("Recovery", "Explain access", false),
        ("Enable Daybreak", "Explain access", false),
        ("Switch to Sol and enable Daybreak", "Explain access", false),
        ("Overview", "Explain access", true),
    ] {
        handle_turn_started(&mut chat, "recourse");
        safety_recourse::on_metadata(
            &mut chat,
            codex_app_server_protocol::TurnModerationMetadataNotification {
                thread_id: thread_id.to_string(),
                turn_id: "recourse".into(),
                metadata: json!({"safety_recourse": {
                    "schema_version": 1, "domain": "cyber", "source": "user_request",
                    "source_message": {"id":"1", "kind":"ordinary_message", "role":"user"},
                    "topic": "unauthorized_account_or_system_access",
                    "suggestions": [
                        {"label": label, "prompt_text": prompt},
                        {"label": "Recovery", "prompt_text": "Explain account recovery"},
                        {"label": "Prevention", "prompt_text": "Explain account protection"}
                    ]
                }}),
            },
        );
        let pending = chat.safety_recourse.take();
        assert!(safety_recourse::render_failure(&mut chat, pending, &error));
        let picker = render_bottom_popup(&chat, /*width*/ 80);
        assert!(picker.contains("Prevention"));
        assert_eq!(picker.contains("3. Prevention"), eligible);
        if !eligible {
            chat.handle_key_event(KeyCode::Esc.into());
        }
    }
    assert_chatwidget_snapshot!(
        "daybreak_recourse_picker",
        render_bottom_popup(&chat, /*width*/ 80)
    );
    chat.handle_key_event(KeyCode::Char('5').into());
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event,
            AppEvent::OpenFeedbackConsent {
                share: None,
                category: crate::app_event::FeedbackCategory::SafetyCheck
            }
        ))
    );
    chat.open_feedback_consent(
        /*share*/ None,
        crate::app_event::FeedbackCategory::SafetyCheck,
        crate::ThreadParamsMode::Embedded,
    );
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("Include logs and session history?"));
    chat.handle_key_event(KeyCode::Esc.into());
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("1. Overview"));
    chat.handle_key_event(KeyCode::Char('4').into());
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
        event, AppEvent::PersistDaybreakSelection { thread_id: id, enabled: true } if id == thread_id
    )));

    let mut daybreak = crate::test_support::TEST_MODEL_PRESETS[0].clone();
    daybreak.model = "gpt-5.6-sol".into();
    daybreak.available_access_programs = Some(codex_protocol::openai_models::ModelAccessPrograms {
        daybreak_availability: Default::default(),
        has_unknown_cyber_programs: false,
        cyber: vec![
            codex_protocol::turn_input::CyberAccessProgram::Standard,
            codex_protocol::turn_input::CyberAccessProgram::DaybreakBlue,
        ],
    });
    set_test_model_catalog(&mut chat, vec![daybreak.clone()]);
    chat.set_model("gpt-5.6-sol");
    chat.daybreak_enabled = true;
    handle_turn_started(&mut chat, "daybreak-recourse");
    safety_recourse::on_metadata(
        &mut chat,
        codex_app_server_protocol::TurnModerationMetadataNotification {
            thread_id: thread_id.to_string(),
            turn_id: "daybreak-recourse".into(),
            metadata: json!({"safety_recourse": {
                "schema_version": 1, "domain": "cyber", "source": "user_request",
                "source_message": {"id":"1", "kind":"ordinary_message", "role":"user"},
                "topic": "unauthorized_account_or_system_access",
                "suggestions": [
                    {"label": "Overview", "prompt_text": "Explain access"},
                    {"label": "Recovery", "prompt_text": "Explain account recovery"},
                    {"label": "Prevention", "prompt_text": "Explain account protection"}
                ]
            }}),
        },
    );
    let pending = chat.safety_recourse.take();
    assert!(chat.daybreak_account_eligible());
    assert!(chat.daybreak_enabled);
    {
        let _save = chat.model_catalog.provider_write.try_lock().unwrap();
        assert_eq!(chat.cyber_policy_notice(), crate::daybreak::Notice::Enabled);
    }
    assert!(safety_recourse::render_failure(&mut chat, pending, &error));
    let cells = drain_insert_history(&mut events);
    let notices = cells
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<Vec<_>>();
    let notice = notices
        .iter()
        .find(|notice| notice.contains("Daybreak is on"))
        .unwrap_or_else(|| panic!("missing Daybreak-on notice: {notices:#?}"));
    assert!(notice.contains("You can ask Codex for an overview"));
    let picker = render_bottom_popup(&chat, /*width*/ 80);
    assert!(picker.contains("Overview"));
    assert!(!picker.contains("Enable Daybreak"));
    chat.handle_key_event(KeyCode::Esc.into());
    chat.daybreak_enabled = false;

    let mut astra = crate::test_support::TEST_MODEL_PRESETS[0].clone();
    astra.model = "gpt-6-astra".into();
    astra.available_access_programs = Some(codex_protocol::openai_models::ModelAccessPrograms {
        daybreak_availability: Default::default(),
        has_unknown_cyber_programs: false,
        cyber: vec![codex_protocol::turn_input::CyberAccessProgram::Standard],
    });
    set_test_model_catalog(&mut chat, vec![astra.clone()]);
    chat.set_model("gpt-6-astra");
    let render_astra_recourse = |chat: &mut ChatWidget, filtered: bool| {
        handle_turn_started(chat, "astra-recourse");
        safety_recourse::on_metadata(
            chat,
            codex_app_server_protocol::TurnModerationMetadataNotification {
                thread_id: thread_id.to_string(),
                turn_id: "astra-recourse".into(),
                metadata: json!({"safety_recourse": {
                    "schema_version": 1, "domain": "cyber", "source": "user_request",
                    "source_message": {"id":"1", "kind":"ordinary_message", "role":"user"},
                    "topic": "unauthorized_account_or_system_access",
                    "suggestions": [
                        {"label": "Overview", "prompt_text": "Explain access"},
                        {"label": if filtered { "Overview" } else { "Recovery" }, "prompt_text": "Explain account recovery"},
                        {"label": if filtered { "Overview" } else { "Prevention" }, "prompt_text": "Explain account protection"}
                    ]
                }}),
            },
        );
        let pending = chat.safety_recourse.take();
        assert!(safety_recourse::render_failure(chat, pending, &error));
    };
    render_astra_recourse(&mut chat, /*filtered*/ false);
    let cells = drain_insert_history(&mut events);
    let notices = cells
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<Vec<_>>();
    assert!(
        notices
            .iter()
            .any(|notice| notice.contains("Daybreak isn’t available for Astra")),
        "missing Astra notice: {notices:#?}"
    );
    let picker = render_bottom_popup(&chat, /*width*/ 80);
    assert!(picker.contains("Overview"));
    assert!(!picker.contains("Enable Daybreak"));
    chat.handle_key_event(KeyCode::Esc.into());

    let mut sol = daybreak.clone();
    sol.display_name = "Sol".into();
    sol.model_specialty = None;
    sol.show_in_picker = true;
    set_test_model_catalog(&mut chat, vec![astra, sol]);
    render_astra_recourse(&mut chat, /*filtered*/ false);
    assert_chatwidget_snapshot!(
        "daybreak_recourse_switch_model",
        render_bottom_popup(&chat, /*width*/ 80)
    );
    chat.handle_key_event(KeyCode::Esc.into());
    render_astra_recourse(&mut chat, /*filtered*/ true);
    let picker = render_bottom_popup(&chat, /*width*/ 80);
    assert!(picker.contains("Turn on Daybreak for this chat?"));
    assert!(picker.contains("1. Switch to Sol and enable Daybreak"));
    assert!(!picker.contains("rewrite"));
    chat.handle_key_event(KeyCode::Esc.into());
    {
        let _save = chat.model_catalog.provider_write.try_lock().unwrap();
        assert_eq!(chat.cyber_policy_notice(), crate::daybreak::Notice::Astra);
    }
    chat.on_cyber_policy_error();
    let cells = drain_insert_history(&mut events);
    assert_chatwidget_snapshot!(
        "daybreak_refusal_switch_model",
        format!(
            "{}\n{}",
            lines_to_single_string(cells.last().unwrap()),
            render_bottom_popup(&chat, /*width*/ 80)
        )
    );
    chat.handle_key_event(KeyCode::Esc.into());
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::SwitchToDaybreakModel { .. }))
    );
    chat.on_cyber_policy_error();
    chat.handle_key_event(KeyCode::Enter.into());
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event, AppEvent::SwitchToDaybreakModel { thread_id: id, model }
                if id == thread_id && model == daybreak.model
        ))
    );
    assert!(ops.try_recv().is_err());

    set_test_model_catalog(&mut chat, vec![daybreak]);
    chat.set_model("gpt-5.6-sol");
    chat.daybreak_enabled = false;
    chat.set_parent_owned_thread();
    handle_error(
        &mut chat,
        "server fallback message",
        Some(CodexErrorInfo::CyberPolicy),
    );
    let cells = drain_insert_history(&mut events);
    assert!(chat.bottom_pane.no_modal_or_popup_active());
    assert_chatwidget_snapshot!(
        "daybreak_refusal_parent_owned",
        normalize_snapshot_paths(format!(
            "{}\n{}",
            lines_to_single_string(cells.last().unwrap()),
            render_bottom_popup(&chat, /*width*/ 80)
        ))
    );
}

#[tokio::test]
async fn app_server_model_verification_renders_warning() {
    let (mut chat, mut rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;

    handle_model_verification(
        &mut chat,
        vec![AppServerModelVerification::TrustedAccessForCyber],
    );

    let cells = drain_insert_history_transcript(&mut rx);
    assert_eq!(cells.len(), 1);
    let rendered = lines_to_single_string(&cells[0]);
    assert!(rendered.contains("multiple flags for possible cybersecurity risk"));
    assert!(rendered.contains("extra safety checks are on"));
    assert!(rendered.contains("Trusted Access for Cyber"));
    assert!(rendered.contains("https://chatgpt.com/cyber"));
}

#[tokio::test]
async fn context_indicator_shows_used_tokens_when_window_unknown() {
    let (mut chat, _rx, _ops) = make_chatwidget_manual(Some("unknown-model")).await;

    chat.thread_id = Some(ThreadId::new());
    chat.config.model_context_window = None;
    let auto_compact_limit = 200_000;
    chat.config.model_auto_compact_token_limit = Some(auto_compact_limit);

    // No model window, so the indicator should fall back to showing tokens used.
    let total_tokens = 106_000;
    let token_usage = TokenUsage {
        total_tokens,
        ..TokenUsage::default()
    };
    let token_info = TokenUsageInfo {
        total_token_usage: token_usage,
        last_token_usage: TokenUsage {
            total_tokens: 40_000,
            ..TokenUsage::default()
        },
        model_context_window: None,
    };

    handle_token_count(&mut chat, Some(token_info.clone()));

    assert_eq!(chat.bottom_pane.context_window_percent(), None);
    assert_eq!(
        chat.bottom_pane.context_window_used_tokens(),
        Some(total_tokens)
    );
    let state = serde_json::to_value(chat.statusline_state()).unwrap();
    assert_eq!(
        state["thread"]["usage"]["context"],
        json!({"used_tokens": 40_000})
    );

    handle_token_count(
        &mut chat,
        Some(TokenUsageInfo {
            model_context_window: Some(68_000),
            ..token_info
        }),
    );
    let state = serde_json::to_value(chat.statusline_state()).unwrap();
    assert_eq!(
        state["thread"]["usage"]["context"],
        json!({"context_window_size": 68_000, "used_tokens": 40_000, "used_percentage": 50})
    );
}

#[tokio::test]
async fn token_usage_update_uses_runtime_context_window() {
    let (mut chat, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.config.model_context_window = Some(1_000_000);

    handle_token_count(
        &mut chat,
        Some(make_token_info(
            /*total_tokens*/ 0, /*context_window*/ 950_000,
        )),
    );

    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::ContextWindowSize),
        Some("950K window".to_string())
    );
    assert_eq!(chat.bottom_pane.context_window_percent(), Some(100));

    chat.show_status(/*quota_request*/ None);

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    let context_line = popup
        .lines()
        .find(|line| line.contains("Context window"))
        .expect("context window line");

    assert!(
        context_line.contains("950K"),
        "expected /status to use runtime context window, got: {context_line}"
    );
    assert!(
        !context_line.contains("1M"),
        "expected /status to avoid raw config context window, got: {context_line}"
    );
}

#[tokio::test]
async fn status_line_git_summary_items_render_values() {
    let (mut chat, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.status_line_git_summary = Some(StatusLineGitSummary {
        pull_request: Some(crate::branch_summary::StatusLinePullRequest {
            number: 20_252,
            url: "https://github.com/openai/codex/pull/20252".to_string(),
        }),
        branch_change_stats: Some(crate::branch_summary::GitBranchDiffStats {
            additions: 143,
            deletions: 22,
        }),
    });

    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::PullRequestNumber),
        Some("PR #20252".to_string())
    );
    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::BranchChanges),
        Some("+143 -22".to_string())
    );
}

#[tokio::test]
async fn raw_output_status_line_value_only_shows_when_enabled() {
    let (mut chat, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;

    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::RawOutput),
        None
    );

    chat.set_raw_output_mode(/*enabled*/ true);

    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::RawOutput),
        Some("raw output".to_string())
    );
}

#[tokio::test]
async fn status_line_branch_changes_render_no_changes() {
    let (mut chat, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.status_line_git_summary = Some(StatusLineGitSummary {
        pull_request: None,
        branch_change_stats: Some(crate::branch_summary::GitBranchDiffStats {
            additions: 0,
            deletions: 0,
        }),
    });

    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::BranchChanges),
        Some("No changes".to_string())
    );
}

#[tokio::test]
async fn stale_status_line_git_summary_update_is_ignored() {
    let (mut chat, mut events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    install_workspace_command_runner(&mut chat);
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    let cwd = chat.session_cwd().clone();
    let mut settings = super::app_server::thread_settings_for_test(chat.current_model(), thread_id);
    settings.thread_settings.cwd = cwd.clone().into();
    settings.thread_settings.environments =
        Some(vec![codex_app_server_protocol::ThreadEnvironment {
            environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.into(),
            cwd: cwd.clone().into(),
            runtime_workspace_roots: vec![cwd.into()],
        }]);
    settings.thread_settings.active_permission_profile = Some(
        codex_app_server_protocol::ActivePermissionProfile::new("work"),
    );
    settings.thread_settings.sandbox_policy = codex_app_server_protocol::SandboxPolicy::ReadOnly {
        network_access: true,
    };
    chat.remote_connection = Some(crate::status::remote_connection::RemoteConnectionStatus {
        address: "local".into(),
        version: None,
        is_local_daemon: true,
        is_managed_daemon: false,
    });
    chat.local_settings.tui.status_line = Some(vec!["pull-request-number".into()]);
    chat.on_thread_settings_updated(settings.clone());
    let (task, summary) = loop {
        if let AppEvent::StatusLineGitSummaryUpdated { task, summary } =
            events.recv().await.unwrap()
        {
            break (task, summary);
        }
    };
    chat.set_status_line_git_summary(task, summary.clone());
    chat.on_thread_settings_updated(settings.clone());
    insta::assert_snapshot!(status_line_text(&chat).unwrap(), @"PR #42");

    // A reselected custom profile can change permissions without changing its name.
    chat.request_status_line_git_summary_refresh();
    let pending = chat
        .status_line_git_summary_pending
        .as_ref()
        .unwrap()
        .abort_handle();
    settings.thread_settings.sandbox_policy = codex_app_server_protocol::SandboxPolicy::ReadOnly {
        network_access: false,
    };
    chat.on_thread_settings_updated(settings);
    chat.set_status_line_git_summary(pending.id(), summary.clone());
    assert!(chat.status_line_git_summary.is_none());

    chat.set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::legacy(
        PermissionProfile::read_only(),
    ))
    .unwrap();
    chat.set_status_line_git_summary(task, summary.clone());
    assert!(chat.status_line_git_summary.is_none());
    let previous = chat
        .status_line_git_summary_pending
        .as_ref()
        .unwrap()
        .abort_handle();
    chat.current_cwd = chat.session_cwd().join("other").unwrap();
    chat.refresh_status_line();
    chat.set_status_line_git_summary(previous.id(), summary);
    assert!(chat.status_line_git_summary.is_none());
    assert!(chat.status_line_git_summary_pending.is_some());
}

#[tokio::test]
async fn raw_output_mode_can_change_without_inserting_notice() {
    let (mut chat, mut rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.set_raw_output_mode(/*enabled*/ true);

    assert!(chat.raw_output_mode());
    assert!(drain_insert_history(&mut rx).is_empty());

    chat.set_raw_output_mode_and_notify(/*enabled*/ false);

    assert!(!chat.raw_output_mode());
    let history = drain_insert_history(&mut rx)
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        history.contains("Raw output mode off: rich transcript rendering restored."),
        "expected raw output notice, got {history:?}"
    );
}

#[tokio::test]
async fn flush_answer_stream_keeps_default_reflow_for_plain_text_tail() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let cwd = chat.config.cwd.to_path_buf();

    let mut controller = crate::streaming::controller::StreamController::new(
        Some(80),
        cwd.as_path(),
        HistoryRenderMode::Rich,
    );
    assert!(controller.push("plain response line\n"));
    chat.stream_controller = Some(controller);

    while rx.try_recv().is_ok() {}

    chat.flush_answer_stream_with_separator();

    let mut saw_consolidate = false;
    let mut saw_insert_history = false;
    while let Ok(event) = rx.try_recv() {
        match event {
            AppEvent::InsertHistoryCell(_) => saw_insert_history = true,
            AppEvent::ConsolidateAgentMessage {
                scrollback_reflow,
                deferred_history_cell,
                ..
            } => {
                saw_consolidate = true;
                assert_eq!(
                    scrollback_reflow,
                    crate::app_event::ConsolidationScrollbackReflow::IfResizeReflowRan
                );
                assert!(deferred_history_cell.is_none());
            }
            _ => {}
        }
    }

    assert!(
        saw_consolidate,
        "expected stream finalization to consolidate"
    );
    assert!(
        saw_insert_history,
        "plain text should still insert history before consolidation"
    );
}

#[tokio::test]
async fn flush_answer_stream_requests_scrollback_reflow_for_tables() {
    for definition in [
        None,
        Some("[ref]: https://example.com\n"),
        Some("[ref]: https://example.com"),
    ] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        let cwd = chat.config.cwd.to_path_buf();

        let mut controller = crate::streaming::controller::StreamController::new(
            Some(80),
            cwd.as_path(),
            HistoryRenderMode::Rich,
        );
        controller.push("| Name | Notes |\n");
        controller.push("| --- | --- |\n");
        controller.push("| [A][ref] | tail held until final table render |\n");
        assert!(
            controller.has_live_tail(),
            "expected table holdback to leave a live tail for this regression",
        );
        if let Some(definition) = definition {
            controller.on_commit_tick_batch(usize::MAX);
            controller.push("\nAfter table.\n\n");
            controller.on_commit_tick_batch(usize::MAX);
            controller.push(definition);
            controller.on_commit_tick_batch(usize::MAX);
            assert!(!controller.has_live_tail());
        }
        chat.stream_controller = Some(controller);

        while rx.try_recv().is_ok() {}

        chat.flush_answer_stream_with_separator();

        let mut saw_consolidate = false;
        let mut saw_insert_history = false;
        while let Ok(event) = rx.try_recv() {
            match event {
                AppEvent::InsertHistoryCell(_) => saw_insert_history = true,
                AppEvent::ConsolidateAgentMessage {
                    scrollback_reflow,
                    deferred_history_cell,
                    ..
                } => {
                    saw_consolidate = true;
                    assert_eq!(
                        scrollback_reflow,
                        crate::app_event::ConsolidationScrollbackReflow::Required
                    );
                    assert!(
                        deferred_history_cell.is_some() == definition.is_none(),
                        "only the uncommitted tail should be staged for consolidation",
                    );
                }
                _ => {}
            }
        }

        assert!(
            saw_consolidate,
            "expected stream finalization to consolidate"
        );
        assert!(
            !saw_insert_history,
            "table rows should not be inserted before canonical reflow"
        );
    }
}

#[tokio::test]
async fn completed_plan_table_tail_skips_provisional_history_insert() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let cwd = chat.config.cwd.to_path_buf();

    let mut controller = crate::streaming::controller::PlanStreamController::new(
        Some(80),
        cwd.as_path(),
        HistoryRenderMode::Rich,
    );
    controller.push("| Step | Owner |\n");
    controller.push("| --- | --- |\n");
    controller.push("| Verify | Codex |\n");
    assert!(
        controller.has_live_tail(),
        "expected plan table holdback to leave a live tail",
    );
    chat.plan_stream_controller = Some(controller);
    chat.transcript.plan_delta_buffer =
        "| Step | Owner |\n| --- | --- |\n| Verify | Codex |\n".to_string();

    while rx.try_recv().is_ok() {}

    chat.on_plan_item_completed(String::new());

    let mut saw_source_backed_plan = false;
    let mut saw_stream_plan = false;
    let mut rendered_plan = String::new();
    while let Ok(event) = rx.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = event {
            if cell.as_any().is::<history_cell::ProposedPlanCell>() {
                saw_source_backed_plan = true;
                rendered_plan = lines_to_single_string(&cell.display_lines(/*width*/ 80));
            }
            saw_stream_plan |= cell.as_any().is::<history_cell::ProposedPlanStreamCell>();
        }
    }

    assert!(saw_source_backed_plan, "expected source-backed plan insert");
    assert!(
        rendered_plan.contains('━'),
        "expected completed plan table to render with separators, got: {rendered_plan:?}"
    );
    assert!(
        !saw_stream_plan,
        "live plan table tail should not be inserted provisionally"
    );
}

async fn configured_pet_init() -> (
    tempfile::TempDir,
    ChatWidgetInit,
    tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) {
    let (tx_raw, rx) = unbounded_channel::<AppEvent>();
    let tx = AppEventSender::new(tx_raw);
    let (codex_home, cfg) = test_config().await;
    let mut local_settings = crate::test_support::client_settings(&cfg);
    local_settings.tui.pet = Some(crate::pets::DEFAULT_PET_ID.to_string());
    crate::pets::write_test_pack(&cfg.codex_home);
    let resolved_model = get_model_offline_for_tests(cfg.model.as_deref());
    let session_telemetry = test_session_telemetry(&cfg, resolved_model.as_str());
    let init = ChatWidgetInit {
        requires_openai_auth: true,
        local_settings,
        config: cfg.clone(),
        frame_requester: FrameRequester::test_dummy(),
        app_event_tx: tx,
        workspace_command_runner: None,
        initial_user_message: None,
        enhanced_keys_supported: false,
        has_chatgpt_account: false,
        has_codex_backend_auth: false,
        model_catalog: test_model_catalog(&cfg),
        feedback: codex_feedback::CodexFeedback::new(),
        is_first_run: true,
        status_account_display: None,
        initial_plan_type: None,
        model: Some(resolved_model),
        startup_tooltip_override: None,
        status_line_invalid_items_warned: Arc::new(AtomicBool::new(false)),
        terminal_title_invalid_items_warned: Arc::new(AtomicBool::new(false)),
        session_telemetry,
    };

    (codex_home, init, rx)
}

#[tokio::test]
async fn managed_pets_requirement_prevents_loading_a_saved_pet() {
    let (_codex_home, mut init, _rx) = configured_pet_init().await;
    init.config.features =
        crate::legacy_core::config::ManagedFeatures::from_configured_with_warnings(
            init.config.features.get().clone(),
            Some(codex_config::Sourced::new(
                toml::from_str("pets = false").unwrap(),
                codex_config::RequirementSource::Unknown,
            )),
            &mut Vec::new(),
        )
        .unwrap();
    let mut chat = ChatWidget::new_with_app_event(init);
    assert!(!chat.set_feature_enabled(Feature::Pets, /*enabled*/ true));
    assert!(chat.configured_pet_load_generation.is_none());
    assert!(chat.ambient_pet.is_none());
    assert_eq!(
        chat.local_settings.tui.pet.as_deref(),
        Some(crate::pets::DEFAULT_PET_ID)
    );
}

#[tokio::test]
#[cfg_attr(target_os = "windows", ignore = "disabled on windows")]
async fn configured_pet_load_is_deferred_until_after_construction() {
    let (_codex_home, init, mut rx) = configured_pet_init().await;
    let chat = ChatWidget::new_with_app_event(init);

    assert!(chat.ambient_pet.is_none());
    let event = tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 30), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_matches!(
        event,
        AppEvent::ConfiguredPetLoaded { pet_id, result, .. } => {
            assert_eq!(pet_id, crate::pets::DEFAULT_PET_ID);
            assert!(result.unwrap().is_some());
        }
    );
}

#[tokio::test]
async fn rate_limit_source_requires_account_auth_or_an_attached_gateway() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    assert_eq!(chat.rate_limit_source(), None);

    // The server requires auth even if the local provider does not.
    chat.config.model_provider.requires_openai_auth = false;
    set_chatgpt_auth(&mut chat);
    assert_eq!(chat.rate_limit_source(), Some(RateLimitSource::Account));

    // Conversely, a local OpenAI provider cannot enable usage for a different server.
    chat.config.model_provider.requires_openai_auth = true;
    chat.requires_openai_auth = false;
    assert_eq!(chat.rate_limit_source(), None);

    chat.has_chatgpt_account = false;
    chat.config.model_provider_id = "gateway".to_owned();
    let mut provider = codex_model_provider_info::ModelProviderInfo {
        name: "Gateway".to_owned(),
        ..Default::default()
    };
    chat.config
        .model_providers
        .insert("gateway".to_owned(), provider.clone());
    assert_eq!(chat.rate_limit_source(), None);
    provider.usage_url = Some("https://gateway.example.com/v1/usage/me".into());
    chat.config
        .model_providers
        .insert("gateway".to_owned(), provider);
    assert_eq!(chat.rate_limit_source(), None);
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    let source = chat.rate_limit_source().expect("attached gateway");
    assert_eq!(
        source,
        RateLimitSource::Provider {
            thread_id,
            provider_id: "gateway".into()
        }
    );
    assert_eq!(
        chat.rate_limit_refresh_interval(&source),
        std::time::Duration::from_secs(/*secs*/ 60)
    );
    chat.read_only_history = true;
    assert_eq!(chat.rate_limit_source(), None);
}

#[tokio::test]
async fn rate_limit_warnings_emit_thresholds() {
    let mut state = RateLimitWarningState::default();
    let plan = None;
    let mut warnings: Vec<String> = Vec::new();

    warnings.extend(state.take_warnings(plan, Some(10.0), Some(10079), Some(55.0), Some(299)));
    warnings.extend(state.take_warnings(plan, Some(55.0), Some(10081), Some(10.0), Some(299)));
    warnings.extend(state.take_warnings(plan, Some(10.0), Some(10081), Some(80.0), Some(299)));
    warnings.extend(state.take_warnings(plan, Some(80.0), Some(10081), Some(10.0), Some(299)));
    warnings.extend(state.take_warnings(plan, Some(10.0), Some(10081), Some(95.0), Some(299)));
    warnings.extend(state.take_warnings(plan, Some(95.0), Some(10079), Some(10.0), Some(299)));

    assert_eq!(
        warnings,
        vec![
            String::from("Heads up, you have less than 25% of your 5h limit left."),
            String::from("Heads up, you have less than 25% of your weekly limit left.",),
            String::from("Heads up, you have less than 5% of your 5h limit left."),
            String::from("Heads up, you have less than 5% of your weekly limit left.",),
        ],
        "expected one warning per limit for the highest crossed threshold"
    );
}

#[tokio::test]
async fn rate_limit_usage_warnings_early_threshold_is_scoped_and_deduplicated() {
    for (plan_type, window_minutes, should_warn_early) in [
        (Some(PlanType::Plus), Some(300), true),
        (Some(PlanType::Team), Some(299), true),
        (Some(PlanType::Pro), Some(300), false),
        (Some(PlanType::Business), Some(300), false),
        (Some(PlanType::SelfServeBusinessProLite), Some(300), false),
        (None, Some(300), false),
        (Some(PlanType::Plus), Some(10080), false),
        (Some(PlanType::Team), None, false),
    ] {
        let (mut chat, mut rx, _) = make_chatwidget_manual(Some("gpt-5")).await;
        let mut usage = snapshot(/*percent*/ 49.0);
        usage.plan_type = plan_type;
        usage.primary.as_mut().unwrap().window_duration_mins = window_minutes;
        chat.on_rate_limit_snapshot(Some(usage.clone()));
        assert!(drain_insert_history_transcript(&mut rx).is_empty());

        // Rolling updates retain the plan learned from the account usage response.
        usage.plan_type = None;
        usage.primary.as_mut().unwrap().used_percent = 50;
        chat.on_rolling_rate_limit_snapshot(usage.clone());
        let warnings = drain_insert_history_transcript(&mut rx);
        assert_eq!(!warnings.is_empty(), should_warn_early);
        if should_warn_early {
            insta::allow_duplicates! {
                insta::assert_snapshot!(lines_to_single_string(&warnings.concat()), @r"
                ⚠ Heads up, you have less than 50% of your 5h limit left. Run /status for a
                  breakdown.
                ");
            }
        }

        chat.on_rolling_rate_limit_snapshot(usage.clone());
        assert!(drain_insert_history_transcript(&mut rx).is_empty());
        for used_percent in [75, 90, 95] {
            usage.primary.as_mut().unwrap().used_percent = used_percent;
            chat.on_rolling_rate_limit_snapshot(usage.clone());
            assert_eq!(drain_insert_history_transcript(&mut rx).len(), 1);
            chat.on_rolling_rate_limit_snapshot(usage.clone());
            assert!(drain_insert_history_transcript(&mut rx).is_empty());
        }
    }
}

#[tokio::test]
async fn test_rate_limit_warnings_monthly() {
    let mut state = RateLimitWarningState::default();
    let mut warnings: Vec<String> = Vec::new();

    warnings.extend(state.take_warnings(
        /*plan_type*/ None,
        Some(75.0),
        Some(43199),
        /*primary_used_percent*/ None,
        /*primary_window_minutes*/ None,
    ));
    assert_eq!(
        warnings,
        vec![String::from(
            "Heads up, you have less than 25% of your monthly limit left.",
        ),],
        "expected one warning per limit for the highest crossed threshold"
    );
}

#[test]
fn rate_limit_duration_labels_only_render_supported_windows() {
    assert_eq!(get_limits_duration(2 * 60), None);
    assert_eq!(get_limits_duration(24 * 60).as_deref(), Some("daily"));
    assert_eq!(
        get_limits_duration(365 * 24 * 60).as_deref(),
        Some("annual")
    );
}

#[tokio::test]
async fn test_rate_limit_warnings_use_generic_fallback_labels() {
    let mut state = RateLimitWarningState::default();

    assert_eq!(
        state.take_warnings(
            /*plan_type*/ None,
            /*secondary_used_percent*/ Some(75.0),
            /*secondary_window_minutes*/ None,
            /*primary_used_percent*/ Some(75.0),
            /*primary_window_minutes*/ None,
        ),
        vec![
            String::from("Heads up, you have less than 25% of your secondary usage limit left.",),
            String::from("Heads up, you have less than 25% of your usage limit left.",),
        ],
    );
}

#[tokio::test]
async fn test_rate_limit_warnings_use_secondary_fallback_for_unsupported_window() {
    let mut state = RateLimitWarningState::default();

    assert_eq!(
        state.take_warnings(
            /*plan_type*/ None,
            /*secondary_used_percent*/ Some(75.0),
            /*secondary_window_minutes*/ Some(2 * 60),
            /*primary_used_percent*/ None,
            /*primary_window_minutes*/ None,
        ),
        vec![String::from(
            "Heads up, you have less than 25% of your secondary usage limit left.",
        )],
    );
}

#[tokio::test]
async fn status_line_uses_secondary_fallback_for_unsupported_window() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.on_rate_limit_snapshot(Some(RateLimitSnapshot {
        limit_id: None,
        limit_name: None,
        normal_model_slug: None,
        primary: None,
        secondary: Some(RateLimitWindow {
            used_percent: 50,
            window_duration_mins: Some(2 * 60),
            resets_at: None,
        }),
        credits: None,
        individual_limit: None,
        plan_type: None,
        spend_control_reached: None,
        rate_limit_reached_type: None,
    }));

    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::WeeklyLimit),
        Some("secondary usage 50% left".to_string())
    );
}

#[tokio::test]
async fn status_line_legacy_limit_items_prefer_matching_windows() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.on_rate_limit_snapshot(Some(RateLimitSnapshot {
        limit_id: None,
        limit_name: None,
        normal_model_slug: None,
        primary: Some(RateLimitWindow {
            used_percent: 94,
            window_duration_mins: Some(7 * 24 * 60),
            resets_at: None,
        }),
        secondary: Some(RateLimitWindow {
            used_percent: 40,
            window_duration_mins: Some(5 * 60),
            resets_at: None,
        }),
        credits: None,
        individual_limit: None,
        plan_type: None,
        spend_control_reached: None,
        rate_limit_reached_type: None,
    }));

    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::FiveHourLimit),
        Some("5h 60% left".to_string())
    );
    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::WeeklyLimit),
        Some("weekly 6% left".to_string())
    );
}

#[tokio::test]
async fn status_line_shows_secondary_non_weekly_when_primary_is_weekly() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.on_rate_limit_snapshot(Some(RateLimitSnapshot {
        limit_id: None,
        limit_name: None,
        normal_model_slug: None,
        primary: Some(RateLimitWindow {
            used_percent: 94,
            window_duration_mins: Some(7 * 24 * 60),
            resets_at: None,
        }),
        secondary: Some(RateLimitWindow {
            used_percent: 35,
            window_duration_mins: Some(30 * 24 * 60),
            resets_at: None,
        }),
        credits: None,
        individual_limit: None,
        plan_type: None,
        spend_control_reached: None,
        rate_limit_reached_type: None,
    }));

    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::FiveHourLimit),
        Some("monthly 65% left".to_string())
    );
    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::WeeklyLimit),
        Some("weekly 6% left".to_string())
    );
}

#[tokio::test]
async fn status_line_five_hour_item_omits_weekly_only_limit() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.on_rate_limit_snapshot(Some(RateLimitSnapshot {
        limit_id: None,
        limit_name: None,
        normal_model_slug: None,
        primary: Some(RateLimitWindow {
            used_percent: 9,
            window_duration_mins: Some(7 * 24 * 60),
            resets_at: None,
        }),
        secondary: None,
        credits: None,
        individual_limit: None,
        plan_type: None,
        spend_control_reached: None,
        rate_limit_reached_type: None,
    }));

    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::FiveHourLimit),
        None
    );
    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::WeeklyLimit),
        Some("weekly 91% left".to_string())
    );
}

#[tokio::test]
async fn status_line_single_monthly_primary_omits_weekly_limit_item() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.on_rate_limit_snapshot(Some(RateLimitSnapshot {
        limit_id: None,
        limit_name: None,
        normal_model_slug: None,
        primary: Some(RateLimitWindow {
            used_percent: 35,
            window_duration_mins: Some(30 * 24 * 60),
            resets_at: None,
        }),
        secondary: None,
        credits: None,
        individual_limit: None,
        plan_type: None,
        spend_control_reached: None,
        rate_limit_reached_type: None,
    }));

    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::FiveHourLimit),
        Some("monthly 65% left".to_string())
    );
    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::WeeklyLimit),
        None
    );
}

#[tokio::test]
async fn status_line_secondary_only_non_weekly_limit_omits_primary_limit_item() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.on_rate_limit_snapshot(Some(RateLimitSnapshot {
        limit_id: None,
        limit_name: None,
        normal_model_slug: None,
        primary: None,
        secondary: Some(RateLimitWindow {
            used_percent: 35,
            window_duration_mins: Some(30 * 24 * 60),
            resets_at: None,
        }),
        credits: None,
        individual_limit: None,
        plan_type: None,
        spend_control_reached: None,
        rate_limit_reached_type: None,
    }));

    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::FiveHourLimit),
        None
    );
    assert_eq!(
        chat.status_line_value_for_item(crate::bottom_pane::StatusLineItem::WeeklyLimit),
        Some("monthly 65% left".to_string())
    );
}

#[tokio::test]
async fn rate_limit_snapshot_keeps_prior_credits_when_missing_from_headers() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.on_rate_limit_snapshot(Some(RateLimitSnapshot {
        limit_id: None,
        limit_name: None,
        normal_model_slug: None,
        primary: Some(RateLimitWindow {
            used_percent: 10,
            window_duration_mins: Some(60),
            resets_at: Some(123),
        }),
        secondary: None,
        credits: Some(CreditsSnapshot {
            has_credits: true,
            unlimited: false,
            balance: Some("17.5".to_string()),
        }),
        individual_limit: None,
        plan_type: None,
        spend_control_reached: None,
        rate_limit_reached_type: None,
    }));
    let initial_balance = chat
        .rate_limit_snapshots_by_limit_id
        .get("codex")
        .and_then(|snapshot| snapshot.credits.as_ref())
        .and_then(|credits| credits.balance.as_deref());
    assert_eq!(initial_balance, Some("17.5"));

    chat.on_rolling_rate_limit_snapshot(RateLimitSnapshot {
        limit_id: None,
        limit_name: None,
        normal_model_slug: None,
        primary: Some(RateLimitWindow {
            used_percent: 80,
            window_duration_mins: Some(60),
            resets_at: Some(123),
        }),
        secondary: None,
        credits: None,
        individual_limit: None,
        plan_type: None,
        spend_control_reached: None,
        rate_limit_reached_type: None,
    });

    let display = chat
        .rate_limit_snapshots_by_limit_id
        .get("codex")
        .expect("rate limits should be cached");
    let credits = display
        .credits
        .as_ref()
        .expect("credits should persist when headers omit them");

    assert_eq!(credits.balance.as_deref(), Some("17.5"));
    assert!(!credits.unlimited);
    assert_eq!(
        display.primary.as_ref().map(|window| window.used_percent),
        Some(10.0)
    );
}

#[tokio::test]
async fn rolling_rate_limit_snapshot_preserves_prior_individual_limit() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut usage_limits = snapshot(/*percent*/ 10.0);
    usage_limits.individual_limit = Some(SpendControlLimitSnapshot {
        unit: SpendControlUnit::Credit,
        limit: "25000".to_string(),
        used: "8000".to_string(),
        remaining_percent: 68,
        resets_at: 1_800_000_000,
    });
    chat.on_rate_limit_snapshot(Some(usage_limits));

    chat.on_rolling_rate_limit_snapshot(snapshot(/*percent*/ 20.0));

    let display = chat
        .rate_limit_snapshots_by_limit_id
        .get("codex")
        .expect("rate limits should be cached");
    let individual_limit = display
        .individual_limit
        .as_ref()
        .expect("rolling updates should preserve monthly limits");
    assert_eq!(individual_limit.details, "8,000 of 25,000 credits used");
    assert_eq!(individual_limit.percent_remaining, Some(68.0));

    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 30.0)));
    let display = chat
        .rate_limit_snapshots_by_limit_id
        .get("codex")
        .expect("rate limits should be cached");
    assert!(display.individual_limit.is_none());
}

#[tokio::test]
async fn rate_limit_snapshot_updates_and_retains_plan_type() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.on_rate_limit_snapshot(Some(RateLimitSnapshot {
        limit_id: None,
        limit_name: None,
        normal_model_slug: None,
        primary: Some(RateLimitWindow {
            used_percent: 10,
            window_duration_mins: Some(60),
            resets_at: None,
        }),
        secondary: Some(RateLimitWindow {
            used_percent: 5,
            window_duration_mins: Some(300),
            resets_at: None,
        }),
        credits: None,
        individual_limit: None,
        plan_type: Some(PlanType::Plus),
        spend_control_reached: None,
        rate_limit_reached_type: None,
    }));
    assert_eq!(chat.plan_type, Some(PlanType::Plus));

    chat.on_rate_limit_snapshot(Some(RateLimitSnapshot {
        limit_id: None,
        limit_name: None,
        normal_model_slug: None,
        primary: Some(RateLimitWindow {
            used_percent: 25,
            window_duration_mins: Some(30),
            resets_at: Some(123),
        }),
        secondary: Some(RateLimitWindow {
            used_percent: 15,
            window_duration_mins: Some(300),
            resets_at: Some(234),
        }),
        credits: None,
        individual_limit: None,
        plan_type: Some(PlanType::Pro),
        spend_control_reached: None,
        rate_limit_reached_type: None,
    }));
    assert_eq!(chat.plan_type, Some(PlanType::Pro));

    chat.on_rate_limit_snapshot(Some(RateLimitSnapshot {
        limit_id: None,
        limit_name: None,
        normal_model_slug: None,
        primary: Some(RateLimitWindow {
            used_percent: 30,
            window_duration_mins: Some(60),
            resets_at: Some(456),
        }),
        secondary: Some(RateLimitWindow {
            used_percent: 18,
            window_duration_mins: Some(300),
            resets_at: Some(567),
        }),
        credits: None,
        individual_limit: None,
        plan_type: None,
        spend_control_reached: None,
        rate_limit_reached_type: None,
    }));
    assert_eq!(chat.plan_type, Some(PlanType::Pro));

    let unknown = serde_json::from_value(serde_json::json!({"planType": "unknown"})).unwrap();
    chat.on_rate_limit_snapshot(Some(unknown));
    assert_eq!(chat.plan_type, Some(PlanType::Pro));
}

#[tokio::test]
async fn rate_limit_snapshots_keep_separate_entries_per_limit_id() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.thread_id = Some(ThreadId::new());

    chat.on_rate_limit_snapshot(Some(RateLimitSnapshot {
        limit_id: Some("codex".to_string()),
        limit_name: Some("codex".to_string()),
        normal_model_slug: None,
        primary: Some(RateLimitWindow {
            used_percent: 20,
            window_duration_mins: Some(300),
            resets_at: Some(100),
        }),
        secondary: Some(RateLimitWindow {
            used_percent: 8,
            window_duration_mins: Some(10_080),
            resets_at: None,
        }),
        credits: Some(CreditsSnapshot {
            has_credits: true,
            unlimited: false,
            balance: Some("5.00".to_string()),
        }),
        individual_limit: None,
        plan_type: Some(PlanType::Pro),
        spend_control_reached: None,
        rate_limit_reached_type: None,
    }));

    chat.on_rate_limit_snapshot(Some(RateLimitSnapshot {
        limit_id: Some("codex_other".to_string()),
        limit_name: Some("codex_other".to_string()),
        normal_model_slug: None,
        primary: Some(RateLimitWindow {
            used_percent: 90,
            window_duration_mins: Some(60),
            resets_at: Some(200),
        }),
        secondary: None,
        credits: None,
        individual_limit: None,
        plan_type: Some(PlanType::Pro),
        spend_control_reached: None,
        rate_limit_reached_type: None,
    }));

    let state = serde_json::to_value(chat.statusline_state()).unwrap();
    assert_eq!(
        state["account"]["rate_limits"],
        serde_json::json!([{
            "limit_id": "codex", "limit_name": "codex",
            "primary_limit": {"used_percent": 20.0, "window_minutes": 300, "resets_at": 100},
            "secondary_limit": {"used_percent": 8.0, "window_minutes": 10_080, "resets_at": null}
        }])
    );
    let codex = chat
        .rate_limit_snapshots_by_limit_id
        .get("codex")
        .expect("codex snapshot should exist");
    let other = chat
        .rate_limit_snapshots_by_limit_id
        .get("codex_other")
        .expect("codex_other snapshot should exist");

    assert_eq!(codex.primary.as_ref().map(|w| w.used_percent), Some(20.0));
    assert_eq!(
        codex
            .credits
            .as_ref()
            .and_then(|credits| credits.balance.as_deref()),
        Some("5.00")
    );
    assert_eq!(other.primary.as_ref().map(|w| w.used_percent), Some(90.0));
    assert!(other.credits.is_none());
}

#[tokio::test]
async fn rate_limit_switch_prompt_skips_when_on_lower_cost_model() {
    let (mut chat, _, _) = make_chatwidget_manual(Some(NUDGE_MODEL_SLUG)).await;
    chat.has_chatgpt_account = true;

    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 95.0)));

    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Idle
    ));
}

#[tokio::test]
async fn hidden_usage_limit_warnings_skip_history_footer_and_model_switch() {
    let (mut chat, mut events, _) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.has_chatgpt_account = true;
    crate::test_support::HIDE_USAGE_LIMIT_WARNINGS.sync_scope((), || {
        chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 95.0)));
        assert!(chat.usage_notice(/*width*/ 88).is_none());
        assert!(drain_insert_history_transcript(&mut events).is_empty());
        assert!(matches!(
            chat.rate_limit_switch_prompt,
            RateLimitSwitchPromptState::Idle
        ));
    });
}

#[tokio::test]
async fn hidden_usage_limit_warnings_keep_tracking_monthly_usage() {
    let (mut chat, mut events, _) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.config.model_provider_id = "gateway".into();
    let mut usage = snapshot(/*percent*/ 0.0);
    crate::test_support::HIDE_USAGE_LIMIT_WARNINGS.sync_scope((), || {
        usage.individual_limit = Some(SpendControlLimitSnapshot {
            unit: SpendControlUnit::Usd,
            used: "85.00".into(),
            limit: "100.00".into(),
            remaining_percent: 15,
            resets_at: (chrono::Local::now() + chrono::Duration::days(/*days*/ 10)).timestamp(),
        });
        chat.on_provider_usage_read(&usage);
        assert!(chat.usage_notice(/*width*/ 88).is_none());
        assert!(drain_insert_history_transcript(&mut events).is_empty());
    });

    let notice = chat.usage_notice(/*width*/ 88).unwrap().to_string();
    insta::assert_snapshot!(notice, @"⚠ monthly spend limit: 15% left · /status");
}

#[tokio::test]
async fn provider_monthly_spend_warns_once_per_threshold_and_refreshes_the_notice() {
    let (mut chat, mut events, _) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.config.model_provider_id = "gateway".into();
    let resets_at = (chrono::Local::now() + chrono::Duration::days(/*days*/ 10)).timestamp();
    let mut usage = RateLimitSnapshot {
        limit_id: Some("gateway".into()),
        limit_name: Some("Gateway".into()),
        normal_model_slug: None,
        primary: None,
        secondary: None,
        credits: None,
        individual_limit: Some(SpendControlLimitSnapshot {
            unit: SpendControlUnit::Usd,
            used: "0.00".into(),
            limit: "100.00".into(),
            remaining_percent: 100,
            resets_at,
        }),
        spend_control_reached: Some(false),
        plan_type: None,
        rate_limit_reached_type: None,
    };
    let mut transcript = Vec::new();
    for (used, should_warn) in [
        (69, false),
        (70, true),
        (80, false),
        (85, true),
        (85, false),
        (90, false),
        // The notice can disappear and return without repeating a warning for this period.
        (69, false),
        (90, false),
    ] {
        let limit = usage.individual_limit.as_mut().unwrap();
        limit.used = format!("{used}.00");
        limit.remaining_percent = 100 - used;
        chat.on_provider_usage_read(&usage);
        let warnings = drain_insert_history_transcript(&mut events);
        assert_eq!(warnings.len(), usize::from(should_warn));
        transcript.extend(warnings.concat());
        let notice = chat.usage_notice(/*width*/ 88).map(|line| line.to_string());
        if used < 70 {
            assert_eq!(notice, None);
        } else {
            assert!(notice.unwrap().contains(&format!("{}% left", 100 - used)));
        }
    }
    insta::assert_snapshot!(lines_to_single_string(&transcript), @"
    ⚠ Monthly spend is at 70% ($70.00 of $100.00 used). Run /status for details.
    ⚠ Monthly spend is at 85% ($85.00 of $100.00 used). Run /status for details.
    ");
    let notice = chat.usage_notice(/*width*/ 88).unwrap().to_string();
    insta::assert_snapshot!(notice, @"⚠ monthly spend limit: 10% left · /status");

    // When a more urgent rolling warning clears, the monthly notice becomes visible again.
    let mut rolling = snapshot(/*percent*/ 96.0);
    rolling.primary.as_mut().unwrap().window_duration_mins = Some(300);
    chat.on_rolling_rate_limit_snapshot(rolling.clone());
    assert!(
        chat.usage_notice(/*width*/ 88)
            .unwrap()
            .to_string()
            .contains("5h limit")
    );
    rolling.primary.as_mut().unwrap().used_percent = 10;
    chat.on_rolling_rate_limit_snapshot(rolling);
    assert_eq!(chat.usage_notice(/*width*/ 88).unwrap().to_string(), notice);
    let _ = drain_insert_history_transcript(&mut events);

    // A new period can jump across both thresholds on the first poll.
    let limit = usage.individual_limit.as_mut().unwrap();
    limit.resets_at += 2_592_000;
    limit.used = "99.999".into();
    limit.remaining_percent = 0;
    chat.on_provider_usage_read(&usage);
    let warnings = drain_insert_history_transcript(&mut events);
    insta::assert_snapshot!(lines_to_single_string(&warnings.concat()), @"⚠ Monthly spend is at >99% (<$0.01 left of $100.00). Run /status for details.");
    let compact = chat.usage_notice(/*width*/ 42).unwrap().to_string();
    insta::assert_snapshot!(compact, @"⚠ monthly spend <1% left");

    usage.spend_control_reached = Some(true);
    chat.on_provider_usage_read(&usage);
    assert!(chat.usage_notice(/*width*/ 88).is_none());
    assert!(drain_insert_history_transcript(&mut events).is_empty());

    usage.spend_control_reached = Some(false);
    let limit = usage.individual_limit.as_mut().unwrap();
    limit.limit = "120.00".into();
    limit.remaining_percent = 17;
    chat.on_provider_usage_read(&usage);
    assert_eq!(drain_insert_history_transcript(&mut events).len(), 1);

    let limit = usage.individual_limit.as_mut().unwrap();
    limit.limit = "200.00".into();
    limit.remaining_percent = 50;
    chat.on_provider_usage_read(&usage);
    assert!(chat.usage_notice(/*width*/ 88).is_none());
    assert!(drain_insert_history_transcript(&mut events).is_empty());

    let limit = usage.individual_limit.as_mut().unwrap();
    limit.limit = "unlimited".into();
    limit.remaining_percent = 100;
    chat.on_provider_usage_read(&usage);
    assert!(chat.usage_notice(/*width*/ 88).is_none());
    assert!(drain_insert_history_transcript(&mut events).is_empty());
}

#[tokio::test]
async fn custom_provider_warns_from_turn_without_rate_limit_switch_prompt() {
    let (mut chat, mut rx, _) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.config.model_provider_id = "custom".into();
    chat.requires_openai_auth = false;
    let mut usage = snapshot(/*percent*/ 96.0);
    usage.primary.as_mut().unwrap().window_duration_mins = Some(10080);
    chat.on_rolling_rate_limit_snapshot(usage.clone());

    let warnings = drain_insert_history_transcript(&mut rx);
    insta::assert_snapshot!(lines_to_single_string(&warnings.concat()), @r"
    ⚠ Heads up, you have less than 5% of your weekly limit left.
    ");
    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Idle
    ));
    let notice = chat.usage_notice(/*width*/ 160).unwrap().to_string();
    insta::assert_snapshot!(notice, @"⚠ weekly limit: only 4% left");

    let mut sparse = snapshot(/*percent*/ 40.0);
    sparse.primary.as_mut().unwrap().window_duration_mins = Some(300);
    sparse.secondary = sparse.primary.take();
    chat.on_rolling_rate_limit_snapshot(sparse);
    assert_eq!(
        chat.usage_notice(/*width*/ 160).unwrap().to_string(),
        notice
    );

    usage.primary.as_mut().unwrap().window_duration_mins = None;
    usage.primary.as_mut().unwrap().used_percent = 10;
    chat.on_rolling_rate_limit_snapshot(usage);
    assert!(chat.usage_notice(/*width*/ 160).is_none());

    chat.dispatch_command(SlashCommand::Status);
    let status = render_bottom_popup(&chat, /*width*/ 100);
    let limits = status
        .lines()
        .filter(|line| line.contains("limit:"))
        .map(|line| line.trim_matches(['│', ' ']))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(limits, @r"
    Weekly limit:        [██████████████████░░] 90% left
    5h limit:            [████████████░░░░░░░░] 60% left
    ");
}

#[tokio::test]
async fn rate_limit_switch_prompt_skips_non_codex_limit() {
    let (mut chat, _, _) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.has_chatgpt_account = true;

    chat.on_rate_limit_snapshot(Some(RateLimitSnapshot {
        limit_id: Some("codex_other".to_string()),
        limit_name: Some("codex_other".to_string()),
        normal_model_slug: None,
        primary: Some(RateLimitWindow {
            used_percent: 95,
            window_duration_mins: Some(60),
            resets_at: None,
        }),
        secondary: None,
        credits: None,
        individual_limit: None,
        plan_type: None,
        spend_control_reached: None,
        rate_limit_reached_type: None,
    }));

    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Idle
    ));
}

#[tokio::test]
async fn rate_limit_usage_warnings_follow_workspace_credit_flags() {
    for (credits, should_warn) in [
        (
            CreditsSnapshot {
                has_credits: true,
                unlimited: false,
                balance: None,
            },
            false,
        ),
        (
            CreditsSnapshot {
                has_credits: true,
                unlimited: false,
                balance: Some(String::new()),
            },
            false,
        ),
        (
            CreditsSnapshot {
                has_credits: true,
                unlimited: false,
                balance: Some("0".to_string()),
            },
            false,
        ),
        (
            CreditsSnapshot {
                has_credits: true,
                unlimited: false,
                balance: Some("not-a-number".to_string()),
            },
            false,
        ),
        (
            CreditsSnapshot {
                has_credits: true,
                unlimited: false,
                balance: Some("25.00".to_string()),
            },
            false,
        ),
        (
            CreditsSnapshot {
                has_credits: false,
                unlimited: true,
                balance: None,
            },
            false,
        ),
        (
            CreditsSnapshot {
                has_credits: false,
                unlimited: false,
                balance: Some("25.00".to_string()),
            },
            true,
        ),
    ] {
        let (mut chat, mut rx, _) = make_chatwidget_manual(Some("gpt-5")).await;
        chat.has_chatgpt_account = true;
        let mut rate_limit_snapshot = snapshot(/*percent*/ 95.0);
        rate_limit_snapshot.credits = Some(credits);

        chat.on_rate_limit_snapshot(Some(rate_limit_snapshot));

        assert_eq!(!drain_insert_history(&mut rx).is_empty(), should_warn);
        assert_eq!(
            matches!(
                chat.rate_limit_switch_prompt,
                RateLimitSwitchPromptState::Pending
            ),
            should_warn
        );
        assert_eq!(chat.rate_limit_warnings.primary_index > 0, should_warn);
    }
}

#[tokio::test]
async fn rate_limit_usage_warnings_show_when_authoritative_snapshot_clears_credits() {
    let (mut chat, mut rx, _) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.has_chatgpt_account = true;

    let mut initial_snapshot = snapshot(/*percent*/ 0.0);
    initial_snapshot.credits = Some(CreditsSnapshot {
        has_credits: true,
        unlimited: false,
        balance: None,
    });
    chat.on_rate_limit_snapshot(Some(initial_snapshot));

    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 95.0)));

    assert!(
        !drain_insert_history(&mut rx).is_empty(),
        "an authoritative snapshot without credits should clear stale credit availability"
    );
    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Pending
    ));
}

#[tokio::test]
async fn rate_limit_switch_prompt_clears_pending_when_workspace_credits_become_usable() {
    let (mut chat, _, _) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.has_chatgpt_account = true;

    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 95.0)));
    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Pending
    ));

    let mut funded_snapshot = snapshot(/*percent*/ 95.0);
    funded_snapshot.credits = Some(CreditsSnapshot {
        has_credits: true,
        unlimited: false,
        balance: None,
    });
    chat.on_rate_limit_snapshot(Some(funded_snapshot));

    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Idle
    ));
}

#[tokio::test]
async fn rate_limit_switch_prompt_clears_when_account_usage_recovers() {
    let (mut chat, _, _) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.has_chatgpt_account = true;

    chat.on_rolling_rate_limit_snapshot(snapshot(/*percent*/ 95.0));
    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 0.0)));
    chat.maybe_show_pending_rate_limit_prompt();
    assert!(chat.bottom_pane.no_modal_or_popup_active());

    chat.start_usage_notice_read(/*request_id*/ 1);
    chat.on_rolling_rate_limit_snapshot(snapshot(/*percent*/ 95.0));
    chat.maybe_show_pending_rate_limit_prompt();
    assert!(!chat.bottom_pane.no_modal_or_popup_active());

    chat.apply_usage_notice_read(/*request_id*/ 1);
    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 0.0)));
    assert!(!chat.bottom_pane.no_modal_or_popup_active());

    chat.start_usage_notice_read(/*request_id*/ 2);
    chat.apply_usage_notice_read(/*request_id*/ 2);
    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 0.0)));
    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("rate_limit_switch_prompt_recovered", popup);
    let RateLimitSwitchPromptState::Recovering { deadline, .. } = chat.rate_limit_switch_prompt
    else {
        panic!("expected recovery countdown");
    };
    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 0.0)));
    chat.tick_rate_limit_recovery_prompt(deadline - Duration::from_secs(/*secs*/ 1));
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("Dismissing in 1 second…"));
    chat.tick_rate_limit_recovery_prompt(deadline);
    assert!(chat.bottom_pane.no_modal_or_popup_active());
}

#[tokio::test]
async fn rate_limit_recovery_prompt_can_be_dismissed_manually() {
    for key in [KeyCode::Enter, KeyCode::Esc] {
        let (mut chat, _, _) = make_chatwidget_manual(Some("gpt-5")).await;
        chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 95.0)));
        chat.maybe_show_pending_rate_limit_prompt();
        chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 0.0)));
        assert!(!chat.bottom_pane.no_modal_or_popup_active());
        chat.handle_key_event(KeyEvent::new(key, KeyModifiers::NONE));
        assert!(chat.bottom_pane.no_modal_or_popup_active());
    }
}

#[tokio::test]
async fn rate_limit_switch_prompt_dismisses_shown_when_workspace_credits_become_usable() {
    let (mut chat, _, _) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.has_chatgpt_account = true;

    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 95.0)));
    chat.maybe_show_pending_rate_limit_prompt();
    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Shown
    ));
    assert!(!chat.bottom_pane.no_modal_or_popup_active());

    let mut funded_snapshot = snapshot(/*percent*/ 95.0);
    funded_snapshot.credits = Some(CreditsSnapshot {
        has_credits: true,
        unlimited: false,
        balance: None,
    });
    chat.on_rate_limit_snapshot(Some(funded_snapshot));

    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Shown
    ));
    assert!(chat.bottom_pane.no_modal_or_popup_active());

    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 0.0)));
    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 95.0)));
    chat.maybe_show_pending_rate_limit_prompt();

    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Shown
    ));
    assert!(chat.bottom_pane.no_modal_or_popup_active());
}

#[tokio::test]
async fn rate_limit_usage_warnings_preserve_workspace_limit_for_sparse_snapshots() {
    for rate_limit_reached_type in [
        RateLimitReachedType::WorkspaceOwnerCreditsDepleted,
        RateLimitReachedType::WorkspaceMemberCreditsDepleted,
        RateLimitReachedType::WorkspaceOwnerUsageLimitReached,
        RateLimitReachedType::WorkspaceMemberUsageLimitReached,
    ] {
        let (mut chat, mut rx, _) = make_chatwidget_manual(Some("gpt-5")).await;
        chat.has_chatgpt_account = true;

        let mut blocked_snapshot = snapshot(/*percent*/ 0.0);
        blocked_snapshot.credits = Some(CreditsSnapshot {
            has_credits: true,
            unlimited: false,
            balance: None,
        });
        blocked_snapshot.rate_limit_reached_type = Some(rate_limit_reached_type);
        chat.on_rate_limit_snapshot(Some(blocked_snapshot));

        chat.on_rolling_rate_limit_snapshot(snapshot(/*percent*/ 95.0));

        assert!(
            !drain_insert_history(&mut rx).is_empty(),
            "an explicit workspace hard stop should keep proactive usage warnings enabled"
        );
        assert!(matches!(
            chat.rate_limit_switch_prompt,
            RateLimitSwitchPromptState::Pending
        ));
    }
}

#[tokio::test]
async fn rate_limit_usage_warnings_keep_workspace_limit_after_rolling_credits() {
    for rate_limit_reached_type in [
        RateLimitReachedType::WorkspaceOwnerCreditsDepleted,
        RateLimitReachedType::WorkspaceMemberCreditsDepleted,
        RateLimitReachedType::WorkspaceOwnerUsageLimitReached,
        RateLimitReachedType::WorkspaceMemberUsageLimitReached,
    ] {
        for credits in [
            CreditsSnapshot {
                has_credits: true,
                unlimited: false,
                balance: None,
            },
            CreditsSnapshot {
                has_credits: true,
                unlimited: false,
                balance: Some(String::new()),
            },
            CreditsSnapshot {
                has_credits: true,
                unlimited: false,
                balance: Some("25.00".to_string()),
            },
            CreditsSnapshot {
                has_credits: true,
                unlimited: false,
                balance: Some("0".to_string()),
            },
            CreditsSnapshot {
                has_credits: true,
                unlimited: false,
                balance: Some("not-a-number".to_string()),
            },
            CreditsSnapshot {
                has_credits: false,
                unlimited: true,
                balance: None,
            },
        ] {
            let (mut chat, mut rx, _) = make_chatwidget_manual(Some("gpt-5")).await;
            chat.has_chatgpt_account = true;

            let mut blocked_snapshot = snapshot(/*percent*/ 0.0);
            blocked_snapshot.credits = Some(CreditsSnapshot {
                has_credits: true,
                unlimited: false,
                balance: None,
            });
            blocked_snapshot.rate_limit_reached_type = Some(rate_limit_reached_type);
            chat.on_rolling_rate_limit_snapshot(blocked_snapshot);

            let mut rolling_snapshot = snapshot(/*percent*/ 95.0);
            rolling_snapshot.credits = Some(credits);
            chat.on_rolling_rate_limit_snapshot(rolling_snapshot);

            assert!(
                !drain_insert_history(&mut rx).is_empty(),
                "usable rolling workspace credits must not suppress an existing workspace hard stop"
            );
            assert!(matches!(
                chat.rate_limit_switch_prompt,
                RateLimitSwitchPromptState::Pending
            ));
            assert_eq!(
                chat.codex_rate_limit_reached_type,
                Some(rate_limit_reached_type)
            );
        }
    }
}

#[tokio::test]
async fn rate_limit_usage_warnings_keep_explicit_rolling_workspace_limit() {
    for rate_limit_reached_type in [
        RateLimitReachedType::WorkspaceOwnerCreditsDepleted,
        RateLimitReachedType::WorkspaceMemberCreditsDepleted,
        RateLimitReachedType::WorkspaceOwnerUsageLimitReached,
        RateLimitReachedType::WorkspaceMemberUsageLimitReached,
    ] {
        for spend_control_reached in [None, Some(false)] {
            let (mut chat, mut rx, _) = make_chatwidget_manual(Some("gpt-5")).await;
            chat.has_chatgpt_account = true;

            let mut rolling_snapshot = snapshot(/*percent*/ 95.0);
            rolling_snapshot.credits = Some(CreditsSnapshot {
                has_credits: true,
                unlimited: false,
                balance: None,
            });
            rolling_snapshot.rate_limit_reached_type = Some(rate_limit_reached_type);
            rolling_snapshot.spend_control_reached = spend_control_reached;
            chat.on_rolling_rate_limit_snapshot(rolling_snapshot);

            assert!(
                !drain_insert_history(&mut rx).is_empty(),
                "an explicit rolling workspace hard stop should keep proactive usage warnings enabled"
            );
            assert!(matches!(
                chat.rate_limit_switch_prompt,
                RateLimitSwitchPromptState::Pending
            ));
            assert_eq!(
                chat.codex_rate_limit_reached_type,
                Some(rate_limit_reached_type)
            );
        }
    }
}

#[tokio::test]
async fn rate_limit_usage_warnings_keep_newly_reached_workspace_limit() {
    for (limit_id, should_warn) in [("codex", true), ("codex_other", false)] {
        let (mut chat, mut rx, _) = make_chatwidget_manual(Some("gpt-5")).await;
        chat.has_chatgpt_account = true;

        let mut initial_snapshot = snapshot(/*percent*/ 0.0);
        initial_snapshot.credits = Some(CreditsSnapshot {
            has_credits: true,
            unlimited: false,
            balance: None,
        });
        initial_snapshot.spend_control_reached = Some(false);
        chat.on_rate_limit_snapshot(Some(initial_snapshot));

        let mut capped_snapshot = snapshot(/*percent*/ 95.0);
        capped_snapshot.limit_id = Some(limit_id.to_string());
        capped_snapshot.credits = Some(CreditsSnapshot {
            has_credits: true,
            unlimited: false,
            balance: None,
        });
        capped_snapshot.rate_limit_reached_type =
            Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached);
        chat.on_rolling_rate_limit_snapshot(capped_snapshot);

        assert_eq!(!drain_insert_history(&mut rx).is_empty(), should_warn);
        assert_eq!(
            matches!(
                chat.rate_limit_switch_prompt,
                RateLimitSwitchPromptState::Pending
            ),
            should_warn
        );
        assert_eq!(
            chat.codex_rate_limit_reached_type,
            Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached)
        );

        chat.on_rate_limit_error(
            RateLimitErrorKind::UsageLimit,
            "Usage limit reached.".to_string(),
        );
        let popup = render_bottom_popup(&chat, /*width*/ 100);
        assert!(popup.contains("Request a limit increase from your owner"));
    }
}

#[tokio::test]
async fn rate_limit_usage_warnings_preserve_and_clear_spend_control_state() {
    let (mut chat, mut rx, _) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.has_chatgpt_account = true;

    let mut blocked_snapshot = snapshot(/*percent*/ 0.0);
    blocked_snapshot.credits = Some(CreditsSnapshot {
        has_credits: true,
        unlimited: false,
        balance: None,
    });
    blocked_snapshot.spend_control_reached = Some(true);
    blocked_snapshot.rate_limit_reached_type =
        Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached);
    chat.on_rate_limit_snapshot(Some(blocked_snapshot));
    assert_eq!(chat.codex_spend_control_reached, Some(true));

    chat.on_rolling_rate_limit_snapshot(snapshot(/*percent*/ 95.0));
    assert!(
        !drain_insert_history(&mut rx).is_empty(),
        "a sparse rolling snapshot should preserve a reached spend control"
    );
    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Pending
    ));
    assert_eq!(chat.codex_spend_control_reached, Some(true));

    let mut recovered_snapshot = snapshot(/*percent*/ 95.0);
    recovered_snapshot.credits = Some(CreditsSnapshot {
        has_credits: true,
        unlimited: false,
        balance: None,
    });
    recovered_snapshot.spend_control_reached = Some(false);
    chat.on_rolling_rate_limit_snapshot(recovered_snapshot);

    assert!(drain_insert_history(&mut rx).is_empty());
    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Pending
    ));
    assert_eq!(chat.codex_spend_control_reached, Some(false));
    assert_eq!(
        chat.codex_rate_limit_reached_type,
        Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached)
    );

    chat.on_rolling_rate_limit_snapshot(snapshot(/*percent*/ 95.0));
    assert!(
        drain_insert_history(&mut rx).is_empty(),
        "a later sparse rolling snapshot should not clear an existing workspace hard stop"
    );
    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Pending
    ));
    assert_eq!(chat.codex_spend_control_reached, Some(false));
    assert_eq!(
        chat.codex_rate_limit_reached_type,
        Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached)
    );
}

#[tokio::test]
async fn rolling_credits_preserve_depleted_workspace_error_routing() {
    let (mut chat, mut rx, _) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.has_chatgpt_account = true;

    let mut blocked_snapshot = snapshot(/*percent*/ 0.0);
    blocked_snapshot.rate_limit_reached_type =
        Some(RateLimitReachedType::WorkspaceMemberCreditsDepleted);
    chat.on_rate_limit_snapshot(Some(blocked_snapshot));

    let mut rolling_snapshot = snapshot(/*percent*/ 95.0);
    rolling_snapshot.credits = Some(CreditsSnapshot {
        has_credits: true,
        unlimited: false,
        balance: Some("0".to_string()),
    });
    rolling_snapshot.spend_control_reached = Some(false);
    chat.on_rolling_rate_limit_snapshot(rolling_snapshot);

    assert!(!drain_insert_history(&mut rx).is_empty());
    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Pending
    ));
    assert_eq!(
        chat.codex_rate_limit_reached_type,
        Some(RateLimitReachedType::WorkspaceMemberCreditsDepleted)
    );

    chat.on_rate_limit_error(
        RateLimitErrorKind::Generic,
        "Usage limit reached.".to_string(),
    );
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        popup.contains("Ask your workspace owner to add more"),
        "popup: {popup}"
    );
}

#[tokio::test]
async fn rate_limit_usage_warnings_clear_workspace_limit_from_authoritative_snapshot() {
    let (mut chat, mut rx, _) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.has_chatgpt_account = true;

    let mut blocked_snapshot = snapshot(/*percent*/ 0.0);
    blocked_snapshot.credits = Some(CreditsSnapshot {
        has_credits: true,
        unlimited: false,
        balance: None,
    });
    blocked_snapshot.rate_limit_reached_type =
        Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached);
    chat.on_rate_limit_snapshot(Some(blocked_snapshot));

    let mut recovered_snapshot = snapshot(/*percent*/ 0.0);
    recovered_snapshot.credits = Some(CreditsSnapshot {
        has_credits: true,
        unlimited: false,
        balance: None,
    });
    chat.on_rate_limit_snapshot(Some(recovered_snapshot));
    chat.on_rolling_rate_limit_snapshot(snapshot(/*percent*/ 95.0));

    assert!(
        drain_insert_history(&mut rx).is_empty(),
        "an authoritative recovery should prevent sparse updates from restoring a stale limit"
    );
    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Idle
    ));
    assert_eq!(chat.codex_rate_limit_reached_type, None);
}

#[tokio::test]
async fn rate_limit_switch_prompt_shows_once_per_session() {
    let (mut chat, _, _) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.has_chatgpt_account = true;

    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 90.0)));
    assert!(
        chat.rate_limit_warnings.primary_index >= 1,
        "warnings not emitted"
    );
    chat.maybe_show_pending_rate_limit_prompt();
    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Shown
    ));

    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 95.0)));
    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Shown
    ));
}

#[tokio::test]
async fn account_update_clears_derived_usage_limit_state_and_prompt() {
    let (mut chat, _, _) = make_chatwidget_manual(Some("gpt-5")).await;
    set_chatgpt_auth(&mut chat);
    let mut limits = snapshot(/*percent*/ 95.0);
    limits.rate_limit_reached_type = Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached);
    limits.spend_control_reached = Some(true);
    chat.on_rate_limit_snapshot(Some(limits));
    chat.maybe_show_pending_rate_limit_prompt();

    assert!(chat.rate_limit_warnings.primary_index > 0);
    assert!(chat.codex_rate_limit_reached_type.is_some());
    assert_eq!(chat.codex_spend_control_reached, Some(true));
    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Shown
    ));
    assert!(!chat.bottom_pane.no_modal_or_popup_active());

    chat.update_account_state(
        /*status_account_display*/ None, /*plan_type*/ None,
        /*has_chatgpt_account*/ true, /*has_codex_backend_auth*/ true,
    );

    assert_eq!(chat.rate_limit_warnings.primary_index, 0);
    assert_eq!(chat.rate_limit_warnings.secondary_index, 0);
    assert_eq!(chat.codex_rate_limit_reached_type, None);
    assert_eq!(chat.codex_spend_control_reached, None);
    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Idle
    ));
    assert!(chat.rate_limit_snapshots_by_limit_id.is_empty());
    assert!(chat.bottom_pane.no_modal_or_popup_active());
}

#[tokio::test]
async fn rate_limit_switch_prompt_respects_hidden_notice() {
    let (mut chat, _, _) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.has_chatgpt_account = true;
    chat.local_settings.notices.hide_rate_limit_model_nudge = Some(true);

    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 95.0)));

    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Idle
    ));
}

#[tokio::test]
async fn rate_limit_switch_prompt_defers_until_task_complete() {
    let (mut chat, _, _) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.has_chatgpt_account = true;

    chat.bottom_pane.set_task_running(/*running*/ true);
    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 90.0)));
    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Pending
    ));

    chat.bottom_pane.set_task_running(/*running*/ false);
    chat.maybe_show_pending_rate_limit_prompt();
    assert!(matches!(
        chat.rate_limit_switch_prompt,
        RateLimitSwitchPromptState::Shown
    ));
}

#[tokio::test]
async fn rate_limit_switch_prompt_popup_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.has_chatgpt_account = true;

    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 92.0)));
    chat.maybe_show_pending_rate_limit_prompt();

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("rate_limit_switch_prompt_popup", popup);
}

#[tokio::test]
async fn workspace_member_credits_depleted_prompts_and_sends_credits() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut limits = snapshot(/*percent*/ 100.0);
    limits.rate_limit_reached_type = Some(RateLimitReachedType::WorkspaceMemberCreditsDepleted);
    chat.on_rate_limit_snapshot(Some(limits));

    chat.on_rate_limit_error(
        RateLimitErrorKind::Generic,
        "Usage limit reached.".to_string(),
    );
    let popup = render_bottom_popup(&chat, /*width*/ 90);
    assert_chatwidget_snapshot!("workspace_member_credits_depleted_prompt", popup);

    chat.handle_key_event(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    let event = next_send_add_credits_nudge_email_event(&mut rx);
    assert_eq!(event, AddCreditsNudgeCreditType::Credits);
}

#[tokio::test]
async fn workspace_member_usage_limit_prompts_and_sends_usage_limit() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut limits = snapshot(/*percent*/ 100.0);
    limits.rate_limit_reached_type = Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached);
    let popup = crate::test_support::HIDE_USAGE_LIMIT_WARNINGS.sync_scope((), || {
        chat.on_rate_limit_snapshot(Some(limits));
        chat.on_rate_limit_error(
            RateLimitErrorKind::UsageLimit,
            "Usage limit reached.".to_string(),
        );
        render_bottom_popup(&chat, /*width*/ 100)
    });
    assert_chatwidget_snapshot!("workspace_member_usage_limit_prompt", popup);

    chat.handle_key_event(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    let event = next_send_add_credits_nudge_email_event(&mut rx);
    assert_eq!(event, AddCreditsNudgeCreditType::UsageLimit);
}

#[tokio::test]
async fn sparse_rate_limit_snapshot_preserves_member_limit_type_for_error_prompt() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut usage_limits = snapshot(/*percent*/ 100.0);
    usage_limits.rate_limit_reached_type =
        Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached);
    chat.on_rate_limit_snapshot(Some(usage_limits));

    let mut rolling_limits = snapshot(/*percent*/ 100.0);
    rolling_limits.rate_limit_reached_type = None;
    chat.on_rolling_rate_limit_snapshot(rolling_limits);

    chat.on_rate_limit_error(
        RateLimitErrorKind::UsageLimit,
        "Usage limit reached.".to_string(),
    );
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        popup.contains("Request a limit increase from your owner"),
        "popup: {popup}"
    );

    chat.handle_key_event(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    let event = next_send_add_credits_nudge_email_event(&mut rx);
    assert_eq!(event, AddCreditsNudgeCreditType::UsageLimit);
}

#[tokio::test]
async fn usage_limit_error_remaps_stale_member_credits_state_to_usage_limit_prompt() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut limits = snapshot(/*percent*/ 100.0);
    limits.rate_limit_reached_type = Some(RateLimitReachedType::WorkspaceMemberCreditsDepleted);
    chat.on_rate_limit_snapshot(Some(limits));

    chat.on_rate_limit_error(
        RateLimitErrorKind::UsageLimit,
        "Usage limit reached.".to_string(),
    );
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        popup.contains("Request a limit increase from your owner"),
        "popup: {popup}"
    );

    chat.handle_key_event(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    let event = next_send_add_credits_nudge_email_event(&mut rx);
    assert_eq!(event, AddCreditsNudgeCreditType::UsageLimit);
}

#[tokio::test]
async fn workspace_owner_limit_states_do_not_prompt_for_owner_nudge() {
    for (limit_type, error_kind) in [
        (
            RateLimitReachedType::WorkspaceOwnerCreditsDepleted,
            RateLimitErrorKind::Generic,
        ),
        (
            RateLimitReachedType::WorkspaceOwnerUsageLimitReached,
            RateLimitErrorKind::UsageLimit,
        ),
        (
            RateLimitReachedType::RateLimitReached,
            RateLimitErrorKind::Generic,
        ),
    ] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        let mut limits = snapshot(/*percent*/ 100.0);
        limits.rate_limit_reached_type = Some(limit_type);
        chat.on_rate_limit_snapshot(Some(limits));

        chat.on_rate_limit_error(error_kind, "Usage limit reached.".to_string());
        let popup = render_bottom_popup(&chat, /*width*/ 90);
        assert!(!popup.contains("workspace owner"));
        assert_no_owner_nudge_or_rate_limit_refresh(&mut rx);
    }
}

#[tokio::test]
async fn workspace_owner_limit_states_render_state_specific_messages() {
    let cases = [
        (
            RateLimitReachedType::WorkspaceOwnerCreditsDepleted,
            RateLimitErrorKind::Generic,
            "You're out of credits. Your workspace is out of credits. Add credits to continue using Codex.",
        ),
        (
            RateLimitReachedType::WorkspaceOwnerUsageLimitReached,
            RateLimitErrorKind::UsageLimit,
            "Usage limit reached. You've reached your usage limit. Increase your limits to continue using codex.",
        ),
    ];

    let mut rendered_cases = Vec::new();
    for (limit_type, error_kind, expected) in cases {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        let mut limits = snapshot(/*percent*/ 100.0);
        limits.rate_limit_reached_type = Some(limit_type);
        chat.on_rate_limit_snapshot(Some(limits));

        chat.on_rate_limit_error(error_kind, "Usage limit reached.".to_string());
        let rendered = drain_insert_history(&mut rx)
            .into_iter()
            .map(|lines| lines_to_single_string(&lines))
            .collect::<String>();
        assert!(rendered.contains(expected), "rendered: {rendered}");
        rendered_cases.push(rendered);
    }

    assert_chatwidget_snapshot!(
        "workspace_owner_limit_state_messages",
        rendered_cases.join("\n---\n")
    );
}

#[tokio::test]
async fn gateway_spend_limit_keeps_guidance_despite_stale_workspace_state() {
    let (mut chat, mut rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut limits = snapshot(/*percent*/ 100.0);
    limits.rate_limit_reached_type = Some(RateLimitReachedType::WorkspaceOwnerUsageLimitReached);
    chat.on_rate_limit_snapshot(Some(limits));

    handle_error(
        &mut chat,
        "Ask in \x1b[31m#ai-access\x1b[0m or visit https://example.com/budget?team=a&b=2\nThen request access.",
        Some(CodexErrorInfo::GatewaySpendLimitExceeded),
    );

    let mut terminal =
        Terminal::new(TestBackend::new(/*width*/ 80, /*height*/ 2)).expect("terminal");
    while let Ok(event) = rx.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = event {
            terminal
                .draw(|frame| cell.render(frame.area(), frame.buffer_mut()))
                .expect("render gateway error");
        }
    }
    insta::assert_snapshot!(terminal.backend().to_string(), @r#"
    "■ Ask in #ai-access or visit https://example.com/budget?team=a&b=2              "
    "Then request access.                                                            "
    "#);
}

#[tokio::test]
async fn academic_researchers_usage_limit_renders_admin_guidance() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let error = codex_protocol::error::UsageLimitReachedError {
        plan_type: Some(codex_protocol::auth::PlanType::Known(
            codex_protocol::auth::KnownPlan::Sci,
        )),
        resets_at: None,
        limit_window_minutes: None,
        rate_limits: None,
        promo_message: None,
        rate_limit_reached_type: None,
    };
    chat.on_rate_limit_error(RateLimitErrorKind::UsageLimit, error.to_string());
    insta::assert_snapshot!(
        drain_insert_history(&mut rx)
            .into_iter()
            .map(|lines| lines_to_single_string(&lines))
            .collect::<String>(),
        @"■ You’ve hit your usage limit. To get more access now, send a request to your admin or try again later."
    );
}

#[tokio::test]
async fn missing_rate_limit_reached_type_does_not_prompt_or_refresh() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_rate_limit_snapshot(Some(snapshot(/*percent*/ 100.0)));

    chat.on_rate_limit_error(
        RateLimitErrorKind::UsageLimit,
        "Usage limit reached.".to_string(),
    );
    let popup = render_bottom_popup(&chat, /*width*/ 90);
    assert!(!popup.contains("workspace owner"));
    assert_no_owner_nudge_or_rate_limit_refresh(&mut rx);
}

#[tokio::test]
async fn workspace_owner_nudge_default_no_dismisses_without_sending() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut limits = snapshot(/*percent*/ 100.0);
    limits.rate_limit_reached_type = Some(RateLimitReachedType::WorkspaceMemberCreditsDepleted);
    chat.on_rate_limit_snapshot(Some(limits));

    chat.on_rate_limit_error(
        RateLimitErrorKind::Generic,
        "Usage limit reached.".to_string(),
    );
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert_no_owner_nudge_or_rate_limit_refresh(&mut rx);
}

#[tokio::test]
async fn workspace_owner_nudge_reappears_after_dismissing_no() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut limits = snapshot(/*percent*/ 100.0);
    limits.rate_limit_reached_type = Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached);
    chat.on_rate_limit_snapshot(Some(limits));

    chat.on_rate_limit_error(
        RateLimitErrorKind::UsageLimit,
        "Usage limit reached.".to_string(),
    );
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_no_owner_nudge_or_rate_limit_refresh(&mut rx);

    chat.on_rate_limit_error(
        RateLimitErrorKind::UsageLimit,
        "Usage limit reached.".to_string(),
    );
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        popup.contains("Request a limit increase from your owner"),
        "popup: {popup}"
    );
}

#[tokio::test]
async fn workspace_owner_credits_nudge_completion_renders_feedback() {
    let cases = [
        (
            Ok(AddCreditsNudgeEmailStatus::Sent),
            "Workspace owner notified.",
        ),
        (
            Ok(AddCreditsNudgeEmailStatus::CooldownActive),
            "Workspace owner was already notified recently.",
        ),
        (
            Err("request failed".to_string()),
            "Could not notify your workspace owner. Please try again.",
        ),
    ];

    let mut rendered_cases = Vec::new();
    for (result, expected) in cases {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        let request_id = chat
            .start_add_credits_nudge_email_request(AddCreditsNudgeCreditType::Credits)
            .expect("start notification");
        chat.finish_add_credits_nudge_email_request(request_id, result);
        let rendered = drain_insert_history(&mut rx)
            .into_iter()
            .map(|lines| lines_to_single_string(&lines))
            .collect::<String>();
        assert!(rendered.contains(expected), "rendered: {rendered}");
        rendered_cases.push(rendered);
    }

    assert_chatwidget_snapshot!(
        "workspace_owner_credits_nudge_completion_feedback",
        rendered_cases.join("\n---\n")
    );
}

#[tokio::test]
async fn workspace_owner_usage_limit_nudge_completion_renders_feedback() {
    let cases = [
        (
            Ok(AddCreditsNudgeEmailStatus::Sent),
            "Limit increase requested.",
        ),
        (
            Ok(AddCreditsNudgeEmailStatus::CooldownActive),
            "A limit increase was already requested recently.",
        ),
        (
            Err("request failed".to_string()),
            "Could not request a limit increase. Please try again.",
        ),
    ];

    let mut rendered_cases = Vec::new();
    for (result, expected) in cases {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        let request_id = chat
            .start_add_credits_nudge_email_request(AddCreditsNudgeCreditType::UsageLimit)
            .expect("start notification");
        assert!(
            chat.start_add_credits_nudge_email_request(AddCreditsNudgeCreditType::Credits)
                .is_none()
        );
        chat.finish_add_credits_nudge_email_request(request_id, result);
        let rendered = drain_insert_history(&mut rx)
            .into_iter()
            .map(|lines| lines_to_single_string(&lines))
            .collect::<String>();
        assert!(rendered.contains(expected), "rendered: {rendered}");
        rendered_cases.push(rendered);
        assert!(
            chat.start_add_credits_nudge_email_request(AddCreditsNudgeCreditType::Credits)
                .is_some()
        );
    }

    assert_chatwidget_snapshot!(
        "workspace_owner_usage_limit_nudge_completion_feedback",
        rendered_cases.join("\n---\n")
    );
}

fn next_send_add_credits_nudge_email_event(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) -> AddCreditsNudgeCreditType {
    while let Ok(event) = rx.try_recv() {
        if let AppEvent::SendAddCreditsNudgeEmail { credit_type } = event {
            return credit_type;
        }
    }
    panic!("expected SendAddCreditsNudgeEmail app event");
}

fn assert_no_owner_nudge_or_rate_limit_refresh(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) {
    while let Ok(event) = rx.try_recv() {
        assert!(
            !matches!(
                event,
                AppEvent::SendAddCreditsNudgeEmail { .. } | AppEvent::RefreshRateLimits { .. }
            ),
            "unexpected event: {event:?}"
        );
    }
}

#[tokio::test]
async fn streaming_final_answer_keeps_task_running_state() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());

    chat.on_task_started();
    start_agent_message(&mut chat, "", Some(MessagePhase::FinalAnswer));
    handle_agent_message_delta(&mut chat, "Final answer line\n");
    chat.on_commit_tick();
    drain_insert_history(&mut rx);

    assert!(chat.bottom_pane.is_task_running());
    assert!(chat.bottom_pane.status_indicator_visible());
    let narrow = hook_status_frame(&chat, /*width*/ 26);
    assert!(narrow.contains("Working (esc to stop)"), "{narrow}");
    assert_chatwidget_snapshot!("streaming_final_answer_narrow", narrow);

    chat.bottom_pane
        .set_composer_text("queued submission".to_string(), Vec::new(), Vec::new());
    chat.handle_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));

    assert_eq!(chat.input_queue.queued_user_messages.len(), 1);
    assert_eq!(
        chat.input_queue.queued_user_messages.front().unwrap().text,
        "queued submission"
    );
    assert_matches!(op_rx.try_recv(), Err(TryRecvError::Empty));

    chat.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    match op_rx.try_recv() {
        Ok(Op::Interrupt) => {}
        other => panic!("expected Op::Interrupt, got {other:?}"),
    }
    assert!(!chat.bottom_pane.quit_shortcut_hint_visible());
}

#[tokio::test]
async fn single_line_answer_keeps_working_until_turn_completion_snapshot() {
    for (phase, snapshot) in [
        (
            MessagePhase::FinalAnswer,
            "single_line_final_answer_after_turn_completion",
        ),
        (
            MessagePhase::PartialAnswer,
            "single_line_partial_answer_keeps_working_status",
        ),
    ] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5")).await;
        chat.thread_id = Some(ThreadId::new());

        complete_user_message(&mut chat, "user-1", "count to 1");
        chat.on_task_started();
        let final_answer = phase == MessagePhase::FinalAnswer;
        complete_assistant_message(&mut chat, "msg-final-single-line", "1", Some(phase));

        assert!(chat.bottom_pane.is_task_running());
        assert!(chat.bottom_pane.status_indicator_visible());
        // Keep the snapshot focused on the answer, excluding the separate timing summary.
        let history = drain_insert_history(&mut rx);
        if final_answer {
            handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);
            assert!(!chat.bottom_pane.status_indicator_visible());
        }

        let width: u16 = 40;
        let vt_height: u16 = 10;
        let ui_height = chat.desired_height(width);
        let viewport = Rect::new(0, vt_height - ui_height - 1, width, ui_height);
        let backend = VT100Backend::new(width, vt_height);
        let mut terminal =
            crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        terminal.set_viewport_area(viewport);

        for lines in history {
            crate::insert_history::insert_history_lines(&mut terminal, lines)
                .expect("insert history lines");
        }

        terminal
            .draw(|frame| chat.render(frame.area(), frame.buffer_mut()))
            .expect("draw final answer");
        assert_chatwidget_snapshot!(
            snapshot,
            normalize_snapshot_paths(terminal.backend().vt100().screen().contents())
        );
    }
}

#[tokio::test]
async fn ctrl_c_interrupt_pauses_active_goal_turn() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = start_active_goal_turn(&mut chat);

    chat.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));

    next_interrupt_op(&mut op_rx);
    assert_goal_paused_event(&mut rx, thread_id);
}

#[tokio::test]
async fn program_status_stays_working_when_input_acknowledges_an_active_goal() {
    use crate::terminal_program_status::ProgramStatus;

    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = start_active_goal_turn(&mut chat);
    let mut statuses = vec![chat.desired_program_status()];
    chat.on_task_complete(
        /*last_agent_message*/ None, /*completion*/ None, /*from_replay*/ false,
    );
    statuses.push(chat.desired_program_status());
    // App acknowledges input before the composer handles a non-interrupting key.
    chat.acknowledge_program_status();
    chat.handle_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    statuses.push(chat.desired_program_status());
    update_thread_goal(&mut chat, thread_id, AppThreadGoalStatus::Complete);
    statuses.push(chat.desired_program_status());
    chat.acknowledge_program_status();
    statuses.push(chat.desired_program_status());
    assert_eq!(
        statuses,
        [
            ProgramStatus::Working,
            ProgramStatus::Working,
            ProgramStatus::Working,
            ProgramStatus::Done,
            ProgramStatus::Idle,
        ]
    );
}

#[tokio::test]
async fn esc_interrupt_pauses_active_goal_turn() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.show_welcome_banner = false;
    let thread_id = start_active_goal_turn(&mut chat);

    chat.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    assert_matches!(rx.try_recv(), Ok(AppEvent::CodexOp(Op::Interrupt)));
    assert_goal_paused_event(&mut rx, thread_id);

    update_thread_goal(&mut chat, thread_id, AppThreadGoalStatus::Paused);
    let width = 80;
    let height = chat.desired_height(width);
    let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|f| chat.render(f.area(), f.buffer_mut()))
        .expect("draw goal paused footer");
    let snapshot = normalized_backend_snapshot(terminal.backend());
    assert_chatwidget_snapshot!("esc_interrupt_goal_paused_footer", snapshot);
}

#[tokio::test]
async fn request_user_input_interrupt_pauses_active_goal_turn() {
    for key_event in [
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        let thread_id = start_active_goal_turn(&mut chat);
        chat.handle_request_user_input_now(crate::bottom_pane::UserInputRequest {
            request_id: codex_app_server_protocol::RequestId::String("call-1".to_string()),
            thread_id,
            questions: Vec::new(),
            is_blocking: true,
        });

        chat.handle_key_event(key_event);

        assert_matches!(rx.try_recv(), Ok(AppEvent::CodexOp(Op::Interrupt)));
        assert_goal_paused_event(&mut rx, thread_id);
    }
}

fn start_active_goal_turn(chat: &mut ChatWidget) -> ThreadId {
    let thread_id = ThreadId::new();
    chat.set_feature_enabled(Feature::Goals, /*enabled*/ true);
    chat.thread_id = Some(thread_id);
    update_thread_goal(chat, thread_id, AppThreadGoalStatus::Active);
    chat.on_task_started();
    thread_id
}

pub(super) fn update_thread_goal(
    chat: &mut ChatWidget,
    thread_id: ThreadId,
    status: AppThreadGoalStatus,
) {
    let mut goal = test_thread_goal(
        status,
        /*token_budget*/ Some(50_000),
        /*tokens_used*/ 40_000,
    );
    let thread_id = thread_id.to_string();
    goal.thread_id = thread_id.clone();
    chat.handle_server_notification(
        ServerNotification::ThreadGoalUpdated(
            codex_app_server_protocol::ThreadGoalUpdatedNotification {
                thread_id,
                turn_id: None,
                goal,
            },
        ),
        /*replay_kind*/ None,
    );
}

fn assert_goal_paused_event(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
    thread_id: ThreadId,
) {
    assert_matches!(
        rx.try_recv(),
        Ok(AppEvent::SetThreadGoalStatus {
            thread_id: event_thread_id,
            status: AppThreadGoalStatus::Paused,
        }) if event_thread_id == thread_id
    );
}

#[tokio::test]
async fn unphased_stream_keeps_activity_visible_until_turn_completion() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");

    let whitespace = "\u{3000}\n";
    handle_agent_message_delta(&mut chat, whitespace);
    chat.on_commit_tick();
    assert!(drain_insert_history(&mut rx).is_empty());
    assert!(chat.bottom_pane.status_indicator_visible());
    complete_assistant_message(&mut chat, "msg-1", whitespace, /*phase*/ None);
    assert!(chat.bottom_pane.status_indicator_visible());

    chat.on_agent_message_delta("Checking the workbook.\n".to_string());
    chat.on_commit_tick();
    chat.on_commit_tick();
    assert!(chat.bottom_pane.status_indicator_visible());
    let working_row = |chat: &ChatWidget| {
        hook_status_frame(chat, /*width*/ 60)
            .lines()
            .find(|line| line.contains("Working"))
            .expect("visible working row")
            .to_owned()
    };
    chat.bottom_pane.set_vim_enabled(/*enabled*/ true);
    chat.handle_key_event(KeyCode::Insert.into());
    let mut hints = vec![working_row(&chat)];
    chat.handle_key_event(KeyCode::Esc.into());
    hints.push(working_row(&chat));
    chat.bottom_pane.set_vim_enabled(/*enabled*/ false);
    // A suppressed status row must still leave the interrupt shortcut in the footer.
    chat.bottom_pane.hide_status_indicator();
    let footer = |chat: &ChatWidget, width| {
        hook_status_frame(chat, width)
            .lines()
            .last()
            .unwrap()
            .to_owned()
    };
    assert!(!chat.bottom_pane.status_indicator_visible());
    hints.push(footer(&chat, 60));
    chat.apply_external_edit("Follow up".into());
    hints.push(footer(&chat, 60));
    hints.push(footer(&chat, 26));
    chat.apply_external_edit(String::new());
    chat.bottom_pane.set_vim_enabled(/*enabled*/ true);
    chat.handle_key_event(KeyCode::Insert.into());
    hints.push(footer(&chat, 60));
    chat.handle_key_event(KeyCode::Esc.into());
    hints.push(footer(&chat, 60));
    chat.bottom_pane.set_vim_enabled(/*enabled*/ false);
    assert_chatwidget_snapshot!("streaming_interrupt_hint", hints.join("\n"));
    complete_assistant_message(
        &mut chat,
        "msg-2",
        "Checking the workbook.",
        /*phase*/ None,
    );
    assert_chatwidget_snapshot!(
        "paused_unphased_message",
        hook_status_frame(&chat, /*width*/ 60)
    );
    handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);
    assert!(!chat.bottom_pane.status_indicator_visible());
}

#[tokio::test]
async fn stop_hook_retry_restores_working_after_final_answer() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");
    complete_assistant_message(&mut chat, "msg-1", "Done.", Some(MessagePhase::FinalAnswer));

    let prompt = ServerNotification::ItemCompleted(ItemCompletedNotification::new(
        String::new(),
        "turn-1".into(),
        AppServerThreadItemPayload::HookPrompt {
            id: "prompt-1".into(),
            fragments: vec![codex_app_server_protocol::HookPromptFragment {
                text: "Include test results.".into(),
                hook_run_id: "stop-1".into(),
            }],
        },
        /*started_at_ms*/ None,
        /*completed_at_ms*/ 0,
    ));
    chat.handle_server_notification(prompt.clone(), /*replay_kind*/ None);
    assert_chatwidget_snapshot!(
        "stop_hook_retry_working",
        hook_status_frame(&chat, /*width*/ 60)
    );

    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let replay = ReplayKind::ThreadSnapshot;
    replay_turn_started(&mut chat, replay);
    replay_agent_message(&mut chat, "msg-1", "Done.", replay);
    assert!(!chat.bottom_pane.status_indicator_visible());
    chat.handle_server_notification(prompt.clone(), Some(replay));
    assert!(chat.bottom_pane.status_indicator_visible());

    handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);
    chat.handle_server_notification(prompt, Some(replay));
    assert!(!chat.bottom_pane.status_indicator_visible());
}

#[tokio::test]
async fn final_answer_completion_restores_status_indicator_for_pending_steer() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());

    chat.on_task_started();
    assert_eq!(chat.bottom_pane.status_indicator_visible(), true);

    chat.on_agent_message_delta("Long output line 1\n".to_string());
    chat.on_commit_tick();
    drain_insert_history(&mut rx);
    chat.on_agent_message_delta("Long output line 2\n".to_string());
    chat.on_commit_tick();
    drain_insert_history(&mut rx);

    assert!(chat.bottom_pane.status_indicator_visible());
    chat.bottom_pane.hide_status_indicator();
    assert_eq!(chat.bottom_pane.is_task_running(), true);

    chat.bottom_pane.set_composer_text(
        "Please summarize the rest more briefly.".to_string(),
        Vec::new(),
        Vec::new(),
    );
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert_eq!(chat.input_queue.pending_steers.len(), 1);
    let items = match next_submit_op(&mut op_rx) {
        Op::UserTurn { items, .. } => items,
        other => panic!("expected Op::UserTurn, got {other:?}"),
    };
    assert_eq!(
        items,
        vec![UserInput::Text {
            text: "Please summarize the rest more briefly.".to_string(),
            text_elements: Vec::new(),
        }]
    );

    complete_assistant_message(
        &mut chat,
        "msg-final",
        "Long output line 1\nLong output line 2\n",
        Some(MessagePhase::FinalAnswer),
    );

    assert_eq!(chat.bottom_pane.status_indicator_visible(), true);
    assert_eq!(chat.bottom_pane.is_task_running(), true);

    complete_user_message(
        &mut chat,
        "user-steer",
        "Please summarize the rest more briefly.",
    );

    assert!(chat.input_queue.pending_steers.is_empty());
    assert_eq!(chat.bottom_pane.status_indicator_visible(), true);
    assert_eq!(chat.bottom_pane.is_task_running(), true);
}

fn streaming_status_frame(chat: &mut ChatWidget, now: Instant, with_tip: bool) -> String {
    let tip = with_tip.then(|| crate::turn_tip::TurnTip {
        line: Line::from("  └ Tip: Try /help.").into(),
        rendered: Default::default(),
    });
    if let Some(row) = chat.bottom_pane.status_widget_mut() {
        row.prepare_frame(now);
    }
    let view = chat.as_renderable_with_options(
        crate::bottom_pane::ComposerRenderOptions {
            working_tip: tip.as_ref(),
            ..Default::default()
        },
        /*backdrop_right_inset*/ 0,
        std::iter::empty(),
    );
    let width = 159;
    let mut terminal = Terminal::new(TestBackend::new(width, view.desired_height(width))).unwrap();
    terminal
        .draw(|f| view.render(f.area(), f.buffer_mut()))
        .unwrap();
    normalized_backend_snapshot(terminal.backend())
}

#[tokio::test]
async fn commentary_keeps_working_through_next_command() {
    for with_tip in [false, true] {
        for (initial, phase) in [
            ("", None),
            ("Checking", None),
            ("", Some(MessagePhase::Commentary)),
            ("Checking", Some(MessagePhase::Commentary)),
        ] {
            let (mut chat, mut rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
            handle_turn_started(&mut chat, "turn-1");
            let now = Instant::now();
            chat.bottom_pane
                .reset_status_timer(Duration::from_secs(/*secs*/ 49));
            let check_frame = |chat: &mut ChatWidget| {
                let frame = streaming_status_frame(chat, now, with_tip);
                assert!(
                    frame.contains("Working (49s • esc to interrupt)"),
                    "{frame}"
                );
                assert_eq!(frame.matches("to interrupt").count(), 1, "{frame}");
                assert_eq!(frame.contains("Tip: Try /help."), with_tip, "{frame}");
                frame
            };
            check_frame(&mut chat);
            let phased = phase.is_some();
            start_agent_message(&mut chat, initial, phase);
            check_frame(&mut chat);
            if initial.is_empty() {
                handle_agent_message_delta(&mut chat, "Checking");
            }
            assert!(check_frame(&mut chat).contains("Checking"));
            handle_agent_message_delta(&mut chat, " files.\n");
            check_frame(&mut chat);
            chat.on_commit_tick();
            check_frame(&mut chat);
            assert!(
                lines_to_single_string(&drain_insert_history(&mut rx).concat())
                    .contains("Checking files.")
            );
            let mut message = String::from("Checking files.\n");
            if phased {
                let more = "Checking the rest.\n";
                handle_agent_message_delta(&mut chat, more);
                message.push_str(more);
                check_frame(&mut chat);
                chat.on_commit_tick();
                check_frame(&mut chat);
            }
            complete_assistant_message(
                &mut chat,
                "msg-1",
                &message,
                Some(MessagePhase::Commentary),
            );
            check_frame(&mut chat);
            chat.on_commit_tick();
            check_frame(&mut chat);
            begin_exec(&mut chat, "call-1", "echo hi");
            check_frame(&mut chat);
            chat.handle_key_event(KeyCode::Esc.into());
            assert_eq!(
                std::iter::from_fn(|| rx.try_recv().ok())
                    .filter(|ev| matches!(ev, AppEvent::CodexOp(Op::Interrupt)))
                    .count(),
                1
            );
            handle_turn_interrupted(&mut chat, "turn-1");
            chat.on_commit_tick();
            assert!(!chat.bottom_pane.is_task_running());
            assert!(!chat.bottom_pane.status_indicator_visible());
        }
    }
}

#[tokio::test]
async fn long_answer_keeps_working_until_turn_completion() {
    for with_tip in [false, true] {
        let (mut chat, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
        handle_turn_started(&mut chat, "turn-1");
        let now = Instant::now();
        let text = "A long answer with several words. ".repeat(20);
        for delta in [text.as_str(), "."] {
            handle_agent_message_delta(&mut chat, delta);
            let frame = streaming_status_frame(&mut chat, now, with_tip);
            assert!(frame.contains("Working"), "{frame}");
            assert_eq!(frame.contains("Tip: Try /help."), with_tip);
            assert_eq!(frame.matches("esc to interrupt").count(), 1);
        }
        complete_assistant_message(
            &mut chat,
            "msg-1",
            &format!("{text}."),
            Some(MessagePhase::FinalAnswer),
        );
        assert!(chat.bottom_pane.status_indicator_visible());
        handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);
        assert!(!chat.bottom_pane.is_task_running());
        assert!(!streaming_status_frame(&mut chat, now, with_tip).contains("to interrupt"));
    }
}

#[tokio::test]
async fn final_answer_phase_after_queue_drain_keeps_working() {
    let (mut chat, mut rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");
    handle_agent_message_delta(&mut chat, "Done.\n");
    chat.on_commit_tick();
    assert!(!drain_insert_history(&mut rx).is_empty());
    assert!(chat.stream_controllers_idle());
    assert!(chat.bottom_pane.status_indicator_visible());
    complete_assistant_message(&mut chat, "msg-1", "Done.", Some(MessagePhase::FinalAnswer));
    chat.on_commit_tick();
    assert!(chat.bottom_pane.status_indicator_visible());
    assert!(chat.bottom_pane.is_task_running());
}

// Snapshot test: ChatWidget at very small heights (idle)
// Ensures overall layout behaves when terminal height is extremely constrained.
#[tokio::test]
async fn ui_snapshots_small_heights_idle() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    let (chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    for h in [1u16, 2, 3] {
        let name = format!("chat_small_idle_h{h}");
        let mut terminal = Terminal::new(TestBackend::new(40, h)).expect("create terminal");
        terminal
            .draw(|f| chat.render(f.area(), f.buffer_mut()))
            .expect("draw chat idle");
        assert_chatwidget_snapshot!(name, normalized_backend_snapshot(terminal.backend()));
    }
}

// Running state remains hidden when the terminal is too short to present it.
#[tokio::test]
async fn ui_small_heights_hide_running_state() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    let (idle_chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_turn_started(&mut chat, "turn-1");
    handle_agent_reasoning_delta(&mut chat, "**Thinking**");
    for h in [1u16, 2, 3] {
        let mut idle_terminal =
            Terminal::new(TestBackend::new(40, h)).expect("create idle terminal");
        idle_terminal
            .draw(|f| idle_chat.render(f.area(), f.buffer_mut()))
            .expect("draw idle chat");
        let mut terminal = Terminal::new(TestBackend::new(40, h)).expect("create terminal");
        terminal
            .draw(|f| chat.render(f.area(), f.buffer_mut()))
            .expect("draw chat running");
        assert_eq!(
            normalized_backend_snapshot(terminal.backend()),
            normalized_backend_snapshot(idle_terminal.backend()),
        );
    }
}

#[tokio::test]
#[serial]
async fn ambient_pet_stays_hidden_until_a_pet_is_selected() {
    use ratatui::layout::Rect;

    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_pet_image_support_for_tests(crate::pets::PetImageSupport::Supported(
        crate::pets::ImageProtocol::Kitty,
    ));
    assert!(chat.ambient_pet.is_none());

    crate::pets::write_test_pack(&chat.config.codex_home);
    chat.set_tui_pet(Some("codex".to_string()));

    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 60, /*height*/ 20,
    );
    let draw = chat
        .ambient_pet_draw(area, area.bottom(), /*shortcut_hud_area*/ None)
        .expect("ambient pet draw request");
    assert_eq!(draw.x, 51);
    assert_eq!(draw.y, 14);
    assert_eq!(draw.columns, 9);
    assert_eq!(draw.rows, 5);
    assert_eq!(
        draw.y.saturating_add(draw.rows),
        area.bottom().saturating_sub(/*rhs*/ 1)
    );

    handle_turn_started(&mut chat, "turn-1");
    handle_agent_reasoning_delta(&mut chat, "**Thinking**");
    let draw_with_status = chat
        .ambient_pet_draw(area, area.bottom(), /*shortcut_hud_area*/ None)
        .expect("ambient pet draw request with status");
    assert_eq!(draw_with_status.y, draw.y);
    assert_eq!(
        draw_with_status.y.saturating_add(draw_with_status.rows),
        area.bottom().saturating_sub(/*rhs*/ 1)
    );
}

#[tokio::test]
#[serial]
async fn ambient_pet_screen_bottom_anchor_uses_terminal_bottom() {
    use codex_config::types::TuiPetAnchor;
    use ratatui::layout::Rect;

    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    enable_test_ambient_pet(&mut chat);

    let terminal_area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 80, /*height*/ 24,
    );
    let composer_bottom_y = 20;
    let default_draw = chat
        .ambient_pet_draw(
            terminal_area,
            composer_bottom_y,
            /*shortcut_hud_area*/ None,
        )
        .expect("composer-anchored pet draw request");
    assert_eq!(default_draw.y, 14);

    chat.local_settings.tui.pet_anchor = TuiPetAnchor::ScreenBottom;
    let screen_bottom_draw = chat
        .ambient_pet_draw(
            terminal_area,
            composer_bottom_y,
            /*shortcut_hud_area*/ None,
        )
        .expect("screen-bottom anchored pet draw request");
    assert_eq!(screen_bottom_draw.y, 18);
}

#[tokio::test]
#[serial]
async fn ambient_pet_can_be_disabled() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.set_tui_pet(Some(crate::pets::DISABLED_PET_ID.to_string()));

    assert!(chat.ambient_pet.is_none());
}

#[tokio::test]
async fn added_history_uses_pet_adjusted_terminal_width() {
    #[derive(Debug)]
    struct WidthCell(std::sync::Arc<std::sync::atomic::AtomicU16>);

    impl HistoryCell for WidthCell {
        fn display_lines(&self, width: u16) -> Vec<Line<'static>> {
            self.0.store(width, std::sync::atomic::Ordering::Relaxed);
            if width == u16::MAX {
                Vec::new()
            } else {
                vec!["width-sensitive history".into()]
            }
        }

        fn raw_lines(&self) -> Vec<Line<'static>> {
            Vec::new()
        }
    }

    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    enable_test_ambient_pet(&mut chat);
    chat.last_rendered_width.set(Some(80));
    set_active_cell(
        &mut chat,
        Box::new(PlainHistoryCell::new(vec!["active response".into()])),
    );
    let width = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(0));

    chat.add_to_history(WidthCell(std::sync::Arc::clone(&width)));

    assert_eq!(width.load(std::sync::atomic::Ordering::Relaxed), 69);
    let backend = VT100Backend::new(/*width*/ 80, /*height*/ 4);
    let mut terminal = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
    terminal.set_viewport_area(Rect::new(
        /*x*/ 0, /*y*/ 3, /*width*/ 80, /*height*/ 1,
    ));
    for lines in drain_insert_history(&mut rx) {
        crate::insert_history::insert_history_lines(&mut terminal, lines)
            .expect("insert history lines");
    }
    insta::assert_snapshot!(terminal.backend().vt100().screen().contents().trim(), @r"
active response

width-sensitive history
");

    width.store(0, std::sync::atomic::Ordering::Relaxed);
    chat.set_raw_output_mode(/*enabled*/ true);
    chat.last_rendered_width.set(Some(12));
    chat.add_to_history(WidthCell(std::sync::Arc::clone(&width)));
    assert_eq!(width.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[tokio::test]
#[serial]
async fn ambient_pet_reserves_history_wrap_width() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    enable_test_ambient_pet(&mut chat);

    assert_eq!(chat.history_wrap_width(/*width*/ 80), 69);

    chat.set_tui_pet(Some(crate::pets::DISABLED_PET_ID.to_string()));

    assert_eq!(chat.history_wrap_width(/*width*/ 80), 80);
}

#[tokio::test]
#[serial]
async fn ambient_pet_reduces_stream_width_and_composer_text_width() {
    use ratatui::Terminal;

    let (mut with_pet, _with_pet_rx, _with_pet_op_rx) =
        make_chatwidget_manual(/*model_override*/ None).await;
    enable_test_ambient_pet(&mut with_pet);
    with_pet.last_rendered_width.set(Some(80));
    let stream_width_with_pet = with_pet.current_stream_width(/*reserved_cols*/ 2);

    let (mut disabled, _disabled_rx, _disabled_op_rx) =
        make_chatwidget_manual(/*model_override*/ None).await;
    disabled.set_tui_pet(Some(crate::pets::DISABLED_PET_ID.to_string()));
    disabled.last_rendered_width.set(Some(80));
    let stream_width_without_pet = disabled.current_stream_width(/*reserved_cols*/ 2);

    assert_eq!(
        stream_width_with_pet,
        crate::width::usable_content_width(/*total_width*/ 69, /*reserved_cols*/ 2)
    );
    assert_eq!(
        stream_width_without_pet,
        crate::width::usable_content_width(/*total_width*/ 80, /*reserved_cols*/ 2)
    );
    assert!(stream_width_with_pet < stream_width_without_pet);

    let draft =
        "Minim commodo esse elit Lorem exercitation elit ipsum proident labore. Esse culpa aliqua"
            .to_string();
    with_pet
        .bottom_pane
        .set_composer_text(draft.clone(), Vec::new(), Vec::new());
    disabled
        .bottom_pane
        .set_composer_text(draft, Vec::new(), Vec::new());

    let mut with_pet_terminal =
        Terminal::new(TestBackend::new(/*width*/ 80, /*height*/ 8)).expect("create terminal");
    with_pet_terminal
        .draw(|f| with_pet.render(f.area(), f.buffer_mut()))
        .expect("draw pet-enabled chat");
    let mut disabled_terminal =
        Terminal::new(TestBackend::new(/*width*/ 80, /*height*/ 8)).expect("create terminal");
    disabled_terminal
        .draw(|f| disabled.render(f.area(), f.buffer_mut()))
        .expect("draw disabled-pet chat");

    let pet_row = buffer_row_containing(with_pet_terminal.backend().buffer(), "Minim")
        .expect("pet-enabled composer row should render draft");
    let disabled_row = buffer_row_containing(disabled_terminal.backend().buffer(), "Minim")
        .expect("disabled-pet composer row should render draft");

    assert!(row_tail_is_blank(&pet_row, /*start_col*/ 69));
    assert!(!row_tail_is_blank(&disabled_row, /*start_col*/ 69));
}

#[tokio::test]
#[serial]
async fn sparkle_redraws_leave_the_sixel_pet_intact() -> std::io::Result<()> {
    use crate::test_backend::VT100Backend;
    use std::io::Write;

    let (mut chat, _rx, _ops) = make_chatwidget_manual(Some("gpt-6-astra")).await;
    chat.set_pet_image_support_for_tests(crate::pets::PetImageSupport::Supported(
        crate::pets::ImageProtocol::Sixel,
    ));
    chat.install_test_ambient_pet_for_tests(/*animations_enabled*/ false);
    chat.local_settings.tui.animations = true;
    chat.local_settings.tui.effects.starfield = true;
    crate::terminal_palette::with_test_default_colors(
        crate::terminal_probe::DefaultColors {
            fg: (230, 216, 255),
            bg: (36, 27, 53),
        },
        || {
            let area = ratatui::layout::Rect::new(0, 0, 80, 7);
            let mut terminal = crate::custom_terminal::Terminal::with_options(VT100Backend::new(
                area.width,
                area.height,
            ))?;
            terminal.set_viewport_area(area);
            terminal.draw(|frame| chat.render(area, frame.buffer_mut()))?;
            let pet = chat
                .ambient_pet_draw(area, area.bottom(), /*shortcut_hud_area*/ None)
                .unwrap()
                .area();
            // Like Sixel pixels, these cells are outside the text diff and
            // disappear if a glyph or an erase-to-end command crosses them.
            let marker = "#".repeat(usize::from(pet.width));
            for y in pet.y..pet.bottom() {
                write!(
                    terminal.backend_mut(),
                    "\x1b[{};{}H{marker}",
                    y + 1,
                    pet.x + 1
                )?;
            }
            let plain = terminal.backend().to_string();
            chat.bottom_pane
                .mark_fresh_task_for_sparkle("gpt-6-astra", &chat.local_settings.tui);
            terminal.draw(|frame| chat.render(area, frame.buffer_mut()))?;
            let active = terminal
                .backend()
                .vt100()
                .screen()
                .rows(0, area.width)
                .skip(usize::from(pet.y))
                .take(3)
                .collect::<Vec<_>>()
                .join("\n");
            chat.bottom_pane.dismiss_composer_sparkle();
            terminal.draw(|frame| chat.render(area, frame.buffer_mut()))?;
            assert_eq!(terminal.backend().to_string(), plain);
            assert_chatwidget_snapshot!("sixel_pet_with_stars", active);
            chat.disable_ambient_pet_for_session();
            terminal.draw(|frame| chat.render(area, frame.buffer_mut()))?;
            let screen = terminal.backend().vt100().screen();
            assert_eq!(
                screen.cell(pet.y, pet.x).unwrap().bgcolor(),
                screen.cell(pet.y, 0).unwrap().bgcolor()
            );
            Ok(())
        },
    )
}

fn buffer_row_containing(buffer: &ratatui::buffer::Buffer, text: &str) -> Option<String> {
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer.cell((x, y)).expect("cell should exist").symbol())
                .collect::<String>()
        })
        .find(|row| row.contains(text))
}

fn row_tail_is_blank(row: &str, start_col: usize) -> bool {
    row.chars().skip(start_col).all(char::is_whitespace)
}

#[tokio::test]
#[serial]
async fn ambient_pet_draw_uses_terminal_screen_area_not_short_inline_viewport() {
    use ratatui::layout::Rect;

    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let (tx, mut frames) = tokio::sync::broadcast::channel(1);
    chat.ambient_pet = Some(crate::pets::test_ambient_pet(
        FrameRequester::new(tx),
        /*animations_enabled*/ true,
    ));
    tokio::time::pause();
    handle_turn_started(&mut chat, "pet-turn");
    chat.pre_draw_tick();

    let screen = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 80, /*height*/ 24,
    );
    let short = Rect::new(
        /*x*/ 0, /*y*/ 21, /*width*/ 80, /*height*/ 3,
    );
    assert!(
        chat.ambient_pet_draw(short, screen.bottom(), /*shortcut_hud_area*/ None)
            .is_none()
    );
    assert!(
        chat.ambient_pet_draw(screen, screen.bottom(), Some(screen))
            .is_none()
    );
    let timeout = std::time::Duration::from_secs(1);
    assert!(tokio::time::timeout(timeout, frames.recv()).await.is_err());

    let draw = chat
        .ambient_pet_draw(screen, screen.bottom(), /*shortcut_hud_area*/ None)
        .expect("full terminal screen has room for the ambient pet");
    tokio::time::timeout(timeout, frames.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(draw.x, 71);
    assert_eq!(draw.y, 18);
}

#[tokio::test]
#[serial]
async fn ambient_pet_hides_notification_text_overlay() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    enable_test_ambient_pet(&mut chat);
    for (kind, label) in [
        (crate::pets::PetNotificationKind::Running, "Running"),
        (crate::pets::PetNotificationKind::Waiting, "Needs input"),
        (crate::pets::PetNotificationKind::Review, "Ready"),
        (crate::pets::PetNotificationKind::Failed, "Blocked"),
    ] {
        chat.set_ambient_pet_notification(kind, /*body*/ None);
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).expect("create terminal");
        terminal
            .draw(|f| chat.render(f.area(), f.buffer_mut()))
            .expect("draw ambient pet notification");
        assert!(
            !normalized_backend_snapshot(terminal.backend()).contains(label),
            "did not expect {label} notification text to render"
        );
    }
}

// Snapshot test: status widget + approval modal active together
// The modal takes precedence visually; this captures the layout with a running
// task (status indicator active) while an approval request is shown.
#[tokio::test]
async fn status_widget_and_approval_modal_snapshot() {
    use crate::approval_events::ExecApprovalRequestEvent;

    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    // Begin a running task so the status indicator would be active.
    handle_turn_started(&mut chat, "turn-1");
    // Provide a deterministic header for the status line.
    handle_agent_reasoning_delta(&mut chat, "**Analyzing**");

    // Now show an approval modal (e.g. exec approval).
    let ev = ExecApprovalRequestEvent {
        kind: Default::default(),
        call_id: "call-approve-exec".into(),
        approval_id: Some("call-approve-exec".into()),
        turn_id: "turn-approve-exec".into(),
        environment_id: None,
        command: vec!["echo".into(), "hello world".into()],
        cwd: test_path_buf("/tmp").abs(),
        reason: Some(
            "this is a test reason such as one that would be produced by the model".into(),
        ),
        network_approval_context: None,
        proposed_execpolicy_amendment: Some(ExecPolicyAmendment {
            command: vec!["echo".into(), "hello world".into()],
        }),
        proposed_network_policy_amendments: None,
        additional_permissions: None,
        available_decisions: None,
    };
    handle_exec_approval_request(&mut chat, "sub-approve-exec", ev);

    // Render at the widget's desired height and snapshot.
    let width: u16 = 100;
    let height = chat.desired_height(width);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
        .expect("create terminal");
    terminal
        .draw(|f| chat.render(f.area(), f.buffer_mut()))
        .expect("draw status + approval modal");
    assert_chatwidget_snapshot!(
        "status_widget_and_approval_modal",
        normalized_backend_snapshot(terminal.backend())
    );

    // An IME can display marked text at the hidden cursor. Both the full approval
    // and a later indicator-only update must leave it in the spacer above the hints.
    let mut terminal =
        crate::custom_terminal::Terminal::with_options(VT100Backend::new(width, height))
            .expect("terminal");
    let area = Rect::new(/*x*/ 0, /*y*/ 0, width, height);
    terminal.set_viewport_area(area);
    for indicator in ["◦", "•"] {
        terminal
            .draw(|frame| {
                chat.render(area, frame.buffer_mut());
                frame.buffer[(0, 0)].set_symbol(indicator);
                chat.park_approval_cursor(frame, area);
            })
            .expect("draw approval");
        let screen = terminal.backend().vt100().screen();
        assert!(screen.hide_cursor());
        assert_eq!(screen.cursor_position(), (height - 2, 1));
    }

    // The clipped fullscreen header leaves just two columns for a wide character.
    let compact = Rect::new(
        /*x*/ 0,
        height - 2,
        /*width*/ 8,
        /*height*/ 2,
    );
    terminal.set_viewport_area(compact);
    terminal
        .draw(|frame| {
            chat.bottom_pane_renderable(Default::default())
                .render(compact, frame.buffer_mut());
            chat.park_approval_cursor(frame, compact);
        })
        .expect("draw compact approval");
    let screen = terminal.backend().vt100().screen();
    assert!(screen.hide_cursor());
    assert_eq!(
        screen.cursor_position(),
        (compact.top(), compact.right() - 2)
    );
}

// Snapshot test: status widget active (StatusIndicatorView)
// Ensures the VT100 rendering of the status indicator is stable when active.
#[tokio::test]
async fn status_widget_active_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    // Activate the status indicator by simulating a task start.
    handle_turn_started(&mut chat, "turn-1");
    // Provide a deterministic header via a bold reasoning chunk.
    handle_agent_reasoning_delta(&mut chat, "**Analyzing**");
    // Render and snapshot.
    let height = chat.desired_height(/*width*/ 80);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, height))
        .expect("create terminal");
    terminal
        .draw(|f| chat.render(f.area(), f.buffer_mut()))
        .expect("draw status widget");
    assert_chatwidget_snapshot!(
        "status_widget_active",
        normalized_backend_snapshot(terminal.backend())
    );
}

#[tokio::test]
async fn stream_error_updates_status_indicator() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.bottom_pane.set_task_running(/*running*/ true);
    let msg = "Reconnecting... 2/5";
    let details = "Idle timeout waiting for SSE";
    handle_stream_error(&mut chat, msg, Some(details.to_string()));

    let cells = drain_insert_history(&mut rx);
    assert!(
        cells.is_empty(),
        "expected no history cell for StreamError event"
    );
    let status = chat
        .bottom_pane
        .status_widget()
        .expect("status indicator should be visible");
    assert_eq!(status.header(), msg);
    assert_eq!(status.details(), Some(details));
}

#[tokio::test]
async fn stream_error_restores_hidden_status_indicator() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();
    chat.on_agent_message_delta("Preamble line\n".to_string());
    chat.on_commit_tick();
    drain_insert_history(&mut rx);
    chat.bottom_pane.hide_status_indicator();

    let msg = "Reconnecting... 2/5";
    let details = "Idle timeout waiting for SSE";
    handle_stream_error(&mut chat, msg, Some(details.to_string()));

    let status = chat
        .bottom_pane
        .status_widget()
        .expect("status indicator should be visible");
    assert_eq!(status.header(), msg);
    assert_eq!(status.details(), Some(details));
}

#[tokio::test]
async fn warning_event_adds_warning_history_cell() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_warning(&mut chat, "test warning message");

    let cells = drain_insert_history_transcript(&mut rx);
    assert_eq!(cells.len(), 1, "expected one warning history cell");
    let rendered = lines_to_single_string(&cells[0]);
    assert!(
        rendered.contains("test warning message"),
        "warning cell missing content: {rendered}"
    );
}

#[tokio::test]
async fn unsupported_code_mode_warning_renders_as_warning_history_cell() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    handle_warning(
        &mut chat,
        "Code Mode is enabled in configuration, but model `gpt-5.4` does not advertise Code Mode support. This may degrade model performance. Disable `features.code_mode` and `features.code_mode_only`, or select a model whose metadata enables Code Mode.",
    );

    let cells = drain_insert_history_transcript(&mut rx);
    assert_eq!(cells.len(), 1, "expected one warning history cell");
    insta::assert_snapshot!(
        "unsupported_code_mode_warning",
        lines_to_single_string(&cells[0])
    );
}

#[tokio::test]
async fn repeated_model_metadata_warning_is_hidden_for_same_slug() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let warning = "Model metadata for `unknown-model` not found. Defaulting to fallback metadata; this can degrade performance and cause issues.";

    handle_warning(&mut chat, warning);
    handle_warning(&mut chat, warning);

    let cells = drain_insert_history_transcript(&mut rx);
    assert_eq!(cells.len(), 1, "expected one warning history cell");
    let rendered = lines_to_single_string(&cells[0]);
    assert!(
        rendered.contains("unknown-model"),
        "warning cell missing model slug: {rendered}"
    );
}

#[tokio::test]
async fn repeated_generic_warning_is_not_hidden() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    handle_warning(&mut chat, "test warning message");
    handle_warning(&mut chat, "test warning message");

    let cells = drain_insert_history(&mut rx);
    assert_eq!(cells.len(), 2, "expected both warning history cells");
}

#[tokio::test]
async fn status_line_invalid_items_warn_once() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.local_settings.tui.status_line = Some(vec![
        "model_name".to_string(),
        "bogus_item".to_string(),
        "lines_changed".to_string(),
        "bogus_item".to_string(),
    ]);
    chat.thread_id = Some(ThreadId::new());

    chat.refresh_status_line();
    let cells = drain_insert_history_transcript(&mut rx);
    assert_eq!(cells.len(), 1, "expected one warning history cell");
    let rendered = lines_to_single_string(&cells[0]);
    assert!(
        rendered.contains("bogus_item"),
        "warning cell missing invalid item content: {rendered}"
    );

    chat.refresh_status_line();
    let cells = drain_insert_history_transcript(&mut rx);
    assert!(
        cells.is_empty(),
        "expected invalid status line warning to emit only once"
    );
}

#[tokio::test]
async fn status_line_hostname_renders_current_machine_hostname() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.local_settings.tui.status_line = Some(vec!["hostname".to_string()]);

    chat.refresh_status_line();

    assert_eq!(status_line_text(&chat), codex_config::os_host_name());
    assert!(
        drain_insert_history(&mut rx).is_empty(),
        "hostname should be accepted as a status line item"
    );
}

#[tokio::test]
async fn status_line_context_used_renders_labeled_percent() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.local_settings.tui.status_line = Some(vec!["context-used".to_string()]);

    chat.refresh_status_line();

    assert_eq!(status_line_text(&chat), Some("Context 0% used".to_string()));
    assert!(
        drain_insert_history(&mut rx).is_empty(),
        "context-used should remain a valid status line item"
    );
}

#[tokio::test]
async fn status_line_context_remaining_renders_labeled_percent() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.local_settings.tui.status_line = Some(vec!["context-remaining".to_string()]);

    chat.refresh_status_line();

    assert_eq!(
        status_line_text(&chat),
        Some("Context 100% left".to_string())
    );
    assert!(
        drain_insert_history(&mut rx).is_empty(),
        "context-remaining should remain a valid status line item"
    );
}

#[tokio::test]
async fn status_line_legacy_context_usage_renders_context_used_percent() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.local_settings.tui.status_line = Some(vec!["context-usage".to_string()]);

    chat.refresh_status_line();

    assert_eq!(status_line_text(&chat), Some("Context 0% used".to_string()));
    assert!(
        drain_insert_history(&mut rx).is_empty(),
        "legacy context-usage should remain a valid status line item"
    );
}

#[tokio::test]
async fn status_line_estimated_thread_cost_fetches_and_renders_backend_estimate() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::Business);
    chat.local_settings.tui.status_line = Some(vec!["estimated-thread-cost".to_string()]);

    chat.refresh_status_line();
    assert_eq!(status_line_text(&chat), None);
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage {
            thread_id: requested_thread_id,
            request_id,
        }) => {
            assert_eq!(requested_thread_id, thread_id);
            request_id
        }
        event => panic!("expected estimated thread usage refresh, got {event:?}"),
    };

    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 46_000_000,
            estimated_usage_usd_micros: Some(1_820_000),
            groups: Vec::new(),
        })),
    ));
    assert_eq!(status_line_text(&chat), Some("~$1.82".to_string()));
    assert!(rx.try_recv().is_err(), "idle refresh must not poll");
}

#[tokio::test]
async fn status_line_thread_credits_fetches_and_renders_fractional_credits() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::Business);
    chat.local_settings.tui.status_line = Some(vec!["thread-credits".to_string()]);

    chat.refresh_status_line();
    assert_eq!(status_line_text(&chat), None);
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage {
            thread_id: requested_thread_id,
            request_id,
        }) => {
            assert_eq!(requested_thread_id, thread_id);
            request_id
        }
        event => panic!("expected thread credits refresh, got {event:?}"),
    };

    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 5_240_000,
            estimated_usage_usd_micros: Some(210_000),
            groups: Vec::new(),
        })),
    ));
    assert_eq!(status_line_text(&chat), Some("5.2 credits".to_string()));
    assert!(rx.try_recv().is_err(), "idle refresh must not poll");
}

#[tokio::test]
async fn status_line_thread_credits_and_cost_share_one_backend_request() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::Business);
    chat.local_settings.tui.status_line = Some(vec![
        "thread-credits".to_string(),
        "estimated-thread-cost".to_string(),
    ]);

    chat.refresh_status_line();
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected a shared thread usage refresh, got {event:?}"),
    };
    assert!(rx.try_recv().is_err(), "both items must share one request");

    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 5_200_000,
            estimated_usage_usd_micros: Some(210_000),
            groups: Vec::new(),
        })),
    ));
    assert_eq!(
        status_line_text(&chat),
        Some("5.2 credits · ~$0.21".to_string())
    );
    assert!(rx.try_recv().is_err(), "idle refresh must not poll");
}

#[tokio::test]
async fn status_line_thread_credits_remain_visible_when_usd_is_unavailable() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::Business);
    chat.local_settings.tui.status_line = Some(vec![
        "thread-credits".to_string(),
        "estimated-thread-cost".to_string(),
    ]);

    chat.refresh_status_line();
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected a shared thread usage refresh, got {event:?}"),
    };
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 5_200_000,
            estimated_usage_usd_micros: None,
            groups: Vec::new(),
        })),
    ));

    assert_eq!(status_line_text(&chat), Some("5.2 credits".to_string()));
    assert!(
        rx.try_recv().is_err(),
        "credits-only estimates must not trigger retries"
    );
}

#[tokio::test]
async fn terminal_title_thread_usage_fetches_and_renders_without_status_line() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::Business);
    chat.local_settings.tui.status_line = Some(Vec::new());
    chat.local_settings.tui.terminal_title = Some(vec![
        "thread-credits".to_string(),
        "estimated-thread-cost".to_string(),
    ]);

    chat.refresh_terminal_title();
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage {
            thread_id: requested_thread_id,
            request_id,
        }) => {
            assert_eq!(requested_thread_id, thread_id);
            request_id
        }
        event => panic!("expected title-only thread usage refresh, got {event:?}"),
    };
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 5_200_000,
            estimated_usage_usd_micros: Some(210_000),
            groups: Vec::new(),
        })),
    ));

    assert_eq!(
        chat.last_terminal_title,
        Some("5.2 credits | ~$0.21".to_string())
    );
    assert_eq!(status_line_text(&chat), None);
    assert!(rx.try_recv().is_err(), "title-only refresh must not poll");
}

#[tokio::test]
async fn terminal_title_thread_credits_remain_visible_when_usd_is_unavailable() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::Business);
    chat.local_settings.tui.status_line = Some(Vec::new());
    chat.local_settings.tui.terminal_title = Some(vec![
        "thread-credits".to_string(),
        "estimated-thread-cost".to_string(),
    ]);

    chat.refresh_terminal_title();
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected title-only thread usage refresh, got {event:?}"),
    };
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 5_200_000,
            estimated_usage_usd_micros: None,
            groups: Vec::new(),
        })),
    ));

    assert_eq!(chat.last_terminal_title, Some("5.2 credits".to_string()));
    assert!(
        rx.try_recv().is_err(),
        "credits-only title estimates must not trigger retries"
    );
}

#[tokio::test]
async fn terminal_title_and_status_line_share_one_thread_usage_request() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::Business);
    chat.local_settings.tui.status_line = Some(vec!["estimated-thread-cost".to_string()]);
    chat.local_settings.tui.terminal_title = Some(vec!["thread-credits".to_string()]);

    chat.refresh_status_surfaces();
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected a shared title/footer thread usage request, got {event:?}"),
    };
    assert!(
        rx.try_recv().is_err(),
        "title and footer must share one request"
    );
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 5_200_000,
            estimated_usage_usd_micros: Some(210_000),
            groups: Vec::new(),
        })),
    ));

    assert_eq!(chat.last_terminal_title, Some("5.2 credits".to_string()));
    assert_eq!(status_line_text(&chat), Some("~$0.21".to_string()));
}

#[tokio::test]
async fn status_line_estimated_thread_cost_avoids_unsupported_plan_requests() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::Pro);
    chat.local_settings.tui.status_line = Some(vec![
        "estimated-thread-cost".to_string(),
        "run-state".to_string(),
    ]);

    chat.refresh_status_line();

    assert_eq!(status_line_text(&chat), Some("Ready".to_string()));
    assert!(
        rx.try_recv().is_err(),
        "unsupported plans must not query usage"
    );
}

#[tokio::test]
async fn status_line_estimated_thread_cost_stops_after_backend_disables_feature() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::EnterpriseCbpAutomation);
    chat.local_settings.tui.status_line = Some(vec!["estimated-thread-cost".to_string()]);
    chat.refresh_status_line();
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected estimated thread usage refresh, got {event:?}"),
    };

    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Disabled),
    ));
    chat.refresh_thread_usage_after_turn();

    assert_eq!(status_line_text(&chat), None);
    assert!(rx.try_recv().is_err(), "disabled feature must not retry");
}

#[tokio::test]
async fn status_line_estimated_thread_cost_preserves_cached_amount_during_settlement() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::Business);
    chat.local_settings.tui.status_line = Some(vec!["estimated-thread-cost".to_string()]);
    chat.refresh_status_line();
    let initial_request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected initial thread usage refresh, got {event:?}"),
    };
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        initial_request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 46_000_000,
            estimated_usage_usd_micros: Some(1_820_000),
            groups: Vec::new(),
        })),
    ));

    chat.refresh_thread_usage_after_turn();
    let settlement_request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected post-turn thread usage refresh, got {event:?}"),
    };
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        settlement_request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 0,
            estimated_usage_usd_micros: Some(0),
            groups: Vec::new(),
        })),
    ));

    assert_eq!(status_line_text(&chat), Some("~$1.82".to_string()));
    assert!(
        rx.try_recv().is_err(),
        "settlement must not poll continuously"
    );
}

#[tokio::test]
async fn completed_turn_refreshes_estimated_thread_cost() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::Business);
    chat.local_settings.tui.status_line = Some(vec!["estimated-thread-cost".to_string()]);
    chat.refresh_status_line();

    let initial_request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected initial thread usage refresh, got {event:?}"),
    };
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        initial_request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 46_000_000,
            estimated_usage_usd_micros: Some(1_820_000),
            groups: Vec::new(),
        })),
    ));

    chat.on_task_complete(
        /*last_agent_message*/ None, /*completion*/ None, /*from_replay*/ false,
    );

    let request_id = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::RefreshThreadUsage {
                thread_id: requested_thread_id,
                request_id,
            } if requested_thread_id == thread_id => Some(request_id),
            _ => None,
        })
        .expect("completed turns should refresh estimated thread usage");
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 50_000_000,
            estimated_usage_usd_micros: Some(2_100_000),
            groups: Vec::new(),
        })),
    ));
    assert_eq!(status_line_text(&chat), Some("~$2.10".to_string()));
}

#[tokio::test]
async fn completed_turn_refreshes_credits_only_terminal_title() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::Business);
    chat.local_settings.tui.status_line = Some(Vec::new());
    chat.local_settings.tui.terminal_title = Some(vec!["thread-credits".to_string()]);
    chat.refresh_terminal_title();

    let initial_request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected title-only thread usage refresh, got {event:?}"),
    };
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        initial_request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 5_200_000,
            estimated_usage_usd_micros: None,
            groups: Vec::new(),
        })),
    ));

    chat.on_task_complete(
        /*last_agent_message*/ None, /*completion*/ None, /*from_replay*/ false,
    );

    let request_id = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::RefreshThreadUsage {
                thread_id: requested_thread_id,
                request_id,
            } if requested_thread_id == thread_id => Some(request_id),
            _ => None,
        })
        .expect("completed turns should refresh title-only thread usage");
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 6_200_000,
            estimated_usage_usd_micros: None,
            groups: Vec::new(),
        })),
    ));
    assert_eq!(chat.last_terminal_title, Some("6.2 credits".to_string()));
}

#[tokio::test]
async fn interrupted_turn_refreshes_estimated_thread_usage() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::Business);
    chat.local_settings.tui.status_line = Some(vec!["estimated-thread-cost".to_string()]);
    chat.refresh_status_line();

    let initial_request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected initial thread usage refresh, got {event:?}"),
    };
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        initial_request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 46_000_000,
            estimated_usage_usd_micros: Some(1_820_000),
            groups: Vec::new(),
        })),
    ));

    chat.on_interrupted_turn(TurnAbortReason::Interrupted);

    assert!(
        std::iter::from_fn(|| rx.try_recv().ok()).any(|event| {
            matches!(
                event,
                AppEvent::RefreshThreadUsage {
                    thread_id: requested_thread_id,
                    ..
                } if requested_thread_id == thread_id
            )
        }),
        "interrupted turns must refresh estimated thread usage"
    );
}

#[tokio::test]
async fn failed_turn_refreshes_estimated_thread_usage() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::Business);
    chat.local_settings.tui.status_line = Some(vec!["estimated-thread-cost".to_string()]);
    chat.refresh_status_line();

    let initial_request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected initial thread usage refresh, got {event:?}"),
    };
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        initial_request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 46_000_000,
            estimated_usage_usd_micros: Some(1_820_000),
            groups: Vec::new(),
        })),
    ));

    chat.handle_non_retry_error(
        "turn failed after generating tokens".to_string(),
        /*codex_error_info*/ None,
    );

    assert!(
        std::iter::from_fn(|| rx.try_recv().ok()).any(|event| {
            matches!(
                event,
                AppEvent::RefreshThreadUsage {
                    thread_id: requested_thread_id,
                    ..
                } if requested_thread_id == thread_id
            )
        }),
        "failed turns must refresh estimated thread usage"
    );
}

#[tokio::test]
async fn status_line_estimated_thread_cost_rejects_stale_thread_completions() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let previous_thread_id = ThreadId::new();
    let active_thread_id = ThreadId::new();
    chat.thread_id = Some(previous_thread_id);
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::Business);
    chat.local_settings.tui.status_line = Some(vec!["estimated-thread-cost".to_string()]);
    chat.refresh_status_line();
    let previous_request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected previous-thread usage refresh, got {event:?}"),
    };

    chat.thread_id = Some(active_thread_id);
    chat.refresh_status_line();
    let active_request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected active-thread usage refresh, got {event:?}"),
    };
    assert!(!chat.finish_thread_usage_refresh(
        previous_thread_id,
        previous_request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: previous_thread_id.to_string(),
            estimated_usage_credits_micros: 46_000_000,
            estimated_usage_usd_micros: Some(1_820_000),
            groups: Vec::new(),
        })),
    ));
    assert_eq!(status_line_text(&chat), None);

    assert!(chat.finish_thread_usage_refresh(
        active_thread_id,
        active_request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: active_thread_id.to_string(),
            estimated_usage_credits_micros: 1_000_000,
            estimated_usage_usd_micros: Some(400),
            groups: Vec::new(),
        })),
    ));
    assert_eq!(status_line_text(&chat), Some("~$0.0004".to_string()));
}

#[tokio::test]
async fn status_line_estimated_thread_cost_footer_snapshot() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.has_codex_backend_auth = true;
    chat.plan_type = Some(PlanType::Business);
    chat.show_welcome_banner = false;
    chat.local_settings.tui.status_line = Some(vec![
        "model-with-reasoning".to_string(),
        "thread-credits".to_string(),
        "estimated-thread-cost".to_string(),
    ]);
    chat.refresh_status_line();
    let request_id = match rx.try_recv() {
        Ok(AppEvent::RefreshThreadUsage { request_id, .. }) => request_id,
        event => panic!("expected estimated thread usage refresh, got {event:?}"),
    };
    assert!(chat.finish_thread_usage_refresh(
        thread_id,
        request_id,
        Ok(ThreadUsageOutcome::Available(ThreadUsage {
            native_usage_usd_micros: None,
            thread_id: thread_id.to_string(),
            estimated_usage_credits_micros: 5_200_000,
            estimated_usage_usd_micros: Some(210_000),
            groups: Vec::new(),
        })),
    ));

    let width = 80;
    let height = chat.desired_height(width);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("create terminal");
    terminal
        .draw(|frame| chat.render(frame.area(), frame.buffer_mut()))
        .expect("draw estimated-thread-cost footer");
    assert_chatwidget_snapshot!(
        "status_line_estimated_thread_cost_footer",
        normalized_backend_snapshot(terminal.backend())
    );
}

#[tokio::test]
async fn status_line_workspace_headline_renders_cached_value() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.local_settings.tui.status_line = Some(vec!["workspace-headline".to_string()]);
    chat.status_line_workspace_headline = Some("Workspace maintenance starts at 5pm".to_string());

    chat.refresh_status_line();

    assert_eq!(
        status_line_text(&chat),
        Some("Workspace maintenance starts at 5pm".to_string())
    );
    let state = serde_json::to_value(chat.statusline_state()).unwrap();
    assert_eq!(
        state["account"]["workspace"],
        serde_json::json!({"headline": "Workspace maintenance starts at 5pm"})
    );
    assert!(
        drain_insert_history(&mut rx).is_empty(),
        "workspace-headline should be a valid status line item"
    );
}

#[tokio::test]
async fn status_line_workspace_headline_omits_when_unavailable() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.local_settings.tui.status_line = Some(vec![
        "workspace-headline".to_string(),
        "run-state".to_string(),
    ]);

    chat.refresh_status_line();

    assert_eq!(status_line_text(&chat), Some("Ready".to_string()));
    assert!(
        drain_insert_history(&mut rx).is_empty(),
        "workspace-headline should be omitted without warning when no headline is cached"
    );
}

#[tokio::test]
async fn workspace_headline_update_applies_feature_disabled_result() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.local_settings.tui.status_line = Some(vec!["workspace-headline".to_string()]);
    chat.status_line_workspace_headline = Some("Old headline".to_string());
    let request_id = uuid::Uuid::new_v4();
    chat.status_line_workspace_headline_pending_request_id = Some(request_id);

    assert!(chat.set_status_line_workspace_headline(
        request_id,
        Ok(crate::workspace_messages::WorkspaceHeadlineFetchResult::FeatureDisabled),
    ));

    assert_eq!(status_line_text(&chat), None);
    assert!(chat.status_line_workspace_messages_disabled);
}

#[tokio::test]
async fn workspace_headline_update_applies_available_headline() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.local_settings.tui.status_line = Some(vec!["workspace-headline".to_string()]);
    let request_id = uuid::Uuid::new_v4();
    chat.status_line_workspace_headline_pending_request_id = Some(request_id);

    assert!(chat.set_status_line_workspace_headline(
        request_id,
        Ok(
            crate::workspace_messages::WorkspaceHeadlineFetchResult::Available(Some(
                "Fresh workspace headline".to_string(),
            ))
        ),
    ));

    assert_eq!(
        status_line_text(&chat),
        Some("Fresh workspace headline".to_string())
    );
    assert!(!chat.status_line_workspace_messages_disabled);
}

#[tokio::test]
async fn account_update_clears_workspace_headline_state() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.local_settings.tui.status_line = Some(vec!["workspace-headline".to_string()]);
    chat.status_line_workspace_headline = Some("Old workspace headline".to_string());
    chat.status_line_workspace_headline_pending_request_id = Some(uuid::Uuid::new_v4());
    chat.status_line_workspace_headline_last_requested_at = Some(Instant::now());
    chat.status_line_workspace_messages_disabled = true;

    chat.update_account_state(
        /*status_account_display*/ None, /*plan_type*/ None,
        /*has_chatgpt_account*/ false, /*has_codex_backend_auth*/ false,
    );

    assert_eq!(
        (
            status_line_text(&chat),
            chat.status_line_workspace_headline_pending_request_id,
            chat.status_line_workspace_headline_last_requested_at,
            chat.status_line_workspace_messages_disabled,
        ),
        (None, None, None, false)
    );
}

#[tokio::test]
async fn workspace_headline_fetch_allows_backend_auth_without_chatgpt_account() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.local_settings.tui.status_line = Some(vec!["workspace-headline".to_string()]);

    chat.update_account_state(
        /*status_account_display*/ None, /*plan_type*/ None,
        /*has_chatgpt_account*/ false, /*has_codex_backend_auth*/ true,
    );

    let request_id = take_workspace_headline_request_id(&mut rx);
    assert_eq!(
        chat.status_line_workspace_headline_pending_request_id,
        Some(request_id)
    );
}

#[tokio::test]
async fn replacement_widget_rejects_the_previous_widgets_workspace_headline() {
    let request_headline = async || {
        let (mut chat, mut rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.local_settings.tui.status_line = Some(vec!["workspace-headline".into()]);
        chat.has_codex_backend_auth = true;
        chat.refresh_status_line();
        (chat, take_workspace_headline_request_id(&mut rx))
    };
    let (_, stale) = request_headline().await;
    let (mut replacement, current) = request_headline().await;

    assert!(!replacement.set_status_line_workspace_headline(
        stale,
        Ok(crate::workspace_messages::WorkspaceHeadlineFetchResult::FeatureDisabled),
    ));
    assert!(replacement.is_pending_workspace_headline(current));
}

#[tokio::test]
async fn account_update_discards_stale_workspace_headline_results() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.local_settings.tui.status_line = Some(vec!["workspace-headline".to_string()]);

    chat.update_account_state(
        Some(StatusAccountDisplay::ChatGpt {
            email: Some("first@example.com".to_string()),
            plan: None,
            workspace: None,
        }),
        /*plan_type*/ None,
        /*has_chatgpt_account*/ true,
        /*has_codex_backend_auth*/ true,
    );
    let stale_request_id = take_workspace_headline_request_id(&mut rx);

    chat.update_account_state(
        Some(StatusAccountDisplay::ChatGpt {
            email: Some("second@example.com".to_string()),
            plan: None,
            workspace: None,
        }),
        /*plan_type*/ None,
        /*has_chatgpt_account*/ true,
        /*has_codex_backend_auth*/ true,
    );
    let current_request_id = take_workspace_headline_request_id(&mut rx);

    assert_ne!(stale_request_id, current_request_id);
    assert!(!chat.set_status_line_workspace_headline(
        stale_request_id,
        Ok(
            crate::workspace_messages::WorkspaceHeadlineFetchResult::Available(Some(
                "First account headline".to_string(),
            ))
        ),
    ));
    assert_eq!(
        (
            chat.status_line_workspace_headline.clone(),
            chat.status_line_workspace_headline_pending_request_id,
            chat.status_line_workspace_messages_disabled,
        ),
        (None, Some(current_request_id), false)
    );

    assert!(chat.set_status_line_workspace_headline(
        current_request_id,
        Ok(
            crate::workspace_messages::WorkspaceHeadlineFetchResult::Available(Some(
                "Second account headline".to_string(),
            ))
        ),
    ));
    assert!(!chat.set_status_line_workspace_headline(
        stale_request_id,
        Ok(crate::workspace_messages::WorkspaceHeadlineFetchResult::FeatureDisabled),
    ));
    assert_eq!(
        (
            status_line_text(&chat),
            chat.status_line_workspace_headline_pending_request_id,
            chat.status_line_workspace_messages_disabled,
        ),
        (Some("Second account headline".to_string()), None, false,)
    );
}

#[tokio::test]
async fn status_line_branch_state_resets_when_git_branch_disabled() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.status_line_branch = Some("main".to_string());
    chat.status_line_branch_pending = true;
    chat.status_line_branch_lookup_complete = true;
    chat.local_settings.tui.status_line = Some(vec!["model_name".to_string()]);

    chat.refresh_status_line();

    assert_eq!(chat.status_line_branch, None);
    assert!(!chat.status_line_branch_pending);
    assert!(!chat.status_line_branch_lookup_complete);
}

#[tokio::test]
async fn status_line_branch_refreshes_after_turn_complete() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    install_workspace_command_runner(&mut chat);
    chat.local_settings.tui.status_line = Some(vec!["git-branch".to_string()]);
    chat.status_line_branch_lookup_complete = true;
    chat.status_line_branch_pending = false;

    handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);

    assert!(chat.status_line_branch_pending);
}

#[tokio::test]
async fn status_line_branch_refreshes_after_interrupt() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    install_workspace_command_runner(&mut chat);
    chat.local_settings.tui.status_line = Some(vec!["git-branch".to_string()]);
    chat.status_line_branch_lookup_complete = true;
    chat.status_line_branch_pending = false;

    handle_turn_interrupted(&mut chat, "turn-1");

    assert!(chat.status_line_branch_pending);
}

fn install_workspace_command_runner(chat: &mut ChatWidget) {
    chat.workspace_command_runner = Some(std::sync::Arc::new(FooterCommandRunner));
}

struct FooterCommandRunner;

impl crate::workspace_command::WorkspaceCommandExecutor for FooterCommandRunner {
    fn run(
        &self,
        command: crate::workspace_command::WorkspaceCommand,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        crate::workspace_command::WorkspaceCommandOutput,
                        crate::workspace_command::WorkspaceCommandError,
                    >,
                > + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            let stdout = if command.argv[0] == "gh"
                && command.permission_profile.as_deref() == Some("work")
            {
                r#"{"number":42,"url":"https://github.com/openai/codex/pull/42","state":"OPEN"}"#
            } else {
                ""
            };
            Ok(crate::workspace_command::WorkspaceCommandOutput {
                exit_code: i32::from(stdout.is_empty()),
                stdout: stdout.into(),
                stderr: String::new(),
            })
        })
    }
}

#[tokio::test]
async fn interrupted_turn_clears_visible_running_hook() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();

    handle_hook_started(
        &mut chat,
        hook_started_run(
            "pre-tool-use:0:/tmp/hooks.json",
            codex_app_server_protocol::HookEventName::PreToolUse,
            Some("checking command policy"),
        ),
    );
    reveal_running_hooks(&mut chat);
    let before_interrupt = hook_status_frame(&chat, /*width*/ 80);

    handle_turn_interrupted(&mut chat, "turn-1");

    assert_chatwidget_snapshot!(
        "interrupted_turn_clears_visible_running_hook",
        format!(
            "before interrupt:\n{before_interrupt}\nafter interrupt:\n{}",
            hook_status_frame(&chat, /*width*/ 80)
        )
    );
}

#[tokio::test]
async fn completed_turn_clears_visible_running_hook() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();

    handle_hook_started(
        &mut chat,
        hook_started_run(
            "post-tool-use:0:/tmp/hooks.json",
            codex_app_server_protocol::HookEventName::PostToolUse,
            /*status_message*/ None,
        ),
    );
    reveal_running_hooks(&mut chat);
    let before_completion = hook_status_frame(&chat, /*width*/ 80);

    handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);

    assert_chatwidget_snapshot!(
        "completed_turn_clears_visible_running_hook",
        format!(
            "before completion:\n{before_completion}\nafter completion:\n{}",
            hook_status_frame(&chat, /*width*/ 80)
        )
    );
}

#[tokio::test]
async fn status_line_processing_tier_updates_with_selection() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.4")).await;
    set_fast_mode_test_catalog(&mut chat);
    chat.local_settings.tui.status_line = Some(vec!["fast-mode".to_string()]);
    chat.local_settings.tui.terminal_title = Some(vec!["fast-mode".to_string()]);

    chat.refresh_status_line();
    assert_eq!(status_line_text(&chat), Some("Standard".to_string()));

    chat.set_service_tier(Some(ServiceTier::Fast.request_value().to_string()));
    assert_eq!(status_line_text(&chat), Some("fast".to_string()));
    insta::assert_snapshot!(chat.last_terminal_title.as_deref().unwrap(), @"fast");

    chat.set_feature_enabled(Feature::FastMode, /*enabled*/ false);
    assert_eq!(
        (status_line_text(&chat), chat.last_terminal_title.clone()),
        (Some("Standard".to_string()), Some("Standard".to_string()))
    );
    chat.set_feature_enabled(Feature::FastMode, /*enabled*/ true);

    chat.set_model("gpt-5.2");
    chat.set_service_tier(Some(ServiceTier::Flex.request_value().to_string()));
    assert_eq!(status_line_text(&chat), Some("Flex".to_string()));
    for provider_id in [
        codex_model_provider_info::AMAZON_BEDROCK_PROVIDER_ID,
        "remote-only-provider",
    ] {
        chat.config.model_provider_id = provider_id.into();
        chat.refresh_status_line();
        assert_eq!(status_line_text(&chat), Some("Standard".to_string()));
    }
}

#[tokio::test]
async fn status_line_fast_mode_updates_on_model_change() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.4")).await;
    set_fast_mode_test_catalog(&mut chat);
    chat.local_settings.tui.status_line = Some(vec!["fast-mode".to_string()]);

    chat.refresh_status_line();
    assert_eq!(status_line_text(&chat), Some("Standard".to_string()));

    chat.set_model("gpt-5.2");
    assert_eq!(status_line_text(&chat), Some("Standard".to_string()));

    chat.set_model("gpt-5.4");
    assert_eq!(status_line_text(&chat), Some("Standard".to_string()));

    chat.set_model("uncatalogued-model");
    assert_eq!(status_line_text(&chat), Some("Standard".to_string()));
    chat.set_service_tier(Some(ServiceTier::Fast.request_value().to_string()));
    assert_eq!(status_line_text(&chat), Some("Standard".to_string()));
}

#[tokio::test]
async fn status_line_fast_mode_footer_snapshot() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.2")).await;
    set_fast_mode_test_catalog(&mut chat);
    chat.show_welcome_banner = false;
    chat.local_settings.tui.status_line = Some(vec![
        "model-with-reasoning".to_string(),
        "fast-mode".to_string(),
    ]);
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::High));
    chat.refresh_status_line();

    let width = 80;
    let height = chat.desired_height(width);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("create terminal");
    terminal
        .draw(|f| chat.render(f.area(), f.buffer_mut()))
        .expect("draw fast-mode footer");
    assert_chatwidget_snapshot!(
        "status_line_fast_mode_footer",
        normalized_backend_snapshot(terminal.backend())
    );
}

#[tokio::test]
async fn status_line_model_with_reasoning_includes_fast_for_fast_capable_models() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.4")).await;
    set_fast_mode_test_catalog(&mut chat);
    assert!(get_available_model(&chat, "gpt-5.4").supports_fast_mode());
    chat.config.cwd = test_project_path().abs();
    chat.local_settings.tui.status_line = Some(vec![
        "model-with-reasoning".to_string(),
        "context-used".to_string(),
        "current-dir".to_string(),
    ]);
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::XHigh));
    chat.set_service_tier(Some(ServiceTier::Fast.request_value().to_string()));
    let test_cwd = test_path_display("/tmp/project");

    assert_eq!(
        status_line_text(&chat),
        Some(format!("gpt-5.4 xhigh fast · Context 0% used · {test_cwd}"))
    );

    chat.set_model("gpt-5.2");
    chat.refresh_status_line();

    assert_eq!(
        status_line_text(&chat),
        Some(format!("gpt-5.2 xhigh · Context 0% used · {test_cwd}"))
    );
}

#[tokio::test]
async fn terminal_title_model_updates_on_model_change_without_manual_refresh() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.local_settings.tui.terminal_title = Some(vec!["model".to_string()]);
    chat.refresh_terminal_title();

    assert_chatwidget_snapshot!(
        "terminal_title_model_display_name",
        chat.last_terminal_title.as_deref().expect("terminal title")
    );

    chat.set_model("gpt-5.2");

    assert_eq!(chat.last_terminal_title, Some("gpt-5.2".to_string()));
}

#[tokio::test]
async fn status_line_and_terminal_title_reasoning_render_only_effort() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.4")).await;
    chat.local_settings.tui.status_line = Some(vec!["reasoning".to_string()]);
    chat.local_settings.tui.terminal_title = Some(vec!["reasoning".to_string()]);
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::XHigh));
    chat.set_service_tier(Some(ServiceTier::Fast.request_value().to_string()));

    chat.refresh_status_line();
    chat.refresh_terminal_title();

    assert_eq!(status_line_text(&chat), Some("xhigh".to_string()));
    assert_eq!(chat.last_terminal_title, Some("xhigh".to_string()));
}

#[tokio::test]
async fn status_line_reasoning_updates_on_mode_switch_without_manual_refresh() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.2")).await;
    chat.set_feature_enabled(Feature::CollaborationModes, /*enabled*/ true);
    chat.local_settings.tui.status_line = Some(vec!["reasoning".to_string()]);
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::High));

    assert_eq!(status_line_text(&chat), Some("high".to_string()));

    let plan_mask = collaboration_modes::plan_mask(chat.model_catalog.as_ref())
        .expect("expected plan collaboration mode");
    chat.set_collaboration_mask(plan_mask);

    assert_eq!(status_line_text(&chat), Some("medium".to_string()));
}

#[tokio::test]
async fn status_line_model_with_reasoning_updates_on_mode_switch_without_manual_refresh() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.2")).await;
    chat.set_feature_enabled(Feature::CollaborationModes, /*enabled*/ true);
    chat.local_settings.tui.status_line = Some(vec!["model-with-reasoning".to_string()]);
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::High));

    assert_eq!(status_line_text(&chat), Some("gpt-5.2 high".to_string()));

    let plan_mask = collaboration_modes::plan_mask(chat.model_catalog.as_ref())
        .expect("expected plan collaboration mode");
    chat.set_collaboration_mask(plan_mask);

    assert_eq!(status_line_text(&chat), Some("gpt-5.2 medium".to_string()));

    let default_mask = collaboration_modes::default_mask(chat.model_catalog.as_ref())
        .expect("expected default collaboration mode");
    chat.set_collaboration_mask(default_mask);

    assert_eq!(status_line_text(&chat), Some("gpt-5.2 high".to_string()));
}

#[tokio::test]
async fn status_line_model_with_reasoning_plan_mode_footer_snapshot() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.2")).await;
    chat.show_welcome_banner = false;
    chat.set_feature_enabled(Feature::CollaborationModes, /*enabled*/ true);
    chat.local_settings.tui.status_line = Some(vec!["model-with-reasoning".to_string()]);
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::High));

    let plan_mask = collaboration_modes::plan_mask(chat.model_catalog.as_ref())
        .expect("expected plan collaboration mode");
    chat.set_collaboration_mask(plan_mask);

    let width = 80;
    let height = chat.desired_height(width);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("create terminal");
    terminal
        .draw(|f| chat.render(f.area(), f.buffer_mut()))
        .expect("draw plan-mode footer");
    assert_chatwidget_snapshot!(
        "status_line_model_with_reasoning_plan_mode_footer",
        normalized_backend_snapshot(terminal.backend())
    );
}

#[tokio::test]
async fn renamed_thread_footer_title_snapshot() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.2")).await;
    chat.show_welcome_banner = false;
    chat.local_settings.tui.status_line = Some(vec![
        "model-with-reasoning".to_string(),
        "thread-title".to_string(),
    ]);
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::High));
    chat.refresh_status_line();

    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.handle_server_notification(
        ServerNotification::ThreadNameUpdated(
            codex_app_server_protocol::ThreadNameUpdatedNotification {
                thread_id: thread_id.to_string(),
                thread_name: Some("Roadmap cleanup".to_string()),
            },
        ),
        /*replay_kind*/ None,
    );

    let width = 80;
    let height = chat.desired_height(width);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("create terminal");
    terminal
        .draw(|f| chat.render(f.area(), f.buffer_mut()))
        .expect("draw renamed-thread footer");
    assert_chatwidget_snapshot!(
        "renamed_thread_footer_title",
        normalized_backend_snapshot(terminal.backend())
    );
}

#[tokio::test]
async fn status_line_model_with_reasoning_speed_footer_snapshots() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.4")).await;
    chat.show_welcome_banner = false;
    chat.config.cwd = test_project_path().abs();
    chat.local_settings.tui.status_line = Some(vec![
        "model-with-reasoning".to_string(),
        "context-used".to_string(),
        "current-dir".to_string(),
    ]);
    chat.local_settings.tui.terminal_title = Some(vec!["model-with-reasoning".to_string()]);
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::XHigh));
    set_chatgpt_auth(&mut chat);
    set_fast_mode_test_catalog(&mut chat);
    chat.set_feature_enabled(Feature::UltrafastMode, /*enabled*/ true);

    let mut preset = get_available_model(&chat, "gpt-5.4");
    let fast_tier = preset
        .service_tiers
        .iter_mut()
        .find(|tier| tier.id == ServiceTier::Fast.request_value())
        .expect("fast tier");
    fast_tier.name = "Fast".to_string();
    preset.service_tiers.extend([
        codex_protocol::openai_models::ModelServiceTier {
            id: "ultrafast".to_string(),
            name: "Ultrafast".to_string(),
            description: "Ultrafast processing".to_string(),
        },
        codex_protocol::openai_models::ModelServiceTier {
            id: "low_latency".to_string(),
            name: "Low Latency".to_string(),
            description: String::new(),
        },
    ]);
    set_test_model_catalog(&mut chat, vec![preset]);

    for (tier_id, tier_name, snapshot) in [
        (
            ServiceTier::Fast.request_value(),
            "Fast",
            "status_line_model_with_reasoning_fast_footer",
        ),
        (
            "ultrafast",
            "Ultrafast",
            "status_line_model_with_reasoning_ultrafast_footer",
        ),
    ] {
        chat.set_service_tier(Some(tier_id.to_string()));
        chat.refresh_status_line();
        chat.refresh_terminal_title();
        assert_eq!(
            chat.last_terminal_title.as_deref(),
            Some(format!("gpt-5.4 xhigh {tier_name}").as_str())
        );

        let width = 80;
        let height = chat.desired_height(width);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("create terminal");
        terminal
            .draw(|f| chat.render(f.area(), f.buffer_mut()))
            .expect("draw model-with-reasoning footer");
        assert_chatwidget_snapshot!(snapshot, normalized_backend_snapshot(terminal.backend()));
    }

    chat.local_settings.tui.status_line = Some(vec!["model-with-reasoning".to_string()]);
    chat.set_service_tier(Some(ServiceTier::Flex.request_value().to_string()));
    insta::assert_snapshot!(status_line_text(&chat).expect("status line"), @"gpt-5.4 xhigh flex");

    chat.set_service_tier(Some("low_latency".to_string()));
    insta::assert_snapshot!(status_line_text(&chat).expect("status line"), @"gpt-5.4 xhigh low latency");
}

#[tokio::test]
async fn status_line_model_with_reasoning_context_remaining_footer_snapshot() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.4")).await;
    set_fast_mode_test_catalog(&mut chat);
    assert!(get_available_model(&chat, "gpt-5.4").supports_fast_mode());
    chat.show_welcome_banner = false;
    chat.config.cwd = test_project_path().abs();
    chat.local_settings.tui.status_line = Some(vec![
        "model-with-reasoning".to_string(),
        "context-remaining".to_string(),
        "current-dir".to_string(),
    ]);
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::XHigh));
    chat.set_service_tier(Some(ServiceTier::Fast.request_value().to_string()));
    set_chatgpt_auth(&mut chat);
    set_fast_mode_test_catalog(&mut chat);
    assert!(get_available_model(&chat, "gpt-5.4").supports_fast_mode());
    chat.refresh_status_line();

    let width = 80;
    let height = chat.desired_height(width);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("create terminal");
    terminal
        .draw(|f| chat.render(f.area(), f.buffer_mut()))
        .expect("draw model-with-reasoning footer");
    assert_chatwidget_snapshot!(
        "status_line_model_with_reasoning_context_remaining_footer",
        normalized_backend_snapshot(terminal.backend())
    );
}

#[tokio::test]
async fn status_line_goal_active_token_budget_footer_snapshot() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.set_feature_enabled(Feature::Goals, /*enabled*/ true);
    chat.show_welcome_banner = false;
    chat.local_settings.tui.status_line = Some(vec!["model-name".to_string()]);
    chat.refresh_status_line();
    chat.handle_server_notification(
        ServerNotification::ThreadGoalUpdated(
            codex_app_server_protocol::ThreadGoalUpdatedNotification {
                thread_id: "thread-1".to_string(),
                turn_id: None,
                goal: test_thread_goal(
                    codex_app_server_protocol::ThreadGoalStatus::Active,
                    /*token_budget*/ Some(50_000),
                    /*tokens_used*/ 40_000,
                ),
            },
        ),
        /*replay_kind*/ None,
    );

    let width = 80;
    let height = chat.desired_height(width);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("create terminal");
    terminal
        .draw(|f| chat.render(f.area(), f.buffer_mut()))
        .expect("draw goal status footer");
    assert_chatwidget_snapshot!(
        "status_line_goal_active_token_budget_footer",
        normalized_backend_snapshot(terminal.backend())
    );
}

#[tokio::test]
async fn status_line_goal_complete_elapsed_footer_snapshot() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.set_feature_enabled(Feature::Goals, /*enabled*/ true);
    chat.show_welcome_banner = false;
    chat.local_settings.tui.status_line = Some(vec!["model-name".to_string()]);
    chat.refresh_status_line();
    let mut goal = test_thread_goal(
        codex_app_server_protocol::ThreadGoalStatus::Complete,
        /*token_budget*/ None,
        /*tokens_used*/ 40_000,
    );
    goal.time_used_seconds = 2 * 24 * 60 * 60 + 23 * 60 * 60 + 42 * 60;
    chat.handle_server_notification(
        ServerNotification::ThreadGoalUpdated(
            codex_app_server_protocol::ThreadGoalUpdatedNotification {
                thread_id: "thread-1".to_string(),
                turn_id: None,
                goal,
            },
        ),
        /*replay_kind*/ None,
    );

    let width = 80;
    let height = chat.desired_height(width);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("create terminal");
    terminal
        .draw(|f| chat.render(f.area(), f.buffer_mut()))
        .expect("draw goal status footer");
    assert_chatwidget_snapshot!(
        "status_line_goal_complete_elapsed_footer",
        normalized_backend_snapshot(terminal.backend())
    );
}

#[tokio::test]
async fn session_configured_clears_goal_status_footer() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.4")).await;
    chat.set_feature_enabled(Feature::Goals, /*enabled*/ true);
    chat.handle_server_notification(
        ServerNotification::ThreadGoalUpdated(
            codex_app_server_protocol::ThreadGoalUpdatedNotification {
                thread_id: "thread-1".to_string(),
                turn_id: None,
                goal: test_thread_goal(
                    codex_app_server_protocol::ThreadGoalStatus::Active,
                    /*token_budget*/ Some(50_000),
                    /*tokens_used*/ 40_000,
                ),
            },
        ),
        /*replay_kind*/ None,
    );
    assert_eq!(
        chat.current_goal_status_indicator,
        Some(GoalStatusIndicator::Active {
            usage: Some("40K / 50K".to_string())
        })
    );
    chat.turn_lifecycle
        .budget_limited_turn_ids
        .insert("turn-1".to_string());

    let rollout_file = NamedTempFile::new().unwrap();
    chat.handle_thread_session(crate::session_state::ThreadSessionState {
        read_only_history: false,
        thread_settings_confirmed: true,
        confirmed_permissions: None,
        default_environment_cwd: None,
        daybreak_enabled: false,
        windows_sandbox_host: crate::app::WindowsSandboxHost::Local,
        thread_id: ThreadId::new(),
        forked_from_id: None,
        fork_parent_title: None,
        thread_name: None,
        model: "gpt-5.4".to_string(),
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
    });

    assert_eq!(chat.current_goal_status_indicator, None);
    assert!(chat.turn_lifecycle.budget_limited_turn_ids.is_empty());
}

#[tokio::test]
async fn thread_goal_update_for_other_thread_is_ignored() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.4")).await;
    chat.set_feature_enabled(Feature::Goals, /*enabled*/ true);
    chat.thread_id = Some(ThreadId::new());
    let other_thread_id = ThreadId::new().to_string();
    let mut goal = test_thread_goal(
        codex_app_server_protocol::ThreadGoalStatus::BudgetLimited,
        /*token_budget*/ Some(50_000),
        /*tokens_used*/ 50_000,
    );
    goal.thread_id = other_thread_id.clone();

    chat.handle_server_notification(
        ServerNotification::ThreadGoalUpdated(
            codex_app_server_protocol::ThreadGoalUpdatedNotification {
                thread_id: other_thread_id,
                turn_id: Some("turn-other".to_string()),
                goal,
            },
        ),
        /*replay_kind*/ None,
    );

    assert_eq!(chat.current_goal_status_indicator, None);
    assert!(chat.current_goal_status.is_none());
    assert!(chat.turn_lifecycle.budget_limited_turn_ids.is_empty());
}

#[test]
fn goal_status_indicator_formats_statuses_and_budgets() {
    assert_eq!(
        goal_status_indicator_from_app_goal(&test_thread_goal(
            codex_app_server_protocol::ThreadGoalStatus::Active,
            /*token_budget*/ Some(50_000),
            /*tokens_used*/ 40_000,
        )),
        Some(GoalStatusIndicator::Active {
            usage: Some("40K / 50K".to_string()),
        })
    );
    assert_eq!(
        goal_status_indicator_from_app_goal(&test_thread_goal(
            codex_app_server_protocol::ThreadGoalStatus::Active,
            /*token_budget*/ None,
            /*tokens_used*/ 0,
        )),
        Some(GoalStatusIndicator::Active {
            usage: Some("30m".to_string()),
        })
    );
    assert_eq!(
        goal_status_indicator_from_app_goal(&test_thread_goal(
            codex_app_server_protocol::ThreadGoalStatus::Blocked,
            /*token_budget*/ None,
            /*tokens_used*/ 0,
        )),
        Some(GoalStatusIndicator::Blocked)
    );
    assert_eq!(
        goal_status_indicator_from_app_goal(&test_thread_goal(
            codex_app_server_protocol::ThreadGoalStatus::UsageLimited,
            /*token_budget*/ None,
            /*tokens_used*/ 0,
        )),
        Some(GoalStatusIndicator::UsageLimited)
    );
    assert_eq!(
        goal_status_indicator_from_app_goal(&test_thread_goal(
            codex_app_server_protocol::ThreadGoalStatus::BudgetLimited,
            /*token_budget*/ Some(50_000),
            /*tokens_used*/ 51_000,
        )),
        Some(GoalStatusIndicator::BudgetLimited {
            usage: Some("51K / 50K tokens".to_string()),
        })
    );
    assert_eq!(
        goal_status_indicator_from_app_goal(&test_thread_goal(
            codex_app_server_protocol::ThreadGoalStatus::BudgetLimited,
            /*token_budget*/ None,
            /*tokens_used*/ 0,
        )),
        Some(GoalStatusIndicator::BudgetLimited { usage: None })
    );
    assert_eq!(
        goal_status_indicator_from_app_goal(&test_thread_goal(
            codex_app_server_protocol::ThreadGoalStatus::Complete,
            /*token_budget*/ Some(50_000),
            /*tokens_used*/ 40_000,
        )),
        Some(GoalStatusIndicator::Complete {
            usage: Some("40K tokens".to_string()),
        })
    );
}

#[test]
fn goal_status_indicator_line_formats_goal_text() {
    let cases = [
        (
            GoalStatusIndicator::Active {
                usage: Some("4K / 5K".to_string()),
            },
            "Pursuing goal (4K / 5K)",
        ),
        (
            GoalStatusIndicator::BudgetLimited {
                usage: Some("4K / 5K tokens".to_string()),
            },
            "Goal unmet (4K / 5K tokens)",
        ),
        (GoalStatusIndicator::Paused, "Goal paused (/goal resume)"),
        (GoalStatusIndicator::Blocked, "Goal stalled (/goal resume)"),
        (
            GoalStatusIndicator::UsageLimited,
            "Goal hit usage limits (/goal resume)",
        ),
        (
            GoalStatusIndicator::BudgetLimited { usage: None },
            "Goal abandoned",
        ),
        (
            GoalStatusIndicator::Complete {
                usage: Some("10h 12m".to_string()),
            },
            "Goal achieved (10h 12m)",
        ),
        (
            GoalStatusIndicator::Complete { usage: None },
            "Goal achieved",
        ),
    ];

    for (indicator, expected) in cases {
        let line =
            goal_status_indicator_line(Some(&indicator)).expect("goal indicator should render");
        let actual = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert_eq!(expected, actual);
    }
}

fn test_thread_goal(
    status: codex_app_server_protocol::ThreadGoalStatus,
    token_budget: Option<i64>,
    tokens_used: i64,
) -> codex_app_server_protocol::ThreadGoal {
    codex_app_server_protocol::ThreadGoal {
        thread_id: "thread-1".to_string(),
        objective: "Keep improving the benchmark".to_string(),
        status,
        token_budget,
        tokens_used,
        time_used_seconds: 30 * 60,
        created_at: 0,
        updated_at: 0,
    }
}

#[tokio::test]
async fn runtime_metrics_websocket_timing_logs_and_final_separator_sums_totals() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::RuntimeMetrics, /*enabled*/ true);

    chat.on_task_started();
    chat.apply_runtime_metrics_delta(RuntimeMetricsSummary {
        responses_api_engine_iapi_ttft_ms: 120,
        responses_api_engine_service_tbt_ms: 50.0,
        ..RuntimeMetricsSummary::default()
    });

    let first_log = drain_insert_history(&mut rx)
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .find(|line| line.contains("WebSocket timing:"))
        .expect("expected websocket timing log");
    assert!(first_log.contains("TTFT: 120ms (iapi)"));
    assert!(first_log.contains("TBT: 50ms (service)"));

    chat.apply_runtime_metrics_delta(RuntimeMetricsSummary {
        responses_api_engine_iapi_ttft_ms: 80,
        ..RuntimeMetricsSummary::default()
    });

    let second_log = drain_insert_history(&mut rx)
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .find(|line| line.contains("WebSocket timing:"))
        .expect("expected websocket timing log");
    assert!(second_log.contains("TTFT: 80ms (iapi)"));

    chat.on_task_complete(
        /*last_agent_message*/ None, /*completion*/ None, /*from_replay*/ false,
    );
    let mut final_separator = None;
    while let Ok(event) = rx.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = event {
            final_separator = Some(lines_to_single_string(&cell.display_lines(/*width*/ 300)));
        }
    }
    let final_separator = final_separator.expect("expected final separator with runtime metrics");
    assert!(final_separator.contains("TTFT: 80ms (iapi)"));
    assert!(final_separator.contains("TBT: 50ms (service)"));
}

#[tokio::test]
async fn multiple_agent_messages_in_single_turn_emit_multiple_headers() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    // Begin turn
    handle_turn_started(&mut chat, "turn-1");

    // First finalized assistant message
    complete_assistant_message(&mut chat, "msg-first", "First message", /*phase*/ None);

    // Second finalized assistant message in the same turn
    complete_assistant_message(
        &mut chat,
        "msg-second",
        "Second message",
        /*phase*/ None,
    );

    // End turn
    handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);

    let cells = drain_insert_history(&mut rx);
    let combined: String = cells
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect();
    assert!(
        combined.contains("First message"),
        "missing first message: {combined}"
    );
    assert!(
        combined.contains("Second message"),
        "missing second message: {combined}"
    );
    let first_idx = combined.find("First message").unwrap();
    let second_idx = combined.find("Second message").unwrap();
    assert!(first_idx < second_idx, "messages out of order: {combined}");
}

#[tokio::test]
async fn final_reasoning_then_message_without_deltas_are_rendered() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    // No deltas; only final reasoning followed by final message.
    handle_agent_reasoning_final(&mut chat);
    complete_assistant_message(
        &mut chat,
        "msg-result",
        "Here is the result.",
        /*phase*/ None,
    );

    // Drain history and snapshot the combined visible content.
    let cells = drain_insert_history(&mut rx);
    let combined = cells
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<String>();
    assert_chatwidget_snapshot!(
        "final_reasoning_then_message_without_deltas_are_rendered",
        combined
    );
}

#[tokio::test]
async fn deltas_then_same_final_message_are_rendered_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    // Stream some reasoning deltas first.
    handle_agent_reasoning_delta(&mut chat, "I will ");
    handle_agent_reasoning_delta(&mut chat, "first analyze the ");
    handle_agent_reasoning_delta(&mut chat, "request.");
    handle_agent_reasoning_final(&mut chat);

    // Then stream answer deltas, followed by the exact same final message.
    handle_agent_message_delta(&mut chat, "Here is the ");
    handle_agent_message_delta(&mut chat, "result.");

    complete_assistant_message(
        &mut chat,
        "msg-result",
        "Here is the result.",
        /*phase*/ None,
    );

    // Snapshot the combined visible content to ensure we render as expected
    // when deltas are followed by the identical final message.
    let cells = drain_insert_history(&mut rx);
    let combined = cells
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<String>();
    assert_chatwidget_snapshot!(
        "deltas_then_same_final_message_are_rendered_snapshot",
        combined
    );
}

#[tokio::test]
async fn unterminated_prose_is_visible_before_completion() {
    for mode in [ModeKind::Default, ModeKind::Plan] {
        let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        if mode == ModeKind::Plan {
            chat.set_feature_enabled(Feature::CollaborationModes, /*enabled*/ true);
            let mask = collaboration_modes::mask_for_kind(chat.model_catalog.as_ref(), mode)
                .expect("plan collaboration mask");
            chat.set_collaboration_mask(mask);
        }
        chat.last_rendered_width.set(Some(26));
        chat.on_task_started();
        let (frame_requester, mut draw_rx) = FrameRequester::test_channel();
        chat.frame_requester = frame_requester;
        for delta in ["100 200 300 400 ", "500 600 700 800 ", "900 1000 1100 1200"] {
            if mode == ModeKind::Plan {
                chat.on_plan_delta(delta.to_string());
            } else {
                chat.handle_streaming_delta(delta.to_string());
            }
        }

        assert!(draw_rx.try_recv().is_ok());
        assert_eq!(
            chat.bottom_pane.status_indicator_visible(),
            mode != ModeKind::Plan
        );
        let snapshot = if mode == ModeKind::Plan {
            assert_eq!(
                chat.plan_stream_controller.as_ref().unwrap().queued_lines(),
                0
            );
            "unterminated_plan_prose_preview"
        } else {
            assert_eq!(chat.stream_controller.as_ref().unwrap().queued_lines(), 0);
            "unterminated_agent_prose_preview"
        };
        let cell = chat.transcript.active_cell.as_ref().unwrap();
        assert_chatwidget_snapshot!(
            snapshot,
            lines_to_single_string(&cell.display_lines(/*width*/ 26))
        );
        let preview = cell.display_lines(/*width*/ 26);
        if mode == ModeKind::Plan {
            chat.on_plan_delta(" | partial row".to_string());
        } else {
            chat.handle_streaming_delta(" | partial row".to_string());
        }
        assert_eq!(
            chat.transcript
                .active_cell
                .as_ref()
                .unwrap()
                .display_lines(/*width*/ 26),
            preview,
        );
    }
}

#[tokio::test]
async fn unterminated_agent_delta_does_not_redraw_unchanged_stream_tail() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.handle_streaming_delta("| Step | Owner |\n".to_string());
    assert!(chat.active_cell_is_stream_tail());
    let revision = chat.transcript.active_cell_revision;

    let (frame_requester, mut draw_rx) = FrameRequester::test_channel();
    chat.frame_requester = frame_requester;
    chat.handle_streaming_delta("| partial".to_string());

    assert_eq!(chat.transcript.active_cell_revision, revision);
    assert!(matches!(
        draw_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn newline_agent_delta_redraws_stream_tail_after_noop_catch_up() {
    let (frame_requester, mut draw_rx) = FrameRequester::test_channel();
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual_with_auth(
        /*model_override*/ None,
        /*has_chatgpt_account*/ false,
        /*has_codex_backend_auth*/ false,
        frame_requester,
    )
    .await;
    chat.on_task_started();
    chat.handle_streaming_delta("Earlier line\n".to_string());
    chat.on_commit_tick();
    assert!(chat.bottom_pane.status_indicator_visible());
    while draw_rx.try_recv().is_ok() {}

    chat.handle_streaming_delta("Intro line\n| Step | Owner |\n".to_string());

    assert!(chat.active_cell_is_stream_tail());
    assert!(
        draw_rx.try_recv().is_ok(),
        "expected the changed assistant stream tail to schedule a redraw",
    );
}

#[tokio::test]
async fn newline_plan_delta_redraws_stream_tail_after_noop_catch_up() {
    let (frame_requester, mut draw_rx) = FrameRequester::test_channel();
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual_with_auth(
        /*model_override*/ Some("gpt-5"),
        /*has_chatgpt_account*/ false,
        /*has_codex_backend_auth*/ false,
        frame_requester,
    )
    .await;
    chat.set_feature_enabled(Feature::CollaborationModes, /*enabled*/ true);
    let plan_mask = collaboration_modes::mask_for_kind(chat.model_catalog.as_ref(), ModeKind::Plan)
        .expect("expected plan collaboration mask");
    chat.set_collaboration_mask(plan_mask);
    chat.on_task_started();
    chat.on_plan_delta("Earlier line\n".to_string());
    chat.on_commit_tick();
    assert!(!chat.bottom_pane.status_indicator_visible());
    while draw_rx.try_recv().is_ok() {}

    chat.on_plan_delta("Intro line\n| Step | Owner |\n".to_string());

    assert!(chat.active_cell_is_stream_tail());
    assert!(
        draw_rx.try_recv().is_ok(),
        "expected the changed plan stream tail to schedule a redraw",
    );
}

#[tokio::test]
async fn regular_commit_tick_clears_orphaned_plan_stream_tail() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5")).await;
    chat.set_feature_enabled(Feature::CollaborationModes, /*enabled*/ true);
    let plan_mask = collaboration_modes::mask_for_kind(chat.model_catalog.as_ref(), ModeKind::Plan)
        .expect("expected plan collaboration mask");
    chat.set_collaboration_mask(plan_mask);
    chat.on_task_started();
    chat.on_plan_delta("| Step | Owner |\n".to_string());
    assert!(chat.active_cell_is_stream_tail());

    chat.on_task_started();
    assert!(chat.active_cell_is_stream_tail());
    chat.on_commit_tick();

    assert!(!chat.active_cell_is_stream_tail());
}

#[tokio::test]
async fn reasoning_delta_redraws_when_latest_usable_line_changes() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let (frame_requester, mut draw_rx) = FrameRequester::test_channel();
    chat.frame_requester = frame_requester;

    chat.on_agent_reasoning_delta("**Checking".to_string());
    assert!(matches!(
        draw_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(chat.reasoning_header, None);

    chat.on_agent_reasoning_delta(" files**".to_string());
    assert!(draw_rx.try_recv().is_ok());
    assert_eq!(
        chat.reasoning_header.as_ref().unwrap().text,
        "Checking files"
    );

    chat.on_agent_reasoning_delta("\nPreparing a response".to_string());
    assert!(draw_rx.try_recv().is_ok());
    assert_eq!(
        chat.reasoning_header.as_ref().unwrap().text,
        "Preparing a response"
    );
    chat.on_agent_reasoning_delta("".to_string());
    assert!(matches!(
        draw_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn reasoning_delta_does_not_double_schedule_visible_status_redraw() {
    let (frame_requester, mut draw_rx) = FrameRequester::test_channel();
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual_with_auth(
        /*model_override*/ None,
        /*has_chatgpt_account*/ false,
        /*has_codex_backend_auth*/ false,
        frame_requester,
    )
    .await;
    chat.on_task_started();
    assert!(chat.bottom_pane.status_indicator_visible());
    while draw_rx.try_recv().is_ok() {}

    chat.on_agent_reasoning_delta("**Checking files**".to_string());

    assert_eq!(
        chat.reasoning_header.as_ref().unwrap().text,
        "Checking files"
    );
    assert!(draw_rx.try_recv().is_ok());
    assert!(matches!(
        draw_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn reasoning_delta_restores_recreated_status_indicator_header() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.on_task_started();
    chat.on_agent_reasoning_delta("**Checking files**".to_string());

    chat.on_agent_message_delta("Preamble line\n".to_string());
    chat.on_commit_tick();
    drain_insert_history(&mut rx);
    chat.bottom_pane.hide_status_indicator();

    begin_unified_exec_startup(&mut chat, "call-1", "proc-1", "sleep 2");
    let status = chat
        .bottom_pane
        .status_widget()
        .expect("status indicator should be recreated");
    assert_eq!(status.header(), "Checking files");

    chat.on_agent_reasoning_delta(" and preparing a response".to_string());

    let status = chat
        .bottom_pane
        .status_widget()
        .expect("status indicator should remain visible");
    assert_eq!(status.header(), "Checking files and preparing a response");

    let width: u16 = 80;
    let height = chat.desired_height(width);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
        .expect("create terminal");
    terminal
        .draw(|frame| chat.render(frame.area(), frame.buffer_mut()))
        .expect("draw restored reasoning status");
    assert_chatwidget_snapshot!(
        "reasoning_delta_restores_recreated_status_indicator",
        normalized_backend_snapshot(terminal.backend())
    );
}

#[tokio::test]
async fn user_prompt_submit_app_server_hook_notifications_render_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.handle_server_notification(
        ServerNotification::HookStarted(AppServerHookStartedNotification {
            thread_id: ThreadId::new().to_string(),
            turn_id: Some("turn-1".to_string()),
            run: AppServerHookRunSummary {
                id: "user-prompt-submit:0:/tmp/hooks.json".to_string(),
                event_name: AppServerHookEventName::UserPromptSubmit,
                handler_type: AppServerHookHandlerType::Command,
                execution_mode: AppServerHookExecutionMode::Sync,
                scope: AppServerHookScope::Turn,
                source_path: PathBuf::from(test_path_display("/tmp/hooks.json"))
                    .abs()
                    .into(),
                source: codex_app_server_protocol::HookSource::User,
                display_order: 0,
                status: AppServerHookRunStatus::Running,
                status_message: Some("checking go-workflow input policy".to_string()),
                started_at: 1,
                completed_at: None,
                duration_ms: None,
                entries: Vec::new(),
            },
        }),
        /*replay_kind*/ None,
    );
    chat.handle_server_notification(
        ServerNotification::HookCompleted(AppServerHookCompletedNotification {
            thread_id: ThreadId::new().to_string(),
            turn_id: Some("turn-1".to_string()),
            run: AppServerHookRunSummary {
                id: "user-prompt-submit:0:/tmp/hooks.json".to_string(),
                event_name: AppServerHookEventName::UserPromptSubmit,
                handler_type: AppServerHookHandlerType::Command,
                execution_mode: AppServerHookExecutionMode::Sync,
                scope: AppServerHookScope::Turn,
                source_path: PathBuf::from(test_path_display("/tmp/hooks.json"))
                    .abs()
                    .into(),
                source: codex_app_server_protocol::HookSource::User,
                display_order: 0,
                status: AppServerHookRunStatus::Stopped,
                status_message: Some("checking go-workflow input policy".to_string()),
                started_at: 1,
                completed_at: Some(11),
                duration_ms: Some(10),
                entries: vec![
                    AppServerHookOutputEntry {
                        kind: AppServerHookOutputEntryKind::Warning,
                        text: "go-workflow must start from PlanMode".to_string(),
                    },
                    AppServerHookOutputEntry {
                        kind: AppServerHookOutputEntryKind::Stop,
                        text: "prompt blocked".to_string(),
                    },
                ],
            },
        }),
        /*replay_kind*/ None,
    );

    let cells = drain_insert_history(&mut rx);
    let combined = cells
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<String>();
    assert_chatwidget_snapshot!(
        "user_prompt_submit_app_server_hook_notifications_render_snapshot",
        combined
    );
    assert!(!chat.bottom_pane.status_indicator_visible());
}

#[tokio::test]
async fn hook_events_render_consistently() {
    for (event_name, run_id, status_message) in [
        (
            codex_app_server_protocol::HookEventName::Interrupt,
            "interrupt:0:/tmp/hooks.json",
            "cleaning up the interrupted turn",
        ),
        (
            codex_app_server_protocol::HookEventName::PreToolUse,
            "pre-tool-use:0:/tmp/hooks.json",
            "warming the shell",
        ),
        (
            codex_app_server_protocol::HookEventName::PostToolUse,
            "post-tool-use:0:/tmp/hooks.json",
            "warming the shell",
        ),
        (
            codex_app_server_protocol::HookEventName::SessionStart,
            "session-start:0:/tmp/hooks.json",
            "warming the shell",
        ),
    ] {
        assert_hook_events(event_name, run_id, status_message).await;
    }
}

#[tokio::test]
async fn quiet_hook_cleanup_starts_when_the_hook_is_revealed() {
    for delayed_redraw in [false, true] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        handle_hook_started(
            &mut chat,
            hook_started_run(
                "post-tool-use:0:/tmp/hooks.json",
                codex_app_server_protocol::HookEventName::PostToolUse,
                Some("checking output policy"),
            ),
        );
        if delayed_redraw {
            reveal_running_hooks_after_delayed_redraw(&mut chat);
        } else {
            reveal_running_hooks(&mut chat);
        }
        handle_hook_completed(
            &mut chat,
            hook_completed_run(
                "post-tool-use:0:/tmp/hooks.json",
                codex_app_server_protocol::HookEventName::PostToolUse,
                codex_app_server_protocol::HookRunStatus::Completed,
                Vec::new(),
            ),
        );

        let cell = chat
            .active_hook_cell
            .as_ref()
            .expect("quiet cleanup should linger");
        assert!(cell.is_active());
        assert!(cell.next_timer_deadline().is_some());
        assert_eq!(cell.running_status_summary(), None);
        expire_quiet_hook_linger(&mut chat);
        assert!(chat.active_hook_cell.is_none());
        assert!(drain_insert_history(&mut rx).is_empty());
    }
}

#[tokio::test]
async fn blocked_and_failed_hooks_render_feedback_and_errors() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    handle_hook_completed(
        &mut chat,
        hook_completed_run(
            "pre-tool-use:0:/tmp/hooks.json",
            codex_app_server_protocol::HookEventName::PreToolUse,
            codex_app_server_protocol::HookRunStatus::Blocked,
            vec![codex_app_server_protocol::HookOutputEntry {
                kind: codex_app_server_protocol::HookOutputEntryKind::Feedback,
                text: "run tests before touching the fixture".to_string(),
            }],
        ),
    );
    handle_hook_completed(
        &mut chat,
        hook_completed_run(
            "post-tool-use:1:/tmp/hooks.json",
            codex_app_server_protocol::HookEventName::PostToolUse,
            codex_app_server_protocol::HookRunStatus::Failed,
            vec![codex_app_server_protocol::HookOutputEntry {
                kind: codex_app_server_protocol::HookOutputEntryKind::Error,
                text: "hook exited with code 7".to_string(),
            }],
        ),
    );

    handle_hook_completed(
        &mut chat,
        hook_completed_run(
            "pre-tool-use:2:/tmp/hooks.json",
            codex_app_server_protocol::HookEventName::PreToolUse,
            codex_app_server_protocol::HookRunStatus::Blocked,
            vec![
                codex_app_server_protocol::HookOutputEntry {
                    kind: codex_app_server_protocol::HookOutputEntryKind::Error,
                    text: "hook exited with code 7".to_string(),
                },
                codex_app_server_protocol::HookOutputEntry {
                    kind: codex_app_server_protocol::HookOutputEntryKind::Feedback,
                    text: "PreToolUse hook failed. This hook is configured to block continuation on failure.".to_string(),
                },
            ],
        ),
    );

    let rendered = drain_insert_history(&mut rx)
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<String>();
    assert_chatwidget_snapshot!("hook_blocked_failed_feedback_history_snapshot", rendered);
    assert!(
        rendered.contains("Blocked by hook\n  └ run tests before touching the fixture"),
        "expected blocked hook feedback: {rendered:?}"
    );
    assert!(
        rendered.contains("Hook failed\n  └ hook exited with code 7"),
        "expected failed hook error: {rendered:?}"
    );
}

#[tokio::test]
async fn completed_hook_with_output_flushes_immediately() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    handle_hook_started(
        &mut chat,
        hook_started_run(
            "pre-tool-use:0:/tmp/hooks.json:tool-call-1",
            codex_app_server_protocol::HookEventName::PreToolUse,
            Some("checking command"),
        ),
    );
    reveal_running_hooks(&mut chat);
    let running_snapshot = hook_status_and_history_snapshot(&chat, "running", "");

    handle_hook_completed(
        &mut chat,
        hook_completed_run(
            "pre-tool-use:0:/tmp/hooks.json:tool-call-1",
            codex_app_server_protocol::HookEventName::PreToolUse,
            codex_app_server_protocol::HookRunStatus::Blocked,
            vec![codex_app_server_protocol::HookOutputEntry {
                kind: codex_app_server_protocol::HookOutputEntryKind::Feedback,
                text: "command blocked by policy".to_string(),
            }],
        ),
    );
    let history = drain_insert_history(&mut rx)
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<String>();
    let completed_snapshot = hook_status_and_history_snapshot(&chat, "completed", &history);

    assert_chatwidget_snapshot!(
        "completed_hook_with_output_flushes_immediately_snapshot",
        format!("{running_snapshot}\n\n{completed_snapshot}")
    );
}

#[tokio::test]
async fn completed_hook_output_precedes_following_assistant_message() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    handle_hook_started(
        &mut chat,
        hook_started_run(
            "pre-tool-use:0:/tmp/hooks.json:tool-call-1",
            codex_app_server_protocol::HookEventName::PreToolUse,
            Some("checking command"),
        ),
    );
    reveal_running_hooks(&mut chat);

    handle_hook_completed(
        &mut chat,
        hook_completed_run(
            "pre-tool-use:0:/tmp/hooks.json:tool-call-1",
            codex_app_server_protocol::HookEventName::PreToolUse,
            codex_app_server_protocol::HookRunStatus::Blocked,
            vec![codex_app_server_protocol::HookOutputEntry {
                kind: codex_app_server_protocol::HookOutputEntryKind::Feedback,
                text: "command blocked by policy".to_string(),
            }],
        ),
    );

    complete_assistant_message(
        &mut chat,
        "msg-after-hook",
        "The hook feedback was applied.",
        /*phase*/ None,
    );

    let history = drain_insert_history(&mut rx)
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<String>();
    assert_chatwidget_snapshot!(
        "completed_hook_output_precedes_following_assistant_message_snapshot",
        history
    );
    let hook_index = history
        .find("Blocked by hook")
        .expect("hook feedback should be in history");
    let assistant_index = history
        .find("The hook feedback was applied.")
        .expect("assistant message should be in history");
    assert!(
        hook_index < assistant_index,
        "hook output should precede later assistant text: {history:?}"
    );
}

#[tokio::test]
async fn completed_same_id_hook_output_survives_restart() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let hook_id = "stop:0:/tmp/hooks.json";

    handle_hook_started(
        &mut chat,
        hook_started_run(
            hook_id,
            codex_app_server_protocol::HookEventName::Stop,
            Some("checking stop condition"),
        ),
    );
    reveal_running_hooks(&mut chat);
    handle_hook_completed(
        &mut chat,
        hook_completed_run(
            hook_id,
            codex_app_server_protocol::HookEventName::Stop,
            codex_app_server_protocol::HookRunStatus::Stopped,
            vec![codex_app_server_protocol::HookOutputEntry {
                kind: codex_app_server_protocol::HookOutputEntryKind::Stop,
                text: "continue with more context".to_string(),
            }],
        ),
    );
    handle_hook_started(
        &mut chat,
        hook_started_run(
            hook_id,
            codex_app_server_protocol::HookEventName::Stop,
            Some("checking stop condition"),
        ),
    );
    reveal_running_hooks(&mut chat);

    let history = drain_insert_history(&mut rx)
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<String>();
    assert_chatwidget_snapshot!(
        "completed_same_id_hook_output_survives_restart_snapshot",
        hook_status_and_history_snapshot(&chat, "restarted", &history)
    );
    assert!(
        history.contains("Hook stopped\n  └ continue with more context"),
        "first hook output should not be overwritten: {history:?}"
    );
}

#[tokio::test]
async fn running_hooks_fit_around_background_activity_and_finish_without_history_snapshot() {
    for (messages, snapshot) in [
        (
            vec!["checking command policy"; 3],
            "running_hooks_share_background_activity_row",
        ),
        (
            vec![
                "checking command policy",
                "scanning for secrets",
                "loading project context",
            ],
            "mixed_running_hooks_share_background_activity_row",
        ),
        (
            vec![
                "checking command policy for deployment commands, production credentials, and paths containing 日本語 before continuing",
            ],
            "long_running_hook_below_background_activity_row",
        ),
    ] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.on_task_started();
        begin_unified_exec_startup(&mut chat, "call-1", "proc-1", "sleep 2");
        chat.bottom_pane.hide_status_indicator();

        for (index, message) in messages.iter().enumerate() {
            handle_hook_started(
                &mut chat,
                hook_started_run(
                    &format!("hook-{index}"),
                    codex_app_server_protocol::HookEventName::PreToolUse,
                    Some(message),
                ),
            );
        }
        reveal_running_hooks(&mut chat);
        assert_chatwidget_snapshot!(
            snapshot,
            format!(
                "80 columns:\n{}\n120 columns:\n{}",
                hook_status_frame(&chat, /*width*/ 80),
                hook_status_frame(&chat, /*width*/ 120),
            )
        );

        // Match production delivery: finish the batch before drawing another frame.
        for index in 0..messages.len() {
            handle_hook_completed(
                &mut chat,
                hook_completed_run(
                    &format!("hook-{index}"),
                    codex_app_server_protocol::HookEventName::PreToolUse,
                    codex_app_server_protocol::HookRunStatus::Completed,
                    Vec::new(),
                ),
            );
        }
        let rendered = hook_status_frame(&chat, /*width*/ 120);
        assert!(rendered.contains("1 background terminal running"));
        assert!(!rendered.contains("Running hooks"));
        assert!(!rendered.contains("checking command policy"));
        assert!(drain_insert_history(&mut rx).is_empty());
    }
}

#[tokio::test]
async fn session_end_hook_has_standalone_activity_row() {
    for (message, snapshot) in [
        (Some("saving session summary"), "session_end_hook_activity"),
        (None, "session_end_hook_activity_without_message"),
    ] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        handle_hook_started(
            &mut chat,
            hook_started_run(
                "session-end",
                codex_app_server_protocol::HookEventName::SessionEnd,
                message,
            ),
        );
        let hidden = hook_status_frame(&chat, /*width*/ 80);
        reveal_running_hooks(&mut chat);
        let running = hook_status_frame(&chat, /*width*/ 80);
        handle_hook_completed(
            &mut chat,
            hook_completed_run(
                "session-end",
                codex_app_server_protocol::HookEventName::SessionEnd,
                codex_app_server_protocol::HookRunStatus::Completed,
                Vec::new(),
            ),
        );
        assert_chatwidget_snapshot!(
            snapshot,
            format!(
                "before reveal:\n{hidden}\nrunning:\n{running}\ncompleted:\n{}",
                hook_status_frame(&chat, /*width*/ 80),
            )
        );
        assert!(drain_insert_history(&mut rx).is_empty());
    }
}

#[tokio::test]
async fn overlapping_hook_live_cell_tracks_parallel_quiet_hooks() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.on_task_started();
    chat.set_status_header("Thinking".to_string());

    handle_hook_started(
        &mut chat,
        hook_started_run(
            "pre-tool-use:0:/tmp/hooks.json",
            codex_app_server_protocol::HookEventName::PreToolUse,
            Some("checking command policy"),
        ),
    );
    assert_eq!(chat.status_state.current_status.header, "Thinking");
    reveal_running_hooks(&mut chat);
    let first_running_snapshot = hook_status_and_history_snapshot(&chat, "pre running", "");

    handle_hook_started(
        &mut chat,
        hook_started_run(
            "post-tool-use:1:/tmp/hooks.json",
            codex_app_server_protocol::HookEventName::PostToolUse,
            Some("checking output policy"),
        ),
    );
    assert_eq!(chat.status_state.current_status.header, "Thinking");
    reveal_running_hooks(&mut chat);
    let second_running_snapshot = hook_status_and_history_snapshot(&chat, "post running", "");

    handle_hook_completed(
        &mut chat,
        hook_completed_run(
            "pre-tool-use:0:/tmp/hooks.json",
            codex_app_server_protocol::HookEventName::PreToolUse,
            codex_app_server_protocol::HookRunStatus::Completed,
            Vec::new(),
        ),
    );
    assert_eq!(chat.status_state.current_status.header, "Thinking");
    let older_completed_snapshot = hook_status_and_history_snapshot(&chat, "pre completed", "");
    expire_quiet_hook_linger(&mut chat);
    assert_eq!(
        chat.active_hook_cell
            .as_ref()
            .and_then(HookCell::running_status_summary)
            .as_deref(),
        Some("checking output policy"),
    );

    handle_hook_completed(
        &mut chat,
        hook_completed_run(
            "post-tool-use:1:/tmp/hooks.json",
            codex_app_server_protocol::HookEventName::PostToolUse,
            codex_app_server_protocol::HookRunStatus::Completed,
            Vec::new(),
        ),
    );
    assert_eq!(chat.status_state.current_status.header, "Thinking");
    assert!(chat.bottom_pane.status_indicator_visible());
    assert!(drain_insert_history(&mut rx).is_empty());
    let all_completed_snapshot = hook_status_and_history_snapshot(&chat, "all completed", "");
    expire_quiet_hook_linger(&mut chat);
    assert!(chat.active_hook_cell.is_none());
    assert_chatwidget_snapshot!(
        "overlapping_hook_live_cell_snapshot",
        format!(
            "{first_running_snapshot}\n\n{second_running_snapshot}\n\n{older_completed_snapshot}\n\n{all_completed_snapshot}"
        )
    );
}

#[tokio::test]
async fn running_hook_does_not_displace_active_exec_cell() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let begin = begin_exec(&mut chat, "call-1", "echo done");
    let exec_running = active_blob(&chat);

    handle_hook_started(
        &mut chat,
        hook_started_run(
            "post-tool-use:0:/tmp/hooks.json",
            codex_app_server_protocol::HookEventName::PostToolUse,
            Some("checking output policy"),
        ),
    );
    reveal_running_hooks(&mut chat);
    let exec_and_hook_running = hook_status_frame(&chat, /*width*/ 80);

    end_exec(&mut chat, begin, "done", "", /*exit_code*/ 0);
    let history_after_exec = drain_insert_history(&mut rx)
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<String>();
    let hook_running_after_exec = hook_status_frame(&chat, /*width*/ 80);

    handle_hook_completed(
        &mut chat,
        hook_completed_run(
            "post-tool-use:0:/tmp/hooks.json",
            codex_app_server_protocol::HookEventName::PostToolUse,
            codex_app_server_protocol::HookRunStatus::Completed,
            Vec::new(),
        ),
    );
    assert!(drain_insert_history(&mut rx).is_empty());
    let quiet_hook_completed = hook_status_frame(&chat, /*width*/ 80);
    expire_quiet_hook_linger(&mut chat);
    assert!(chat.active_hook_cell.is_none());

    assert_chatwidget_snapshot!(
        "hook_runs_while_exec_active_snapshot",
        format!(
            "exec running:\n{exec_running}\nexec and hook running:\n{exec_and_hook_running}\nhistory after exec:\n{history_after_exec}\nhook running after exec:\n{hook_running_after_exec}\nquiet hook completed:\n{quiet_hook_completed}"
        )
    );
}

#[tokio::test]
async fn running_hook_never_adds_active_transcript_lines() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    begin_exec(&mut chat, "call-1", "echo done");
    let exec_only_line_count = chat
        .active_cell_transcript_lines(/*width*/ 80)
        .expect("active exec transcript lines")
        .len();

    handle_hook_started(
        &mut chat,
        hook_started_run(
            "post-tool-use:0:/tmp/hooks.json",
            codex_app_server_protocol::HookEventName::PostToolUse,
            Some("checking output policy"),
        ),
    );
    let hidden_hook_transcript = chat
        .active_cell_transcript_lines(/*width*/ 80)
        .expect("active exec transcript lines");
    assert_eq!(hidden_hook_transcript.len(), exec_only_line_count);

    reveal_running_hooks(&mut chat);
    let visible_hook_transcript = chat
        .active_cell_transcript_lines(/*width*/ 80)
        .expect("active exec transcript lines");
    assert_eq!(visible_hook_transcript.len(), exec_only_line_count);
}

#[tokio::test]
async fn context_only_hook_completed_before_reveal_stays_out_of_history() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    handle_hook_started(
        &mut chat,
        hook_started_run(
            "session-start:0:/tmp/hooks.json",
            codex_app_server_protocol::HookEventName::SessionStart,
            Some("warming the shell"),
        ),
    );

    handle_hook_completed(
        &mut chat,
        hook_completed_run(
            "session-start:0:/tmp/hooks.json",
            codex_app_server_protocol::HookEventName::SessionStart,
            codex_app_server_protocol::HookRunStatus::Completed,
            vec![codex_app_server_protocol::HookOutputEntry {
                kind: codex_app_server_protocol::HookOutputEntryKind::Context,
                text: "session context\nsecond line".to_string(),
            }],
        ),
    );

    assert!(drain_insert_history(&mut rx).is_empty());
    assert!(chat.active_hook_cell.is_none());
}

#[tokio::test]
async fn stopped_hook_hides_model_context_and_preserves_stop_reason_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    handle_hook_completed(
        &mut chat,
        hook_completed_run(
            "session-start:0:/tmp/hooks.json",
            codex_app_server_protocol::HookEventName::SessionStart,
            codex_app_server_protocol::HookRunStatus::Stopped,
            vec![
                codex_app_server_protocol::HookOutputEntry {
                    kind: codex_app_server_protocol::HookOutputEntryKind::Context,
                    text: "This hook context is intentionally long enough to wrap across several terminal rows while keeping the complete value available in the transcript overlay. The main conversation should stay compact even when a hook injects a large block of instructions for the model."
                        .to_string(),
                },
                codex_app_server_protocol::HookOutputEntry {
                    kind: codex_app_server_protocol::HookOutputEntryKind::Stop,
                    text: "The hook stopped this turn for an important reason.\nThis second line must remain visible in full."
                        .to_string(),
                },
            ],
        ),
    );

    let history = drain_insert_history(&mut rx)
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<String>();
    assert_chatwidget_snapshot!(
        "stopped_hook_hides_model_context_and_preserves_stop_reason",
        history
    );
}

fn hook_started_run(
    id: &str,
    event_name: codex_app_server_protocol::HookEventName,
    status_message: Option<&str>,
) -> codex_app_server_protocol::HookRunSummary {
    hook_run_summary(
        id,
        event_name,
        codex_app_server_protocol::HookRunStatus::Running,
        status_message,
        Vec::new(),
    )
}

fn hook_completed_run(
    id: &str,
    event_name: codex_app_server_protocol::HookEventName,
    status: codex_app_server_protocol::HookRunStatus,
    entries: Vec<codex_app_server_protocol::HookOutputEntry>,
) -> codex_app_server_protocol::HookRunSummary {
    hook_run_summary(
        id, event_name, status, /*status_message*/ None, entries,
    )
}

fn hook_run_summary(
    id: &str,
    event_name: codex_app_server_protocol::HookEventName,
    status: codex_app_server_protocol::HookRunStatus,
    status_message: Option<&str>,
    entries: Vec<codex_app_server_protocol::HookOutputEntry>,
) -> codex_app_server_protocol::HookRunSummary {
    codex_app_server_protocol::HookRunSummary {
        id: id.to_string(),
        event_name,
        handler_type: codex_app_server_protocol::HookHandlerType::Command,
        execution_mode: codex_app_server_protocol::HookExecutionMode::Sync,
        scope: codex_app_server_protocol::HookScope::Turn,
        source_path: PathBuf::from(test_path_display("/tmp/hooks.json"))
            .abs()
            .into(),
        source: codex_app_server_protocol::HookSource::User,
        display_order: 0,
        status,
        status_message: status_message.map(str::to_string),
        started_at: 1,
        completed_at: (status != codex_app_server_protocol::HookRunStatus::Running).then_some(2),
        duration_ms: (status != codex_app_server_protocol::HookRunStatus::Running).then_some(1),
        entries,
    }
}

fn hook_status_and_history_snapshot(chat: &ChatWidget, phase: &str, history: &str) -> String {
    let history = if history.is_empty() {
        "<empty>"
    } else {
        history
    };
    format!(
        "{phase}\nactivity:\n{}\nhistory:\n{history}",
        hook_status_frame(chat, /*width*/ 80),
    )
}

fn hook_status_frame(chat: &ChatWidget, width: u16) -> String {
    let height = chat.desired_height(width);
    let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height))
        .expect("create terminal for hook activity");
    terminal
        .draw(|frame| chat.render(frame.area(), frame.buffer_mut()))
        .expect("render hook activity frame");
    // Windows path normalization drops Display's final newline; make composed
    // frames independent of that platform difference.
    normalize_working_snapshot(normalized_backend_snapshot(terminal.backend()))
        .trim_end()
        .to_string()
}

// Combined visual snapshot using vt100 for history + direct buffer overlay for UI.
// This renders the final visual as seen in a terminal: history above, then a blank line,
// then the exec block, another blank line, the status line, a blank line, and the composer.
#[tokio::test]
async fn chatwidget_exec_and_status_layout_vt100_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    complete_assistant_message(
        &mut chat,
        "msg-search",
        "I’m going to search the repo for where “Change Approved” is rendered to update that view.",
        /*phase*/ None,
    );

    let command = vec!["bash".into(), "-lc".into(), "rg \"Change Approved\"".into()];
    let parsed_cmd = [
        ParsedCommand::Search {
            query: Some("Change Approved".into()),
            path: None,
            cmd: "rg \"Change Approved\"".into(),
        },
        ParsedCommand::Read {
            name: "diff_render.rs".into(),
            cmd: "cat diff_render.rs".into(),
            path: "diff_render.rs".into(),
        },
    ];
    let command_actions = parsed_cmd
        .iter()
        .cloned()
        .map(|parsed| AppServerCommandAction::from_core_with_cwd(parsed, &chat.config.cwd))
        .collect::<Vec<_>>();
    let cwd = chat.config.cwd.clone();
    handle_exec_begin(
        &mut chat,
        AppServerThreadItemPayload::CommandExecution {
            model_context: None,
            sandbox_type: None,
            executor_environment_id: None,
            id: "c1".into(),
            command: codex_shell_command::parse_command::shlex_join(&command),
            cwd: cwd.clone().into(),
            process_id: None,
            plugin_id: None,
            script_path: None,
            source: ExecCommandSource::Agent,
            status: AppServerCommandExecutionStatus::InProgress,
            command_actions: command_actions.clone(),
            aggregated_output: None,
            exit_code: None,
            duration_ms: None,
        },
    );
    handle_exec_end(
        &mut chat,
        AppServerThreadItemPayload::CommandExecution {
            model_context: None,
            sandbox_type: None,
            executor_environment_id: None,
            id: "c1".into(),
            command: codex_shell_command::parse_command::shlex_join(&command),
            cwd: cwd.into(),
            process_id: None,
            plugin_id: None,
            script_path: None,
            source: ExecCommandSource::Agent,
            status: AppServerCommandExecutionStatus::Completed,
            command_actions,
            aggregated_output: None,
            exit_code: Some(0),
            duration_ms: Some(16000),
        },
    );
    handle_turn_started(&mut chat, "turn-1");
    handle_agent_reasoning_delta(&mut chat, "**Investigating rendering code**");
    chat.bottom_pane.set_composer_text(
        "Summarize recent commits".to_string(),
        Vec::new(),
        Vec::new(),
    );

    let width: u16 = 80;
    let ui_height: u16 = chat.desired_height(width);
    let vt_height: u16 = 40;
    let viewport = Rect::new(0, vt_height - ui_height - 1, width, ui_height);

    let backend = VT100Backend::new(width, vt_height);
    let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
    term.set_viewport_area(viewport);

    for lines in drain_insert_history(&mut rx) {
        crate::insert_history::insert_history_lines(&mut term, lines)
            .expect("Failed to insert history lines in test");
    }

    term.draw(|f| {
        chat.render(f.area(), f.buffer_mut());
    })
    .unwrap();

    assert_chatwidget_snapshot!(
        "chatwidget_exec_and_status_layout_vt100_snapshot",
        normalize_snapshot_paths(term.backend().vt100().screen().contents())
    );
}

// E2E vt100 snapshot for complex markdown with indented and nested fenced code blocks
#[tokio::test]
async fn chatwidget_markdown_code_blocks_vt100_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    // Simulate a final agent message via streaming deltas instead of a single message

    handle_turn_started(&mut chat, "turn-1");
    // Build a vt100 visual from the history insertions only (no UI overlay)
    let width: u16 = 80;
    let height: u16 = 50;
    let backend = VT100Backend::new(width, height);
    let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
    // Place viewport at the last line so that history lines insert above it
    term.set_viewport_area(Rect::new(0, height - 1, width, 1));

    // Simulate streaming via AgentMessageDelta in 2-character chunks (no final AgentMessage).
    let source: &str = r#"

    -- Indented code block (4 spaces)
    SELECT *
    FROM "users"
    WHERE "email" LIKE '%@example.com';

````markdown
```sh
printf 'fenced within fenced\n'
```
````

```jsonc
{
  // comment allowed in jsonc
  "path": "C:\\Program Files\\App",
  "regex": "^foo.*(bar)?$"
}
```
"#;

    let mut it = source.chars();
    loop {
        let mut delta = String::new();
        match it.next() {
            Some(c) => delta.push(c),
            None => break,
        }
        if let Some(c2) = it.next() {
            delta.push(c2);
        }

        handle_agent_message_delta(&mut chat, delta);
        // Drive commit ticks and drain emitted history lines into the vt100 buffer.
        loop {
            chat.on_commit_tick();
            let mut inserted_any = false;
            while let Ok(app_ev) = rx.try_recv() {
                if let AppEvent::InsertHistoryCell(cell) = app_ev {
                    let lines = cell.display_lines(width);
                    crate::insert_history::insert_history_lines(&mut term, lines)
                        .expect("Failed to insert history lines in test");
                    inserted_any = true;
                }
            }
            if !inserted_any {
                break;
            }
        }
    }

    // Finalize the stream without sending a final AgentMessage, to flush any tail.
    handle_turn_completed(&mut chat, "turn-1", /*duration_ms*/ None);
    for lines in drain_insert_history_normalized(&mut rx) {
        crate::insert_history::insert_history_lines(&mut term, lines)
            .expect("Failed to insert history lines in test");
    }

    assert_chatwidget_snapshot!(
        "chatwidget_markdown_code_blocks_vt100_snapshot",
        normalize_snapshot_paths(term.backend().vt100().screen().contents())
    );
}

#[tokio::test]
async fn chatwidget_tall() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    handle_turn_started(&mut chat, "turn-1");
    for i in 0..30 {
        chat.queue_user_message(format!("Hello, world! {i}").into());
    }
    let width: u16 = 80;
    let height: u16 = 24;
    let backend = VT100Backend::new(width, height);
    let mut term = crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
    let desired_height = chat.desired_height(width).min(height);
    term.set_viewport_area(Rect::new(0, height - desired_height, width, desired_height));
    term.draw(|f| {
        chat.render(f.area(), f.buffer_mut());
    })
    .unwrap();
    assert_chatwidget_snapshot!(
        "chatwidget_tall",
        normalize_snapshot_paths(term.backend().vt100().screen().contents())
    );
}
