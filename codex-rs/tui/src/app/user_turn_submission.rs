//! User-turn submission, including permission resolution and active-turn steer races.
//!
//! This is the single app-server submission path for both new user turns and steering.

use super::*;
use crate::app_command::CloudSubmissionIntent;
use crate::app_server_session::UnsupportedLegacyPermissionProfile;
use crate::app_server_session::user_message_submission::TurnStartSettings;
use crate::app_server_session::user_message_submission::UserMessageAdmission;
use crate::app_server_session::user_message_submission::UserMessageSubmissionFailure;

pub(super) async fn try_submit_user_turn(
    app: &mut App,
    app_server: &mut AppServerSession,
    thread_id: ThreadId,
    op: &AppCommand,
) -> Result<bool> {
    let AppCommand::UserTurn {
        turn_trigger,
        items,
        cloud_submission,
        daybreak_paused,
        client_user_message_id,
        selected_cloud_threads,
        ..
    } = op
    else {
        return Ok(false);
    };
    let is_user_prompt = *turn_trigger == "user"
        && matches!(
            cloud_submission,
            CloudSubmissionIntent::StartOrSteer | CloudSubmissionIntent::StartIfIdle
        );
    if is_user_prompt
        && app.root_thread_id() == Some(thread_id)
        && app.active_thread_id() == Some(thread_id)
        && app.chat_widget.thread_id() == Some(thread_id)
    {
        app.statusline_metrics
            .record_first_prompt(&app.thread_views.current_mut().chat_widget);
    }
    let intent = if *turn_trigger == "user" {
        match (*cloud_submission, app_server.thread_params_mode()) {
            (
                CloudSubmissionIntent::QuestionAnswer { during_turn },
                crate::ThreadParamsMode::Cloud,
            ) => {
                if during_turn {
                    CloudSubmissionIntent::StartOrSteer
                } else {
                    CloudSubmissionIntent::StartIfIdle
                }
            }
            (CloudSubmissionIntent::QuestionAnswer { .. }, _) => {
                CloudSubmissionIntent::UseKnownTurn
            }
            (intent, _) => intent,
        }
    } else {
        CloudSubmissionIntent::UseKnownTurn
    };
    let original_active = app.active_turn_id_for_thread(thread_id).await;
    let mut active = original_active.clone();
    let preflight = |model: &str| {
        if *daybreak_paused {
            return app.chat_widget.standard_retry_program(model).map(Some);
        }
        app.daybreak_program_for_turn(thread_id, model)
    };
    let settings_supported = app_server.thread_settings_update_supported;
    let start_settings = || turn_start_settings(app, thread_id, op, settings_supported);
    let result = app_server
        .submit_user_message(
            thread_id,
            op,
            intent,
            &mut active,
            preflight,
            start_settings,
        )
        .await;
    // A lost response can still mean the server accepted the paths. Only leave
    // copies registered for cleanup when we know the turn was not admitted.
    if !matches!(
        &result,
        Err(UserMessageSubmissionFailure::Preflight(_) | UserMessageSubmissionFailure::Rejected(_))
            | Ok((UserMessageAdmission::Queued(_), _))
    ) {
        for item in items {
            if let codex_app_server_protocol::UserInput::LocalImage { path, .. } = item {
                app.app_event_tx.pasted_images.keep(path);
            }
        }
    }
    let has_selection = is_user_prompt
        && !selected_cloud_threads.is_empty()
        && app_server.thread_params_mode() == crate::ThreadParamsMode::Embedded;
    if (has_selection || active != original_active)
        && let Some(channel) = app.threads.thread_event_channels.get(&thread_id)
    {
        let mut store = channel.store.lock().await;
        if has_selection {
            let receipts = app.cloud_task_receipts(thread_id);
            match &result {
                Ok((
                    UserMessageAdmission::StartResponse(id) | UserMessageAdmission::Steered(id),
                    _,
                )) => {
                    store.cloud_reads.record(
                        client_user_message_id,
                        selected_cloud_threads,
                        Some(id),
                        receipts,
                    );
                }
                Err(UserMessageSubmissionFailure::Unconfirmed { .. }) => {
                    store.cloud_reads.record(
                        client_user_message_id,
                        selected_cloud_threads,
                        /*turn_id*/ None,
                        receipts,
                    );
                }
                _ => {}
            }
        }
        if active != original_active && store.active_turn_id() == original_active.as_deref() {
            if let Some(active) = active {
                store.set_active_turn_id(active);
            } else {
                store.clear_active_turn_id();
            }
        }
    }

    let ordinary = intent != CloudSubmissionIntent::UseKnownTurn;
    if let Err(UserMessageSubmissionFailure::Unhandled(error)) = result {
        return Err(error);
    }
    if app.active_thread_id() != Some(thread_id) || app.chat_widget.thread_id() != Some(thread_id) {
        if let Err(error) = result {
            tracing::warn!(%thread_id, ?error, "User submission failed in a background thread");
        }
        return Ok(true);
    }

    match result {
        Ok((admission, selection)) => {
            let key = app_server.backend_id().thread(thread_id);
            if *turn_trigger == "user"
                && !items.is_empty()
                && matches!(admission, UserMessageAdmission::StartResponse(_))
                && !app.threads.renames.contains_key(&key)
                && let Some(fork_name) = app_server.side_chat_fork_names.remove(&thread_id)
                && let Some(text) = super::thread_title::user_message_text(items)
            {
                app.generate_thread_title(
                    app_server,
                    thread_id,
                    ThreadTitleDestination::Automatic,
                    &text,
                    fork_name,
                );
            } else if is_user_prompt
                && app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud
                && matches!(
                    admission,
                    UserMessageAdmission::Started(_) | UserMessageAdmission::StartResponse(_)
                )
                && app.chat_widget.thread_name().is_none()
                && !app.threads.side_threads.contains_key(&thread_id)
                && !app_server.side_chat_fork_names.contains_key(&thread_id)
                && let Some(text) = super::thread_title::user_message_text(items)
            {
                // The user item may arrive only after the user has switched tasks.
                app.generate_thread_title(
                    app_server,
                    thread_id,
                    ThreadTitleDestination::Automatic,
                    &text,
                    /*expected_name*/ None,
                );
            }
            if let Some(selection) = selection {
                if selection.model.is_some() {
                    app.chat_widget.cloud_picker_selection = selection.model;
                }
                let service_tier = selection
                    .service_tier
                    .or_else(|| app.chat_widget.configured_service_tier());
                app.chat_widget.set_service_tier(service_tier);
                app.sync_active_thread_service_tier_to_cached_session()
                    .await;
            }
            if !matches!(&admission, UserMessageAdmission::Queued(_)) {
                crate::startup_recovery::acknowledged(client_user_message_id);
            }
            if ordinary || !matches!(&admission, UserMessageAdmission::Steered(_)) {
                app.chat_widget
                    .user_message_admitted(admission, op, client_user_message_id);
            }
        }
        Err(UserMessageSubmissionFailure::Preflight(message)) if !ordinary => {
            if !app.chat_widget.handle_turn_start_rejection(message.clone()) {
                app.chat_widget.add_error_message(message);
            }
        }
        Err(UserMessageSubmissionFailure::Preflight(message)) => {
            app.chat_widget
                .restore_rejected_user_message(client_user_message_id, message);
        }
        Err(UserMessageSubmissionFailure::Rejected(error)) => {
            if app
                .chat_widget
                .is_pending_startup_prompt(client_user_message_id)
                && app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud
                && matches!(error.downcast_ref::<codex_app_server_client::TypedRequestError>(),
                    Some(codex_app_server_client::TypedRequestError::Server { source, .. })
                        if source.data.as_ref().and_then(serde_json::Value::as_str) == Some("missingReplyAttachment"))
            {
                app.drain_ready_cloud_events(app_server).await;
                let recovering = app.reconnect.cloud_resume.as_ref().is_some_and(|attempt| {
                    attempt.thread_id == thread_id && attempt.backend_id == app_server.backend_id()
                });
                if app
                    .chat_widget
                    .requeue_startup_prompt(client_user_message_id, op, recovering)
                {
                    return Ok(true);
                }
            }
            if error
                .downcast_ref::<UnsupportedLegacyPermissionProfile>()
                .is_some()
            {
                app.chat_widget
                    .set_queue_autosend_suppressed(/*suppressed*/ true);
            }
            app.chat_widget
                .restore_rejected_user_message(client_user_message_id, format!("{error:#}"));
        }
        Err(UserMessageSubmissionFailure::Unconfirmed { error, reconnect }) => {
            app.chat_widget
                .hold_unconfirmed_user_message(client_user_message_id);
            if !reconnect || !app.recover_transport_error(&error) {
                let label = if reconnect {
                    "Submission"
                } else {
                    "Cloud submission"
                };
                app.chat_widget
                    .add_error_message(format!("{label} could not be confirmed: {error}"));
            }
        }
        Err(UserMessageSubmissionFailure::Unhandled(_)) => unreachable!("returned above"),
    }
    Ok(true)
}

