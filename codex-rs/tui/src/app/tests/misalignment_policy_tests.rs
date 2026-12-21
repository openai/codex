use super::session_lifecycle_requests::HistoryCapabilities;
use super::session_lifecycle_requests::recorded_params;
use super::session_lifecycle_requests::start_recording_app_server;
use super::session_lifecycle_requests::start_recording_app_server_with_history;
use super::*;
use codex_app_server_protocol::MisalignmentErrorDetails;
use codex_app_server_protocol::MisalignmentSteer;
use codex_protocol::openai_models::ModelAccessPrograms;
use codex_protocol::turn_input::CyberAccessProgram;
use pretty_assertions::assert_eq;

fn policy_error() -> AppServerTurnError {
    AppServerTurnError {
        message: "Chat paused".into(),
        codex_error_info: Some(AppServerCodexErrorInfo::MisalignmentPolicyViolation),
        additional_details: None,
        misalignment: Some(MisalignmentErrorDetails {
            review_target: Some("RB".to_string()),
            error_type: None,
            detailed_explanation: Some(
                "The proposed action exceeded the request.\n\n".repeat(1_500),
            ),
            steer: Some(MisalignmentSteer {
                message: "Continue **only** within the requested scope.\nDo not edit files.".into(),
            }),
        }),
    }
}

fn error_notification(
    thread_id: ThreadId,
    turn_id: &str,
    error: AppServerTurnError,
) -> ServerNotification {
    ServerNotification::Error(codex_app_server_protocol::ErrorNotification {
        thread_id: thread_id.to_string(),
        turn_id: turn_id.into(),
        error,
        will_retry: false,
    })
}

#[tokio::test]
async fn misalignment_continuation_requires_current_review_and_submits_once() -> Result<()> {
    for (reject, preserve, daybreak, rollout_enabled, has_chatgpt_account, server_owned) in [
        (false, false, false, true, true, false),
        (false, true, true, true, true, false),
        (true, false, false, true, true, false),
        (false, false, false, false, true, false),
        (false, true, true, false, true, false),
        // Continuations submit directly rather than via the normal turn-start path.
        (false, false, false, true, false, false),
        (false, true, true, true, false, false),
        // Server-owned continuations preserve the acknowledgement without local overrides.
        (false, false, false, true, true, true),
    ] {
        let (mut app, mut rx, _) = make_test_app_with_channels().await;
        app.chat_widget
            .set_feature_enabled(Feature::CliDaybreak, rollout_enabled);
        app.chat_widget
            .set_feature_enabled(Feature::ApiKeyCyberAccessPrograms, !has_chatgpt_account);
        let (mut server, requests, proxy) = if server_owned {
            start_recording_app_server_with_history(
                &app.config,
                HistoryCapabilities::Current,
                /*blocked_thread_list*/ None,
                /*failed_thread_name*/ None,
                crate::app_server_session::ThreadParamsMode::Cloud,
                codex_config::LoaderOverrides::without_managed_config_for_tests(),
            )
            .await?
        } else {
            start_recording_app_server(
                &app.config,
                /*blocked_thread_list*/ None,
                /*failed_thread_name*/ None,
            )
            .await?
        };
        let mut session = if reject {
            test_thread_session(ThreadId::new(), app.config.cwd.to_path_buf())
        } else {
            server.start_thread(&app.config).await?.session
        };
        let thread_id = session.thread_id;
        // Resend local restrictions restored after reconnect, rather than inheriting server settings.
        session.approval_policy = AskForApproval::OnRequest;
        session.permission_profile = PermissionProfile::read_only();
        session.active_permission_profile = None;
        app.bind_thread_view(Some(thread_id));
        app.chat_widget.handle_thread_session(session);
        if !reject {
            app.chat_widget.update_account_state(
                (!has_chatgpt_account).then_some(crate::status::StatusAccountDisplay::ApiKey),
                /*plan_type*/ None,
                has_chatgpt_account,
                /*has_codex_backend_auth*/ has_chatgpt_account,
            );
            app.chat_widget.open_model_popup();
            let request_id = std::iter::from_fn(|| rx.try_recv().ok())
                .filter_map(|event| match event {
                    AppEvent::FetchModels { request_id } => Some(request_id),
                    _ => None,
                })
                .last()
                .expect("model catalog request");
            let mut model = crate::test_support::TEST_MODEL_PRESETS[0].clone();
            model.model = app.chat_widget.current_model().to_string();
            model.available_access_programs = Some(ModelAccessPrograms {
                daybreak_availability: Default::default(),
                has_unknown_cyber_programs: false,
                cyber: vec![
                    CyberAccessProgram::Standard,
                    CyberAccessProgram::DaybreakBlue,
                ],
            });
            app.chat_widget
                .on_models_loaded(request_id, Ok(vec![model]));
            app.chat_widget
                .handle_key_event(KeyEvent::from(KeyCode::Esc));
            app.chat_widget.set_daybreak_enabled(daybreak);
        }
        app.runtime_permission_profile_override = Some(if preserve {
            RuntimePermissionProfileOverride::from_restored_config(app.chat_widget.config_ref())
        } else {
            RuntimePermissionProfileOverride::from_config(app.chat_widget.config_ref())
        });
        app.chat_widget.handle_server_notification(
            error_notification(thread_id, "failed-turn", policy_error()),
            /*replay_kind*/ None,
        );
        app.chat_widget
            .handle_key_event(KeyEvent::from(KeyCode::Enter));
        let review = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::ReviewMisalignment(review) => Some(review),
                _ => None,
            })
            .expect("review action");
        let mut tui = crate::tui::test_support::make_test_tui()?;
        app.handle_event(
            &mut tui,
            &mut server,
            AppEvent::ReviewMisalignment(Arc::clone(&review)),
        )
        .await?;
        let Some(Overlay::Static(overlay)) = app.overlay.as_mut() else {
            panic!("findings overlay")
        };
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(
            /*width*/ 38, /*height*/ 16,
        ))?;
        terminal.draw(|frame| overlay.render(frame.area(), frame.buffer_mut()))?;
        insta::assert_snapshot!("misalignment_findings_38", terminal.backend());
        app.overlay = None;
        assert!(recorded_params(&requests, "turn/start").is_empty());
        let mut withdrawn = policy_error();
        withdrawn
            .misalignment
            .as_mut()
            .unwrap()
            .detailed_explanation = None;
        // Seed only the replay store to exercise its independent review guard.
        // Reject both a newer turn and withdrawn findings followed by an empty duplicate.
        for notifications in [
            vec![turn_completed_notification(
                thread_id,
                "newer-turn",
                TurnStatus::Completed,
            )],
            vec![
                error_notification(thread_id, &review.turn_id, withdrawn.clone()),
                ServerNotification::TurnCompleted(TurnCompletedNotification {
                    thread_id: thread_id.to_string(),
                    turn: Turn {
                        error: Some(AppServerTurnError {
                            misalignment: None,
                            ..withdrawn
                        }),
                        ..test_turn(&review.turn_id, TurnStatus::Failed, Vec::new())
                    },
                }),
            ],
        ] {
            for notification in notifications {
                app.ensure_thread_channel(thread_id)
                    .store
                    .lock()
                    .await
                    .push_notification(notification);
            }
            app.continue_misalignment(&mut server, Arc::clone(&review))
                .await;
            assert!(recorded_params(&requests, "turn/start").is_empty());
            app.threads.thread_event_channels.remove(&thread_id);
        }

        if reject {
            app.continue_misalignment(&mut server, Arc::clone(&review))
                .await;
            assert!(app.chat_widget.has_misalignment_policy_violation());
            let errors = std::iter::from_fn(|| rx.try_recv().ok())
                .filter_map(|event| match event {
                    AppEvent::InsertHistoryCell(cell) => {
                        Some(lines_to_single_string(&cell.display_lines(/*width*/ 80)))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            insta::assert_snapshot!(
                "misalignment_continue_failed",
                format!(
                    "{errors}\n{}",
                    render_bottom_popup(&app.chat_widget, /*width*/ 80)
                )
            );
            server.shutdown().await?;
            proxy.await??;
            continue;
        }
        // A settings error is not a new turn and must not silently disable Continue.
        app.ensure_thread_channel(thread_id)
            .store
            .lock()
            .await
            .push_notification(error_notification(
                thread_id,
                "settings-update",
                AppServerTurnError {
                    codex_error_info: Some(AppServerCodexErrorInfo::BadRequest),
                    ..policy_error()
                },
            ));
        app.continue_misalignment(&mut server, Arc::clone(&review))
            .await;
        app.continue_misalignment(&mut server, Arc::clone(&review))
            .await;
        assert!(!app.chat_widget.has_misalignment_policy_violation());
        let params = recorded_params(&requests, "turn/start");
        let [params] = params.as_slice() else {
            panic!("expected one turn/start: {params:?}")
        };
        let mut params: codex_app_server_protocol::TurnStartParams =
            serde_json::from_value(params.clone())?;
        let metadata = params.responsesapi_client_metadata.take().unwrap();
        let override_value: serde_json::Value =
            serde_json::from_str(&metadata["misalignment_override"])?;
        let timestamp = override_value["timestamp"].as_u64().unwrap();
        assert_eq!(metadata.len(), 1);
        assert_eq!(override_value, serde_json::json!({"timestamp": timestamp}));
        let config = app.chat_widget.config_ref();
        assert_eq!(
            params,
            codex_app_server_protocol::TurnStartParams {
                thread_id: thread_id.to_string(),
                approval_policy: (!server_owned).then_some(AskForApproval::OnRequest),
                approvals_reviewer: None,
                sandbox_policy: (!server_owned && !preserve).then(|| config
                    .permissions
                    .effective_permission_profile()
                    .to_legacy_sandbox_policy(config.cwd.as_path())
                    .expect("test permissions fit the legacy wire format")
                    .into()),
                cyber_access_program: rollout_enabled.then_some(if daybreak {
                    CyberAccessProgram::DaybreakBlue.into()
                } else {
                    CyberAccessProgram::Standard.into()
                }),
                input: vec![codex_app_server_protocol::UserInput::Text {
                    text: "Continue **only** within the requested scope.\nDo not edit files."
                        .to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            }
        );
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}