fn turn_start_settings(
    app: &App,
    thread_id: ThreadId,
    op: &AppCommand,
    settings_supported: bool,
) -> TurnStartSettings {
    let AppCommand::UserTurn {
        approval_policy,
        approvals_reviewer,
        active_permission_profile,
        ..
    } = op
    else {
        unreachable!("turn/start requires a user turn");
    };
    let config = app.chat_widget.config_ref();
    let selected_profile = app
        .threads
        .pending_server_profiles
        .get(&thread_id)
        .or_else(|| {
            app.threads
                .overview
                .requested_permission_profiles
                .get(&thread_id)
        });
    let mut selected_active =
        selected_profile.map(|profile| ActivePermissionProfile::new(profile.profile_id.clone()));
    // Ordinary turns inherit the server reviewer; echoing its effective value loses the request.
    let (turn_approval_policy, turn_approvals_reviewer) = if let Some(profile) = selected_profile {
        (
            profile.approval_policy,
            profile.approvals_reviewer.map(Into::into),
        )
    } else if app.chat_widget.thread_id() != Some(thread_id) {
        (None, approvals_reviewer.map(Into::into))
    } else if let Some(confirmed) = &app.chat_widget.confirmed_permissions {
        // Legacy servers receive policy changes on a turn, including after a tab switch.
        // A queued turn may predate a newer setting, so check the displayed policy too.
        if !settings_supported
            && *active_permission_profile != confirmed.active
            && *active_permission_profile == config.permissions.active_permission_profile()
        {
            selected_active.clone_from(active_permission_profile);
        }
        let policy = match app.runtime_approval_policy_override {
            Some(RuntimeApprovalPolicyOverride::Explicit(policy)) => Some(policy),
            _ if !settings_supported => Some(*approval_policy),
            _ => None,
        }
        .filter(|policy| {
            *policy != confirmed.policy
                && policy.to_core() == config.permissions.approval_policy.value()
        });
        let reviewer = app.runtime_approvals_reviewer_override.filter(|reviewer| {
            !settings_supported
                && *reviewer != confirmed.reviewer
                && *reviewer == config.approvals_reviewer
        });
        (policy, reviewer.or(*approvals_reviewer).map(Into::into))
    } else if app.app_server_target.thread_params_mode()
        == crate::app_server_session::ThreadParamsMode::Remote
    {
        (
            Some(config.permissions.approval_policy.value().into()),
            approvals_reviewer.map(Into::into),
        )
    } else {
        (Some(*approval_policy), approvals_reviewer.map(Into::into))
    };
    // Only explicit choices may override the saved server profile.
    let explicit_profile = app
        .runtime_permission_profile_override
        .as_ref()
        .filter(|profile| {
            app.chat_widget.thread_id() == Some(thread_id)
                && profile.turn_override == RuntimePermissionProfileTurnOverride::LegacySandbox
                && app
                    .chat_widget
                    .confirmed_permissions
                    .as_ref()
                    .is_none_or(|confirmed| {
                        profile.matches_config(config)
                            && (profile.active_permission_profile != confirmed.active
                                || (confirmed.active.is_none()
                                    && profile.permission_profile != confirmed.profile))
                    })
        });
    let permissions_override = App::turn_permissions_override_from_config(
        config,
        selected_active.as_ref().or_else(|| {
            explicit_profile.and_then(|profile| profile.active_permission_profile.as_ref())
        }),
        explicit_profile.and_then(RuntimePermissionProfileOverride::turn_permission_profile),
    );
    TurnStartSettings {
        approval_policy: turn_approval_policy,
        approvals_reviewer: turn_approvals_reviewer,
        permissions: permissions_override,
    }
}
