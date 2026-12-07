use super::*;
use crate::legacy_core::config::PermissionProfileCatalogEntry;
use crate::permission_discovery::PermissionDiscovery as Discovery;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_READ_ONLY;
use codex_protocol::models::ManagedFileSystemPermissions;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_protocol::permissions::NetworkSandboxPolicy;
use pretty_assertions::assert_eq;

#[cfg(target_os = "windows")]
#[tokio::test]
async fn remote_windows_agent_permission_uses_server_selection() {
    let preset = builtin_approval_presets()
        .into_iter()
        .find(|preset| preset.id == "auto")
        .expect("Agent preset");
    let (mut chat, mut events, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.windows_sandbox_host = crate::app::WindowsSandboxHost::Remote;
    chat.windows_sandbox_config.mode = Some(WindowsSandboxSetupMode::Elevated);
    let actions = chat.permission_mode_actions(
        &preset,
        "Agent".to_string(),
        ApprovalsReviewer::User,
        /*profile_selection*/ None,
        /*return_to_permissions*/ false,
    );
    actions[0](&chat.app_event_tx);
    assert!(matches!(events.try_recv(), Ok(AppEvent::CodexOp(_))));
    assert!(matches!(
        events.try_recv(),
        Ok(AppEvent::UpdateAskForApprovalPolicy(_))
    ));
}

#[tokio::test]
async fn diff_profile_requires_a_matching_local_daemon_workspace() {
    use crate::branch_summary::PullRequestLookup;

    let (mut chat, _rx, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::active(
        PermissionProfile::read_only(),
        ActivePermissionProfile::new("project"),
    ))
    .unwrap();
    let cwd = chat.session_cwd().clone();
    let mut environments = [codex_app_server_protocol::ThreadEnvironment {
        environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.into(),
        cwd: cwd.clone().into(),
        runtime_workspace_roots: vec![cwd.clone().into()],
    }];
    chat.default_environment_cwd = crate::session_state::default_environment_cwd(&environments);
    assert_eq!(chat.diff_permission_profile(), None);

    chat.remote_connection = Some(crate::status::remote_connection::RemoteConnectionStatus {
        address: "local".into(),
        version: None,
        is_local_daemon: true,
        is_managed_daemon: false,
    });
    chat.thread_settings_confirmed = false;
    assert_eq!(chat.diff_permission_profile(), None);
    chat.thread_settings_confirmed = true;
    assert_eq!(chat.diff_permission_profile().as_deref(), Some("project"));
    assert_eq!(
        chat.pull_request_lookup(),
        PullRequestLookup::Profile("project".into())
    );

    environments[0]
        .runtime_workspace_roots
        .push(cwd.join("nested").unwrap().into());
    chat.default_environment_cwd = crate::session_state::default_environment_cwd(&environments);
    assert_eq!(chat.diff_permission_profile(), None);

    environments[0].runtime_workspace_roots.pop();
    environments[0].environment_id = "remote".into();
    chat.default_environment_cwd = crate::session_state::default_environment_cwd(&environments);
    assert_eq!(chat.diff_permission_profile(), None);
    assert_eq!(chat.pull_request_lookup(), PullRequestLookup::DaemonDefault);
    environments[0].environment_id = codex_exec_server::LOCAL_ENVIRONMENT_ID.into();
    chat.default_environment_cwd = crate::session_state::default_environment_cwd(&environments);
    chat.config.config_layer_stack = codex_config::ConfigLayerStack::new(
        vec![codex_config::ConfigLayerEntry::new(
            codex_config::ConfigLayerSource::SessionFlags,
            toml::from_str(
                r#"[permissions.project.filesystem]
":root" = "read""#,
            )
            .unwrap(),
        )],
        Default::default(),
        Default::default(),
    )
    .unwrap();
    assert_eq!(chat.diff_permission_profile(), None);
    assert_eq!(chat.pull_request_lookup(), PullRequestLookup::DaemonDefault);

    chat.config.config_layer_stack = requirements_stack(Default::default());
    chat.set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::legacy(
        PermissionProfile::Disabled,
    ))
    .unwrap();
    assert_eq!(
        chat.pull_request_lookup(),
        PullRequestLookup::Profile(":danger-full-access".into())
    );
    chat.config.config_layer_stack =
        requirements_stack(toml::from_str("[application.network]\nenabled = true").unwrap());
    assert_eq!(chat.pull_request_lookup(), PullRequestLookup::Skip);
}

#[tokio::test]
async fn permission_discovery_uses_server_catalog_for_remote_custom_selection() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.config.explicit_permission_profile_mode = false;
    chat.set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::active(
        PermissionProfile::workspace_write(),
        ActivePermissionProfile::new(":workspace"),
    ))
    .unwrap();
    let mut discovery = Discovery::local(&chat.config);
    discovery
        .profiles
        .push(codex_app_server_protocol::PermissionProfileSummary {
            id: "server-only".to_string(),
            description: Some("Description from the connected server.".to_string()),
            allowed: true,
        });
    discovery.requirements = Some(
        serde_json::from_value(serde_json::json!({
            "allowedApprovalsReviewers": ["user"],
            "allowedPermissionProfiles": {":workspace": true, "server-only": true}
        }))
        .unwrap(),
    );
    // Conflicting local availability must not disable server-provided choices.
    chat.config.config_layer_stack = requirements_stack(codex_config::ConfigRequirementsToml {
        allowed_sandbox_modes: Some(vec![codex_config::SandboxModeRequirement::ReadOnly]),
        ..Default::default()
    });
    chat.thread_id = Some(ThreadId::new());
    chat.open_permissions_popup();
    let request_id = chat.permission_popup_request_id.unwrap();
    rx.try_recv().unwrap();
    assert_chatwidget_snapshot!(
        "permission_discovery_loading",
        render_bottom_popup(&chat, /*width*/ 80)
    );
    chat.on_permission_profiles_loaded(request_id, Ok(discovery));
    assert_chatwidget_snapshot!(
        "permission_discovery_remote",
        render_bottom_popup(&chat, /*width*/ 110)
    );
    // Server-only alternatives are routed through App rather than resolved locally.
    chat.handle_key_event(KeyEvent::from(KeyCode::Char('2')));
    assert!(matches!(
        rx.try_recv().expect("server profile selection"),
        AppEvent::SelectPermissionProfile(PermissionProfileSelection { profile_id, .. })
            if profile_id == "server-only"
    ));
}

#[tokio::test]
async fn permissions_command_waits_for_covering_modal_before_selecting_profile() {
    let (mut chat, mut events, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.select_permission_profile(BUILT_IN_PERMISSION_PROFILE_READ_ONLY);
    let request_id = assert_matches!(
        events.try_recv(),
        Ok(AppEvent::FetchPermissionProfiles { request_id, .. }) => request_id
    );
    chat.bottom_pane.show_selection_view(SelectionViewParams {
        view_id: Some("other-modal"),
        title: Some("Other modal".to_string()),
        ..Default::default()
    });

    chat.on_permission_profiles_loaded(request_id, Ok(Discovery::local(&chat.config)));

    assert_eq!(chat.bottom_pane.active_view_id(), Some("other-modal"));
    assert!(events.try_recv().is_err());

    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));

    assert_matches!(
        events.try_recv(),
        Ok(AppEvent::SelectPermissionProfile(PermissionProfileSelection { profile_id, .. }))
            if profile_id == BUILT_IN_PERMISSION_PROFILE_READ_ONLY
    );
    assert_matches!(events.try_recv(), Ok(AppEvent::SettingsSelectionClosed));
}

#[tokio::test]
async fn cancelled_permissions_command_does_not_apply_after_later_modal() {
    let (mut chat, mut events, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.input_queue
        .queued_user_messages
        .push_back(UserMessage::from("follow-up").into());
    chat.select_permission_profile(BUILT_IN_PERMISSION_PROFILE_READ_ONLY);
    let request_id = assert_matches!(
        events.try_recv(),
        Ok(AppEvent::FetchPermissionProfiles { request_id, .. }) => request_id
    );
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
    assert_matches!(events.try_recv(), Ok(AppEvent::SettingsSelectionClosed));
    assert!(chat.input_queue.recovered_queue);

    chat.on_permission_profiles_loaded(request_id, Ok(Discovery::local(&chat.config)));
    chat.bottom_pane.show_selection_view(SelectionViewParams {
        view_id: Some("other-modal"),
        title: Some("Other modal".to_string()),
        ..Default::default()
    });
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));

    assert_matches!(events.try_recv(), Ok(AppEvent::SettingsSelectionClosed));
    assert!(
        events.try_recv().is_err(),
        "cancelled profile must not apply"
    );
}

#[tokio::test]
async fn permissions_command_preserves_full_access_confirmation() {
    let (mut chat, mut events, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.set_feature_enabled(Feature::GuardianApproval, /*enabled*/ true);
    chat.permission_discovery = Some(Discovery::local(&chat.config));
    chat.input_queue
        .queued_user_messages
        .push_back(UserMessage::from("follow-up").into());

    chat.dispatch_command_with_args(
        SlashCommand::Permissions,
        format!("{BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS} --reviewer=auto_review"),
        Vec::new(),
    );

    let (preset, return_to_permissions, profile_selection) = assert_matches!(
        events.try_recv(),
        Ok(AppEvent::OpenFullAccessConfirmation {
            preset,
            return_to_permissions,
            profile_selection: Some(profile_selection),
        }) if preset.id == "full-access"
            && profile_selection.profile_id == BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS
            && profile_selection.approvals_reviewer == Some(ApprovalsReviewer::AutoReview)
            => (preset, return_to_permissions, Some(profile_selection))
    );
    assert_matches!(events.try_recv(), Ok(AppEvent::SettingsSelectionClosed));
    chat.open_full_access_confirmation(preset, return_to_permissions, profile_selection);

    // Cancel returns to the picker; closing that picker must still recover the queue.
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    assert_matches!(events.try_recv(), Ok(AppEvent::OpenPermissionsPopup));
    chat.open_permissions_popup();
    assert_matches!(events.try_recv(), Ok(AppEvent::SettingsSelectionClosed));
    assert!(chat.inline_permission_profile_selection_pending());
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));

    assert_matches!(events.try_recv(), Ok(AppEvent::SettingsSelectionClosed));
    assert!(chat.inline_permission_profile_selection_pending());
    assert!(chat.recover_inline_permission_profile_selection());
    assert!(chat.input_queue.recovered_queue);
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn permissions_command_rejects_disabled_profile() {
    let (mut chat, mut events, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut discovery = Discovery::local(&chat.config);
    discovery.requirements = Some(
        serde_json::from_value(serde_json::json!({
            "allowedPermissionProfiles": {BUILT_IN_PERMISSION_PROFILE_READ_ONLY: false}
        }))
        .unwrap(),
    );
    chat.permission_discovery = Some(discovery);
    chat.input_queue
        .queued_user_messages
        .push_back(UserMessage::from("follow-up").into());

    chat.dispatch_command_with_args(
        SlashCommand::Permissions,
        BUILT_IN_PERMISSION_PROFILE_READ_ONLY.to_string(),
        Vec::new(),
    );

    let cell = assert_matches!(events.try_recv(), Ok(AppEvent::InsertHistoryCell(cell)) => cell);
    insta::assert_snapshot!(
        "permissions_command_disabled_profile",
        lines_to_single_string(&cell.display_lines(/*width*/ 80))
    );
    assert_matches!(events.try_recv(), Ok(AppEvent::SettingsSelectionClosed));
    assert!(chat.input_queue.recovered_queue);
}

#[tokio::test]
async fn permissions_command_rejects_unknown_profile() {
    let (mut chat, mut events, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.permission_discovery = Some(Discovery::local(&chat.config));

    chat.dispatch_command_with_args(
        SlashCommand::Permissions,
        "unknown-profile".to_string(),
        Vec::new(),
    );

    let cell = assert_matches!(events.try_recv(), Ok(AppEvent::InsertHistoryCell(cell)) => cell);
    insta::assert_snapshot!(
        "permissions_command_unknown_profile",
        lines_to_single_string(&cell.display_lines(/*width*/ 80))
    );
    assert_matches!(events.try_recv(), Ok(AppEvent::SettingsSelectionClosed));
}

#[tokio::test]
async fn invalidating_inline_permission_discovery_recovers_queued_input() {
    let (mut chat, mut events, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.input_queue
        .queued_user_messages
        .push_back(UserMessage::from("follow-up").into());
    chat.select_permission_profile(BUILT_IN_PERMISSION_PROFILE_READ_ONLY);
    let request_id = assert_matches!(
        events.try_recv(),
        Ok(AppEvent::FetchPermissionProfiles { request_id, .. }) => request_id
    );

    chat.invalidate_permission_discovery();

    assert_matches!(events.try_recv(), Ok(AppEvent::SettingsSelectionClosed));
    assert!(chat.input_queue.recovered_queue);
    chat.on_permission_profiles_loaded(request_id, Ok(Discovery::local(&chat.config)));
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn inline_permission_discovery_retry_preserves_profile_id() {
    let (mut chat, mut events, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.select_permission_profile("server-only");
    let request_id = assert_matches!(
        events.try_recv(),
        Ok(AppEvent::FetchPermissionProfiles { request_id, .. }) => request_id
    );
    chat.on_permission_profiles_loaded(
        request_id,
        Err("Failed to load permissions: disconnected".to_string()),
    );

    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    assert_matches!(
        events.try_recv(),
        Ok(AppEvent::ResolvePermissionProfile { profile_id }) if profile_id == "server-only"
    );
    assert_eq!(
        chat.bottom_pane.active_view_id(),
        Some("permission-profiles")
    );
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn permission_discovery_discards_stale_results_and_preserves_covering_modal() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.config.explicit_permission_profile_mode = true;
    chat.open_permissions_popup();
    let first = chat.permission_popup_request_id.unwrap();
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
    chat.on_permission_profiles_loaded(first, Ok(Discovery::local(&chat.config)));
    assert!(!chat.bottom_pane.has_active_view());
    chat.permission_discovery = None;
    chat.dispatch_command(SlashCommand::Permissions);
    while rx.try_recv().is_ok() {}
    chat.open_permissions_popup();
    let second = chat.permission_popup_request_id.unwrap();
    chat.on_permission_profiles_loaded(first, Ok(Discovery::local(&chat.config)));
    assert!(chat.permission_popup_request_is_current(second));
    chat.update_account_state(
        /*status_account_display*/ None, /*plan_type*/ None,
        /*has_chatgpt_account*/ false, /*has_codex_backend_auth*/ false,
    );
    chat.on_permission_profiles_loaded(second, Ok(Discovery::local(&chat.config)));
    assert!(!chat.bottom_pane.has_active_view());
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|event| matches!(event, AppEvent::SettingsSelectionClosed)),
        "an invalidated menu must settle the input hold"
    );

    chat.permission_discovery = None;
    chat.open_permissions_popup();
    let request_id = chat.permission_popup_request_id.unwrap();
    chat.on_request_user_input(crate::bottom_pane::UserInputRequest {
        request_id: codex_app_server_protocol::RequestId::String("question".into()),
        thread_id: codex_protocol::ThreadId::new(),
        questions: Vec::new(),
        is_blocking: true,
    });
    chat.on_permission_profiles_loaded(request_id, Ok(Discovery::local(&chat.config)));
    assert!(chat.bottom_pane.has_active_view());
    while rx.try_recv().is_ok() {}
    chat.dismiss_app_server_request(&ResolvedAppServerRequest::UserInput {
        request_id: codex_app_server_protocol::RequestId::String("question".into()),
    });
    assert!(!chat.bottom_pane.has_active_view());
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|event| matches!(event, AppEvent::SettingsSelectionClosed)),
        "resolving the covering request must release the permissions hold"
    );
}

#[tokio::test]
async fn permission_discovery_failure_can_retry_and_empty_catalog_keeps_current_profile() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.config.explicit_permission_profile_mode = true;
    chat.set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::active(
        PermissionProfile::workspace_write(),
        ActivePermissionProfile::new("current-profile"),
    ))
    .unwrap();
    chat.open_permissions_popup();
    let request_id = chat.permission_popup_request_id.unwrap();
    rx.try_recv().unwrap();
    chat.on_permission_profiles_loaded(
        request_id,
        Err("Failed to load permissions: disconnected".to_string()),
    );
    assert_chatwidget_snapshot!(
        "permission_discovery_failure",
        render_bottom_popup(&chat, /*width*/ 80)
    );
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    assert!(matches!(rx.try_recv(), Ok(AppEvent::OpenPermissionsPopup)));
    chat.open_permissions_popup();
    let request_id = chat.permission_popup_request_id.unwrap();
    rx.try_recv().unwrap();
    let mut discovery = Discovery::local(&chat.config);
    discovery.profiles.clear();
    chat.on_permission_profiles_loaded(request_id, Ok(discovery));
    assert_chatwidget_snapshot!(
        "permission_discovery_empty",
        render_bottom_popup(&chat, /*width*/ 100)
    );
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    assert!(rx.try_recv().is_err());
}

fn app_server_workspace_write_profile(extra_root: AbsolutePathBuf) -> PermissionProfile {
    PermissionProfile::Managed {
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
                    path: FileSystemPath::Special {
                        value: FileSystemSpecialPath::ProjectRoots { subpath: None },
                    },
                    access: FileSystemAccessMode::Write,
                    missing_path_behavior: None,
                },
                FileSystemSandboxEntry {
                    path: FileSystemPath::Special {
                        value: FileSystemSpecialPath::SlashTmp,
                    },
                    access: FileSystemAccessMode::Write,
                    missing_path_behavior: None,
                },
                FileSystemSandboxEntry {
                    path: FileSystemPath::Special {
                        value: FileSystemSpecialPath::Tmpdir,
                    },
                    access: FileSystemAccessMode::Write,
                    missing_path_behavior: None,
                },
                FileSystemSandboxEntry {
                    path: extra_root.into(),
                    access: FileSystemAccessMode::Write,
                    missing_path_behavior: None,
                },
            ],
            glob_scan_max_depth: None,
        },
    }
}

pub(super) fn requirements_stack(
    requirements_toml: codex_config::ConfigRequirementsToml,
) -> ConfigLayerStack {
    let mut requirements_with_sources = codex_config::ConfigRequirementsWithSources::default();
    requirements_with_sources
        .merge_unset_fields(RequirementSource::Unknown, requirements_toml.clone());
    let requirements = codex_config::ConfigRequirements::try_from(requirements_with_sources)
        .expect("windows sandbox requirements");

    ConfigLayerStack::new(Vec::new(), requirements, requirements_toml)
        .expect("test config layer stack")
}

#[tokio::test]
async fn approvals_selection_popup_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.set_feature_enabled(Feature::GuardianApproval, /*enabled*/ false);
    chat.open_approvals_popup();

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    #[cfg(target_os = "windows")]
    insta::with_settings!({ snapshot_suffix => "windows" }, {
        assert_chatwidget_snapshot!("approvals_selection_popup", popup);
    });
    #[cfg(not(target_os = "windows"))]
    assert_chatwidget_snapshot!("approvals_selection_popup", popup);
}

#[tokio::test]
async fn profile_permissions_selection_popup_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.config.explicit_permission_profile_mode = true;
    chat.config
        .permissions
        .set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::active(
            PermissionProfile::workspace_write(),
            ActivePermissionProfile::new(":workspace"),
        ))
        .expect("set active profile");

    chat.open_permission_profiles_popup(Discovery::local(&chat.config));

    assert_chatwidget_snapshot!(
        "profile_permissions_selection_popup",
        render_bottom_popup(&chat, /*width*/ 80)
    );
}

#[tokio::test]
async fn profile_permissions_selection_popup_with_disallowed_full_access_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.config.explicit_permission_profile_mode = true;
    chat.config.config_layer_stack = requirements_stack(codex_config::ConfigRequirementsToml {
        allowed_sandbox_modes: Some(vec![
            codex_config::SandboxModeRequirement::ReadOnly,
            codex_config::SandboxModeRequirement::WorkspaceWrite,
        ]),
        ..Default::default()
    });

    let mut discovery = Discovery::local(&chat.config);
    discovery
        .profiles
        .iter_mut()
        .find(|profile| profile.id == ":danger-full-access")
        .unwrap()
        .allowed = false;
    chat.open_permission_profiles_popup(discovery);

    assert_chatwidget_snapshot!(
        "profile_permissions_selection_popup_with_disallowed_full_access",
        render_bottom_popup(&chat, /*width*/ 80)
    );
}

#[tokio::test]
async fn profile_permissions_selection_popup_with_custom_profiles_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.config.explicit_permission_profile_mode = true;
    chat.config.custom_permission_profiles = vec![
        PermissionProfileCatalogEntry {
            id: "locked-down".to_string(),
            description: Some("Inspect and patch only approved workspace files.".to_string()),
            allowed: true,
        },
        PermissionProfileCatalogEntry {
            id: "web-enabled".to_string(),
            description: Some("Workspace profile with network access.".to_string()),
            allowed: false,
        },
    ];
    chat.config
        .permissions
        .set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::active(
            PermissionProfile::workspace_write(),
            ActivePermissionProfile::new("locked-down"),
        ))
        .expect("set active profile");

    chat.open_permission_profiles_popup(Discovery::local(&chat.config));

    assert_chatwidget_snapshot!(
        "profile_permissions_selection_popup_with_custom_profiles",
        render_bottom_popup(&chat, /*width*/ 80)
    );
}

#[tokio::test]
async fn profile_permissions_selection_emits_named_profile_event_only() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    #[cfg(target_os = "windows")]
    {
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    }
    chat.config.explicit_permission_profile_mode = true;
    chat.config
        .permissions
        .set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::active(
            PermissionProfile::workspace_write(),
            ActivePermissionProfile::new(":workspace"),
        ))
        .expect("set active profile");

    chat.open_permission_profiles_popup(Discovery::local(&chat.config));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
    assert_eq!(events.len(), 1);
    assert!(chat.try_select_permission_profile(
        &Discovery::local(&chat.config),
        ":ask-for-approval",
        /*requested_approval_policy*/ None,
        /*requested_reviewer*/ None,
    ));
    for event in events
        .into_iter()
        .chain(std::iter::from_fn(|| rx.try_recv().ok()))
    {
        assert!(matches!(
            event,
            AppEvent::SelectPermissionProfile(PermissionProfileSelection {
                profile_id,
                approval_policy: Some(AskForApproval::OnRequest),
                approvals_reviewer: Some(ApprovalsReviewer::User),
                display_label,
            }) if profile_id == ":workspace" && display_label == "Ask for approval"
        ));
    }
}

#[tokio::test]
async fn profile_permissions_selection_emits_active_custom_profile() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.config.explicit_permission_profile_mode = true;
    chat.config.custom_permission_profiles = vec![PermissionProfileCatalogEntry {
        id: "locked-down".to_string(),
        description: None,
        allowed: true,
    }];
    chat.config
        .permissions
        .set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::active(
            PermissionProfile::workspace_write(),
            ActivePermissionProfile::new("locked-down"),
        ))
        .expect("set active profile");

    chat.open_permission_profiles_popup(Discovery::local(&chat.config));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        AppEvent::SelectPermissionProfile(PermissionProfileSelection {
            profile_id,
            approval_policy: None,
            approvals_reviewer: None,
            display_label,
        }) if profile_id == "locked-down" && display_label == "locked-down"
    ));
}

#[tokio::test]
async fn profile_permissions_selection_emits_auto_review_mode_event() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    #[cfg(target_os = "windows")]
    {
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    }
    chat.config.explicit_permission_profile_mode = true;
    chat.config
        .permissions
        .set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::active(
            PermissionProfile::workspace_write(),
            ActivePermissionProfile::new(":workspace"),
        ))
        .expect("set active profile");

    chat.open_permission_profiles_popup(Discovery::local(&chat.config));
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
    assert_eq!(events.len(), 1);
    assert!(chat.try_select_permission_profile(
        &Discovery::local(&chat.config),
        ":approve-for-me",
        /*requested_approval_policy*/ None,
        /*requested_reviewer*/ None,
    ));
    for event in events
        .into_iter()
        .chain(std::iter::from_fn(|| rx.try_recv().ok()))
    {
        assert!(matches!(
            event,
            AppEvent::SelectPermissionProfile(PermissionProfileSelection {
                profile_id,
                approval_policy: Some(AskForApproval::OnRequest),
                approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
                display_label,
            }) if profile_id == ":workspace" && display_label == "Approve for me"
        ));
    }
}

#[tokio::test]
async fn permissions_command_selects_auto_review_mode() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    #[cfg(target_os = "windows")]
    {
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    }
    chat.config.explicit_permission_profile_mode = true;
    chat.set_feature_enabled(Feature::GuardianApproval, /*enabled*/ true);
    chat.permission_discovery = Some(Discovery::local(&chat.config));

    chat.select_permission_profile(
        ":workspace --approval-policy on-request --reviewer auto_review",
    );

    assert_matches!(
        rx.try_recv(),
        Ok(AppEvent::SelectPermissionProfile(PermissionProfileSelection {
            profile_id,
            approval_policy: Some(AskForApproval::OnRequest),
            approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
            display_label,
        })) if profile_id == ":workspace" && display_label == "Approve for me"
    );
}

#[tokio::test]
async fn permissions_command_restores_quoted_profile_and_complete_settings() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let granular = AskForApproval::Granular {
        sandbox_approval: false,
        rules: true,
        skill_approval: false,
        request_permissions: true,
        mcp_elicitations: false,
    };
    chat.config.custom_permission_profiles = vec![PermissionProfileCatalogEntry {
        id: "team review".to_string(),
        description: None,
        allowed: true,
    }];
    chat.permission_discovery = Some(Discovery::local(&chat.config));
    let policy = serde_json::to_string(&granular).expect("granular policy serializes");

    chat.select_permission_profile(&format!(
        "'team review' --approval-policy='{policy}' --reviewer user"
    ));

    assert_matches!(
        rx.try_recv(),
        Ok(AppEvent::SelectPermissionProfile(PermissionProfileSelection {
            profile_id,
            approval_policy: Some(actual_policy),
            approvals_reviewer: Some(ApprovalsReviewer::User),
            display_label,
        })) if profile_id == "team review"
            && display_label == "team review"
            && actual_policy == granular
    );
}

#[tokio::test]
async fn permissions_command_rejects_unavailable_auto_review_and_settles_input() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::GuardianApproval, /*enabled*/ false);
    chat.permission_discovery = Some(Discovery::local(&chat.config));
    chat.input_queue
        .queued_user_messages
        .push_back(UserMessage::from("follow-up").into());

    chat.select_permission_profile(":workspace --reviewer=auto_review");

    let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, AppEvent::SelectPermissionProfile(_)))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AppEvent::SettingsSelectionClosed))
    );
    assert!(chat.input_queue.recovered_queue);
}

#[tokio::test]
async fn invalid_permissions_arguments_settle_suppressed_input() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.input_queue
        .queued_user_messages
        .push_back(UserMessage::from("follow-up").into());
    chat.set_queue_autosend_suppressed(/*suppressed*/ true);

    chat.select_permission_profile(":workspace --reviewer=bogus");

    assert!(chat.input_queue.recovered_queue);
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|event| matches!(event, AppEvent::SettingsSelectionClosed))
    );
}

#[tokio::test]
async fn profile_permissions_full_access_always_opens_confirmation() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.config.explicit_permission_profile_mode = true;
    chat.set_feature_enabled(Feature::GuardianApproval, /*enabled*/ false);
    chat.local_settings.notices.hide_full_access_warning = Some(true);

    chat.open_permission_profiles_popup(Discovery::local(&chat.config));
    chat.handle_key_event(KeyEvent::from(KeyCode::Up));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        AppEvent::OpenFullAccessConfirmation {
            preset,
            return_to_permissions: true,
            profile_selection: Some(PermissionProfileSelection {
                profile_id,
                approval_policy: Some(AskForApproval::Never),
                approvals_reviewer: Some(ApprovalsReviewer::User),
                display_label,
            }),
        } if preset.id == "full-access"
            && profile_id == BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS
            && display_label == "Full Access"
    ));
}

#[cfg(target_os = "windows")]
#[tokio::test]
#[serial]
async fn approvals_selection_popup_snapshot_windows_degraded_sandbox() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.windows_sandbox_local_server = true;

    chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));

    chat.open_approvals_popup();

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        popup.contains("Ask for approval (non-admin sandbox)"),
        "expected degraded sandbox label in approvals popup: {popup}"
    );
    assert!(
        popup.contains("/setup-default-sandbox"),
        "expected setup hint in approvals popup: {popup}"
    );
    assert!(
        popup.contains("non-admin sandbox"),
        "expected degraded sandbox note in approvals popup: {popup}"
    );
    assert!(chat.builtin_command_flags().allow_elevate_sandbox);
    chat.windows_sandbox_config.requirements =
        Some(Some(vec![WindowsSandboxSetupMode::Unelevated]));
    assert!(!chat.builtin_command_flags().allow_elevate_sandbox);
}

#[tokio::test]
async fn preset_matching_accepts_workspace_write_with_extra_roots() {
    let preset = builtin_approval_presets()
        .into_iter()
        .find(|p| p.id == "auto")
        .expect("auto preset exists");
    let current_profile = app_server_workspace_write_profile(test_path_buf("/tmp/extra").abs());
    let cwd = test_path_buf("/tmp/project").abs();

    assert!(
        ChatWidget::preset_matches_current(
            AskForApproval::OnRequest,
            &current_profile,
            cwd.as_path(),
            &preset
        ),
        "WorkspaceWrite with extra roots should still match the Ask for approval preset"
    );
    assert!(
        !ChatWidget::preset_matches_current(
            AskForApproval::Never,
            &current_profile,
            cwd.as_path(),
            &preset
        ),
        "approval mismatch should prevent matching the preset"
    );
}

#[tokio::test]
async fn preset_matching_does_not_treat_non_cwd_writable_profile_as_read_only() {
    let preset = builtin_approval_presets()
        .into_iter()
        .find(|p| p.id == "read-only")
        .expect("read-only preset exists");
    let current_profile: PermissionProfile = PermissionProfile::Managed {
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
                        path: test_path_buf("/tmp/writable").abs().into(),
                    },
                    access: FileSystemAccessMode::Write,
                    missing_path_behavior: None,
                },
            ],
            glob_scan_max_depth: None,
        },
    };
    let cwd = test_path_buf("/tmp/project").abs();

    assert!(
        !ChatWidget::preset_matches_current(
            AskForApproval::OnRequest,
            &current_profile,
            cwd.as_path(),
            &preset
        ),
        "profiles with any writable root should not be classified as Read Only"
    );
}

#[tokio::test]
async fn full_access_confirmation_popup_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let preset = builtin_approval_presets()
        .into_iter()
        .find(|preset| preset.id == "full-access")
        .expect("full access preset");
    chat.open_full_access_confirmation(
        preset, /*return_to_permissions*/ false, /*profile_selection*/ None,
    );

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("full_access_confirmation_popup", popup);
}

#[cfg(target_os = "windows")]
#[tokio::test]
async fn windows_auto_mode_prompt_requests_enabling_sandbox_feature() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let preset = builtin_approval_presets()
        .into_iter()
        .find(|preset| preset.id == "auto")
        .expect("auto preset");
    chat.open_windows_sandbox_enable_prompt(preset, /*profile_selection*/ None);

    let popup = render_bottom_popup(&chat, /*width*/ 120);
    assert!(
        popup.contains("requires Administrator permissions"),
        "expected auto mode prompt to mention Administrator permissions, popup: {popup}"
    );
    assert!(
        popup.contains("Use non-admin sandbox"),
        "expected auto mode prompt to include non-admin fallback option, popup: {popup}"
    );
}

#[tokio::test]
async fn startup_prompts_for_windows_sandbox_when_agent_requested() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let cwd = tempfile::tempdir().unwrap();
    chat.config = crate::legacy_core::config::ConfigBuilder::default()
        .codex_home(chat.config.codex_home.to_path_buf())
        .loader_overrides(codex_config::LoaderOverrides::without_managed_config_for_tests())
        .harness_overrides(crate::legacy_core::config::ConfigOverrides {
            cwd: Some(cwd.path().to_path_buf()),
            ..Default::default()
        })
        .build()
        .await
        .unwrap();
    assert!(chat.config.config_layer_stack.is_projectless());
    let approval = codex_protocol::protocol::AskForApproval::Granular(
        codex_protocol::protocol::GranularApprovalConfig {
            sandbox_approval: false,
            rules: false,
            skill_approval: false,
            request_permissions: true,
            mcp_elicitations: true,
        },
    );
    chat.config
        .permissions
        .approval_policy
        .set(approval)
        .unwrap();
    chat.set_windows_sandbox_mode(/*mode*/ None);

    chat.maybe_prompt_windows_sandbox_enable(/*show_now*/ true);

    let popup = render_bottom_popup(&chat, /*width*/ 120);
    assert!(
        popup.contains("requires Administrator permissions"),
        "expected startup prompt to mention Administrator permissions: {popup}"
    );
    assert!(
        popup.contains("Set up default sandbox"),
        "expected startup prompt to offer default sandbox setup: {popup}"
    );
    assert!(
        popup.contains("Use non-admin sandbox"),
        "expected startup prompt to offer non-admin fallback: {popup}"
    );
    assert!(
        popup.contains("Quit"),
        "expected startup prompt to offer quit action: {popup}"
    );
    assert_chatwidget_snapshot!("projectless_windows_sandbox_setup", popup);
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    let preset = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::BeginWindowsSandboxElevatedSetup { preset, .. } => Some(preset),
            _ => None,
        })
        .expect("sandbox setup event");
    assert_eq!(preset.approval, approval);
}

#[cfg(target_os = "windows")]
#[tokio::test]
async fn startup_windows_sandbox_prompt_blocks_disallowed_unelevated_fallback() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.set_windows_sandbox_mode(/*mode*/ None);
    chat.windows_sandbox_config.requirements = Some(Some(vec![WindowsSandboxSetupMode::Elevated]));

    chat.maybe_prompt_windows_sandbox_enable(/*show_now*/ true);

    let popup = render_bottom_popup(&chat, /*width*/ 120);
    assert!(
        popup.contains("Your organization requires the default Codex agent sandbox"),
        "expected required sandbox prompt copy: {popup}"
    );
    assert!(
        !popup.contains("Use non-admin sandbox"),
        "expected required sandbox prompt to hide non-admin fallback: {popup}"
    );
}

#[tokio::test]
async fn windows_sandbox_help_links_keep_complete_wrapped_destinations() {
    let url = "https://developers.openai.com/codex/windows";
    for fallback in [false, true] {
        let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        let preset = builtin_approval_presets()
            .into_iter()
            .find(|preset| preset.id == "auto")
            .unwrap();
        if fallback {
            chat.open_windows_sandbox_fallback_prompt(preset, /*profile_selection*/ None);
        } else {
            chat.open_windows_sandbox_enable_prompt(preset, /*profile_selection*/ None);
        }
        let area = Rect::new(0, 0, 40, 24);
        let mut buf = Buffer::empty(area);
        chat.bottom_pane.render(area, &mut buf);
        let linked = buf
            .content
            .iter()
            .filter(|cell| cell.symbol().contains("\x1b]8;;"))
            .map(|cell| {
                assert!(cell.symbol().starts_with(&format!("\x1b]8;;{url}\x07")));
                crate::terminal_hyperlinks::strip_osc8(cell.symbol())
            })
            .collect::<String>();
        assert_eq!(linked, url);
        if !fallback {
            let visible = buf
                .content
                .chunks(40)
                .map(|row| {
                    row.iter()
                        .map(|cell| crate::terminal_hyperlinks::strip_osc8(cell.symbol()))
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            insta::assert_snapshot!("windows_sandbox_wrapped_help_url", visible);
        }
    }
}

#[tokio::test]
async fn windows_sandbox_required_enable_prompt_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.windows_sandbox_config.requirements = Some(Some(vec![WindowsSandboxSetupMode::Elevated]));
    let preset = builtin_approval_presets()
        .into_iter()
        .find(|preset| preset.id == "auto")
        .expect("auto preset");

    chat.open_windows_sandbox_enable_prompt(preset, /*profile_selection*/ None);

    assert_chatwidget_snapshot!(
        "windows_sandbox_required_enable_prompt",
        render_bottom_popup(&chat, /*width*/ 120)
    );
}

#[tokio::test]
async fn windows_sandbox_required_enable_prompt_reopens_on_cancel_when_unelevated_allowed() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.windows_sandbox_config.mode = Some(WindowsSandboxSetupMode::Elevated);
    chat.windows_sandbox_config.requirements = Some(Some(vec![
        WindowsSandboxSetupMode::Elevated,
        WindowsSandboxSetupMode::Unelevated,
    ]));
    let preset = builtin_approval_presets()
        .into_iter()
        .find(|preset| preset.id == "auto")
        .expect("auto preset");

    chat.open_windows_sandbox_enable_prompt(preset, /*profile_selection*/ None);
    chat.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::OpenWindowsSandboxEnablePrompt { .. })
    ));
}

#[tokio::test]
async fn fragmented_terminal_response_cannot_select_non_admin_windows_sandbox() {
    for use_fallback_prompt in [false, true] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        let preset = builtin_approval_presets()
            .into_iter()
            .find(|preset| preset.id == "auto")
            .expect("auto preset");

        if use_fallback_prompt {
            chat.open_windows_sandbox_fallback_prompt(preset, /*profile_selection*/ None);
        } else {
            chat.open_windows_sandbox_enable_prompt(preset, /*profile_selection*/ None);
        }

        for character in "20;rgb:2222/ffff/ffff".chars() {
            chat.handle_key_event(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
            assert!(
                !matches!(
                    rx.try_recv(),
                    Ok(AppEvent::BeginWindowsSandboxLegacySetup { .. })
                ),
                "a fragmented terminal response must not choose the non-admin sandbox"
            );
        }

        assert!(chat.has_active_view());
        chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            rx.try_recv(),
            Ok(AppEvent::BeginWindowsSandboxLegacySetup { .. })
        ));
    }
}

#[tokio::test]
async fn windows_sandbox_setup_starts_a_fresh_status_clock() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.bottom_pane
        .reset_status_timer(Duration::from_secs(/*secs*/ 125));

    chat.show_windows_sandbox_setup_status();
    let setup = render_bottom_popup(&chat, /*width*/ 80);
    assert!(setup.contains("Setting up sandbox"));
    assert!(setup.contains("(0s"));
    assert_chatwidget_snapshot!(
        "windows_sandbox_setup_fresh_clock",
        setup.replace(&chat.config.cwd.display().to_string(), "[CWD]")
    );

    chat.clear_windows_sandbox_setup_status();
    chat.bottom_pane.set_task_running(/*running*/ true);
    let working = render_bottom_popup(&chat, /*width*/ 80);
    assert!(working.contains("Working"));
    assert!(!working.contains("Setting up sandbox"));
}

#[tokio::test]
async fn required_windows_sandbox_setup_defers_configured_initial_prompt() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let initial_prompt = "fix required sandbox startup".to_string();

    chat.windows_sandbox_config.mode = Some(WindowsSandboxSetupMode::Elevated);
    chat.windows_sandbox_config.requirements = Some(Some(vec![
        WindowsSandboxSetupMode::Elevated,
        WindowsSandboxSetupMode::Unelevated,
    ]));
    chat.initial_user_message =
        create_initial_user_message(Some(initial_prompt.clone()), Vec::new(), Vec::new());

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
        model: "gpt-test".to_string(),
        model_provider_id: "test-provider".to_string(),
        service_tier: None,
        approval_policy: AskForApproval::OnRequest,
        approvals_reviewer: ApprovalsReviewer::User,
        permission_profile: PermissionProfile::workspace_write(),
        active_permission_profile: None,
        cwd: test_project_path().abs().into(),
        runtime_workspace_roots: Vec::new(),
        instruction_source_paths: Vec::new(),
        reasoning_effort: None,
        collaboration_mode: None,
        message_history: None,
        network_proxy: None,
        rollout_path: Some(PathBuf::new()),
    });
    drain_insert_history(&mut rx);

    assert!(chat.initial_user_message.is_some());
    while let Ok(op) = op_rx.try_recv() {
        assert!(
            !matches!(op, Op::UserTurn { .. }),
            "required sandbox setup should hold the configured initial prompt"
        );
    }

    chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    chat.submit_initial_user_message_if_pending();

    let Op::UserTurn { items, .. } = next_submit_op(&mut op_rx) else {
        panic!("expected initial prompt submission after setup is no longer required");
    };
    assert_eq!(
        items,
        vec![UserInput::Text {
            text: initial_prompt,
            text_elements: Vec::new(),
        }]
    );
}

#[tokio::test]
async fn mixed_executors_restore_required_sandbox_prompt_without_submitting() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.windows_sandbox_local_server = true;
    chat.windows_sandbox_host = crate::app::WindowsSandboxHost::Mixed;
    chat.windows_sandbox_elevated_setup_complete = true;
    chat.windows_sandbox_config.mode = Some(WindowsSandboxSetupMode::Elevated);
    chat.windows_sandbox_config.requirements = None;
    chat.initial_user_message =
        create_initial_user_message(Some("review this".to_string()), Vec::new(), Vec::new());

    chat.submit_initial_user_message_if_pending();
    assert!(chat.initial_user_message.is_some());
    assert_eq!(chat.composer_text_with_pending(), "");
    assert!(op_rx.try_recv().is_err());

    chat.windows_sandbox_config.requirements = Some(None);
    chat.submit_initial_user_message_if_pending();
    let Op::UserTurn { items, .. } = next_submit_op(&mut op_rx) else {
        panic!("expected initial prompt submission after unrestricted policy loads");
    };
    assert_eq!(
        items,
        vec![UserInput::Text {
            text: "review this".to_string(),
            text_elements: Vec::new(),
        }]
    );

    chat.windows_sandbox_config.requirements = Some(Some(vec![WindowsSandboxSetupMode::Elevated]));
    chat.initial_user_message = Some("review this".into());
    chat.submit_initial_user_message_if_pending();
    assert_eq!(chat.composer_text_with_pending(), "review this");
    assert_no_submit_op(&mut op_rx);
}

#[tokio::test]
async fn windows_sandbox_required_fallback_prompt_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.windows_sandbox_config.requirements = Some(Some(vec![WindowsSandboxSetupMode::Elevated]));
    let preset = builtin_approval_presets()
        .into_iter()
        .find(|preset| preset.id == "auto")
        .expect("auto preset");

    chat.open_windows_sandbox_fallback_prompt(preset, /*profile_selection*/ None);

    let popup = render_bottom_popup(&chat, /*width*/ 120);
    assert_chatwidget_snapshot!("windows_sandbox_required_fallback_prompt", popup);
}

#[cfg(target_os = "windows")]
#[tokio::test]
async fn startup_does_not_prompt_for_windows_sandbox_when_not_requested() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.set_windows_sandbox_mode(/*mode*/ None);
    chat.maybe_prompt_windows_sandbox_enable(/*show_now*/ false);

    assert!(
        chat.bottom_pane.no_modal_or_popup_active(),
        "expected no startup sandbox NUX popup when startup trigger is false"
    );
}

#[tokio::test]
async fn approvals_popup_shows_disabled_presets() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.config.permissions.approval_policy = Constrained::new(
        AskForApproval::OnRequest.to_core(),
        |candidate| match AskForApproval::from(*candidate) {
            AskForApproval::OnRequest => Ok(()),
            _ => Err(invalid_value(
                candidate.to_string(),
                "this message should be printed in the description",
            )),
        },
    )
    .expect("construct constrained approval policy");
    chat.open_approvals_popup();

    let width = 80;
    let height = chat.desired_height(width);
    let mut terminal =
        ratatui::Terminal::new(VT100Backend::new(width, height)).expect("create terminal");
    terminal
        .draw(|f| chat.render(f.area(), f.buffer_mut()))
        .expect("render approvals popup");

    let screen = terminal.backend().vt100().screen().contents();
    let collapsed = screen.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        collapsed.contains("(disabled)"),
        "disabled preset label should be shown"
    );
    assert!(
        collapsed.contains("this message should be printed in the description"),
        "disabled preset reason should be shown"
    );
}

#[tokio::test]
async fn approvals_popup_navigation_skips_disabled() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::GuardianApproval, /*enabled*/ false);

    chat.config.permissions.approval_policy = Constrained::new(
        AskForApproval::OnRequest.to_core(),
        |candidate| match AskForApproval::from(*candidate) {
            AskForApproval::OnRequest => Ok(()),
            _ => Err(invalid_value(candidate.to_string(), "[on-request]")),
        },
    )
    .expect("construct constrained approval policy");
    chat.open_approvals_popup();

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    let mut disabled_shortcut = None;
    let mut row_number = 0;
    for line in popup.lines() {
        let row = line
            .trim_start()
            .strip_prefix('\u{203a}')
            .unwrap_or_else(|| line.trim_start())
            .trim_start();
        let mut chars = row.chars();
        let has_numeric_shortcut =
            chars.next().is_some_and(|ch| ch.is_ascii_digit()) && chars.next() == Some('.');
        if has_numeric_shortcut || row.contains("(disabled)") {
            row_number += 1;
            if row.contains("(disabled)") {
                disabled_shortcut = char::from_digit(row_number, 10);
                break;
            }
        }
    }
    let disabled_shortcut = disabled_shortcut
        .unwrap_or_else(|| panic!("expected at least one disabled selection row: {popup}"));

    for _ in 0..10 {
        chat.handle_key_event(KeyEvent::from(KeyCode::Down));
        let popup = render_bottom_popup(&chat, /*width*/ 80);
        let selected_disabled = popup
            .lines()
            .find(|line| line.trim_start().starts_with('\u{203a}'))
            .expect("expected a selected selection row")
            .contains("(disabled)");
        assert!(
            !selected_disabled,
            "navigation should skip disabled rows: {popup}"
        );
    }

    // Press the hidden numeric shortcut for a disabled row; it should not close
    // the popup or accept the preset.
    chat.handle_key_event(KeyEvent::from(KeyCode::Char(disabled_shortcut)));

    // Ensure the popup remains open and no selection actions were sent.
    let screen = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        screen.contains("Update Model Permissions"),
        "popup should remain open after selecting a disabled entry"
    );
    assert!(
        op_rx.try_recv().is_err(),
        "no actions should be dispatched yet"
    );
    assert!(rx.try_recv().is_err(), "no history should be emitted");

    // Press Enter; selection should land on an enabled preset and dispatch updates.
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    let mut app_events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        app_events.push(ev);
    }
    assert!(
        app_events.iter().any(|ev| matches!(
            ev,
            AppEvent::CodexOp(Op::OverrideTurnContext {
                approval_policy: Some(AskForApproval::OnRequest),
                ..
            })
        )),
        "enter should select an enabled preset"
    );
    assert!(
        !app_events.iter().any(|ev| matches!(
            ev,
            AppEvent::CodexOp(Op::OverrideTurnContext {
                approval_policy: Some(AskForApproval::Never),
                ..
            })
        )),
        "disabled preset should not be selected"
    );
}

#[tokio::test]
async fn permissions_selection_emits_history_cell_when_selection_changes() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    #[cfg(target_os = "windows")]
    {
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    }
    chat.set_feature_enabled(Feature::GuardianApproval, /*enabled*/ true);
    chat.open_permissions_popup();
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let cells = drain_insert_history(&mut rx);
    assert_eq!(
        cells.len(),
        1,
        "expected one permissions selection history cell"
    );
    let rendered = lines_to_single_string(&cells[0]);
    assert!(
        rendered.contains("Permissions updated to"),
        "expected permissions selection history message, got: {rendered}"
    );
}

#[tokio::test]
async fn permissions_selection_history_snapshot_after_mode_switch() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    #[cfg(target_os = "windows")]
    {
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    }
    chat.set_feature_enabled(Feature::GuardianApproval, /*enabled*/ false);
    chat.open_permissions_popup();
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    #[cfg(target_os = "windows")]
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let (preset, return_to_permissions, profile_selection) =
        std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::OpenFullAccessConfirmation {
                    preset,
                    return_to_permissions,
                    profile_selection,
                } => Some((preset, return_to_permissions, profile_selection)),
                _ => None,
            })
            .expect("expected full access confirmation event");
    chat.open_full_access_confirmation(preset, return_to_permissions, profile_selection);
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let cells = drain_insert_history(&mut rx);
    assert_eq!(cells.len(), 1, "expected one mode-switch history cell");
    assert_chatwidget_snapshot!(
        "permissions_selection_history_after_mode_switch",
        lines_to_single_string(&cells[0])
    );
}

#[tokio::test]
async fn permissions_selection_history_snapshot_full_access_to_default() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    #[cfg(target_os = "windows")]
    {
        chat.windows_sandbox_local_server = true;
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    }
    chat.config
        .permissions
        .approval_policy
        .set(AskForApproval::Never.to_core())
        .expect("set approval policy");
    chat.config
        .permissions
        .set_permission_profile(PermissionProfile::Disabled)
        .expect("set permission profile");

    chat.open_permissions_popup();
    let popup = render_bottom_popup(&chat, /*width*/ 120);
    chat.handle_key_event(KeyEvent::from(KeyCode::Up));
    if popup.contains("Approve for me") {
        chat.handle_key_event(KeyEvent::from(KeyCode::Up));
    }
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let cells = drain_insert_history(&mut rx);
    assert_eq!(cells.len(), 1, "expected one mode-switch history cell");
    #[cfg(target_os = "windows")]
    insta::with_settings!({ snapshot_suffix => "windows" }, {
        assert_chatwidget_snapshot!(
            "permissions_selection_history_full_access_to_default",
            lines_to_single_string(&cells[0])
        );
    });
    #[cfg(not(target_os = "windows"))]
    assert_chatwidget_snapshot!(
        "permissions_selection_history_full_access_to_default",
        lines_to_single_string(&cells[0])
    );
}

#[tokio::test]
async fn permissions_selection_emits_history_cell_when_current_is_selected() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    #[cfg(target_os = "windows")]
    {
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    }
    chat.config
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest.to_core())
        .expect("set approval policy");
    chat.config
        .permissions
        .set_permission_profile(PermissionProfile::workspace_write())
        .expect("set permission profile");

    chat.open_permissions_popup();
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let cells = drain_insert_history(&mut rx);
    assert_eq!(
        cells.len(),
        1,
        "expected history cell even when selecting current permissions"
    );
    let rendered = lines_to_single_string(&cells[0]);
    assert!(
        rendered.contains("Permissions updated to"),
        "expected permissions update history message, got: {rendered}"
    );
}

#[tokio::test]
async fn permissions_selection_hides_auto_review_when_feature_disabled() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    #[cfg(target_os = "windows")]
    {
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    }
    chat.set_feature_enabled(Feature::GuardianApproval, /*enabled*/ false);
    chat.open_permissions_popup();
    let popup = render_bottom_popup(&chat, /*width*/ 120);

    assert!(
        !popup.contains("Approve for me"),
        "expected Approve for me to stay hidden until the feature is enabled: {popup}"
    );
    assert!(!chat.try_select_permission_profile(
        &Discovery::local(&chat.config),
        ":approve-for-me",
        /*requested_approval_policy*/ None,
        /*requested_reviewer*/ None,
    ));
    let cell = assert_matches!(rx.try_recv(), Ok(AppEvent::InsertHistoryCell(cell)) => cell);
    insta::assert_snapshot!(lines_to_single_string(&cell.display_lines(/*width*/ 120)), @"■ Approve for me is unavailable. Run `/permissions` to see available profiles.");
}

#[tokio::test]
async fn permissions_selection_hides_auto_review_when_feature_disabled_even_if_auto_review_is_active()
 {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    #[cfg(target_os = "windows")]
    {
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    }
    chat.set_feature_enabled(Feature::GuardianApproval, /*enabled*/ false);
    chat.config.approvals_reviewer = ApprovalsReviewer::AutoReview;
    chat.config
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest.to_core())
        .expect("set approval policy");
    chat.config
        .permissions
        .set_permission_profile(PermissionProfile::workspace_write())
        .expect("set permission profile");

    chat.open_permissions_popup();
    let popup = render_bottom_popup(&chat, /*width*/ 120);

    assert!(
        !popup.contains("Approve for me"),
        "expected Approve for me to stay hidden when the feature is disabled: {popup}"
    );
}

#[tokio::test]
async fn permissions_selection_marks_auto_review_current_after_session_configured() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    #[cfg(target_os = "windows")]
    {
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    }
    let _ = chat
        .config
        .features
        .set_enabled(Feature::GuardianApproval, /*enabled*/ true);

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
        model: "gpt-test".to_string(),
        model_provider_id: "test-provider".to_string(),
        service_tier: None,
        approval_policy: AskForApproval::OnRequest,
        approvals_reviewer: ApprovalsReviewer::AutoReview,
        permission_profile: PermissionProfile::workspace_write(),
        active_permission_profile: None,
        cwd: test_project_path().abs().into(),
        runtime_workspace_roots: Vec::new(),
        instruction_source_paths: Vec::new(),
        reasoning_effort: None,
        collaboration_mode: None,
        message_history: None,
        network_proxy: None,
        rollout_path: Some(PathBuf::new()),
    });

    chat.open_permissions_popup();
    chat.on_permission_profiles_loaded(
        chat.permission_popup_request_id.unwrap(),
        Ok(Discovery::local(&chat.config)),
    );
    let popup = render_bottom_popup(&chat, /*width*/ 120);

    assert_chatwidget_snapshot!("permissions_unnamed_server_profile", popup);
    assert!(
        popup.contains("Approve for me (current)"),
        "expected Approve for me to be current after SessionConfigured sync: {popup}"
    );
}

#[tokio::test]
async fn permissions_selection_marks_auto_review_current_with_custom_workspace_write_details() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    #[cfg(target_os = "windows")]
    {
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    }
    let _ = chat
        .config
        .features
        .set_enabled(Feature::GuardianApproval, /*enabled*/ true);

    let extra_root = test_path_buf("/tmp/guardian-approvals-extra").abs();
    let cwd = test_project_path().abs();
    let permission_profile = app_server_workspace_write_profile(extra_root);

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
        model: "gpt-test".to_string(),
        model_provider_id: "test-provider".to_string(),
        service_tier: None,
        approval_policy: AskForApproval::OnRequest,
        approvals_reviewer: ApprovalsReviewer::AutoReview,
        permission_profile,
        active_permission_profile: None,
        cwd: cwd.into(),
        runtime_workspace_roots: Vec::new(),
        instruction_source_paths: Vec::new(),
        reasoning_effort: None,
        collaboration_mode: None,
        message_history: None,
        network_proxy: None,
        rollout_path: Some(PathBuf::new()),
    });

    chat.open_permissions_popup();
    chat.on_permission_profiles_loaded(
        chat.permission_popup_request_id.unwrap(),
        Ok(Discovery::local(&chat.config)),
    );
    let popup = render_bottom_popup(&chat, /*width*/ 120);

    assert!(
        popup.contains("Approve for me (current)"),
        "expected Approve for me to be current even with custom workspace-write details: {popup}"
    );
}

#[tokio::test]
async fn permissions_selection_can_disable_auto_review() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    #[cfg(target_os = "windows")]
    {
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    }
    chat.set_feature_enabled(Feature::GuardianApproval, /*enabled*/ true);
    chat.config
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest.to_core())
        .expect("set approval policy");
    chat.config
        .permissions
        .set_permission_profile(PermissionProfile::workspace_write())
        .expect("set permission profile");
    chat.set_approvals_reviewer(ApprovalsReviewer::AutoReview);

    chat.open_permissions_popup();
    chat.handle_key_event(KeyEvent::from(KeyCode::Up));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        events.iter().any(|event| matches!(
            event,
            AppEvent::UpdateApprovalsReviewer(ApprovalsReviewer::User)
        )),
        "expected selecting Ask for approval from Approve for me to switch back to manual approval review: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AppEvent::UpdateFeatureFlags { .. })),
        "expected permissions selection to leave feature flags unchanged: {events:?}"
    );
}

#[tokio::test]
async fn permissions_selection_sends_approvals_reviewer_in_override_turn_context() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    #[cfg(target_os = "windows")]
    {
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    }
    chat.set_feature_enabled(Feature::GuardianApproval, /*enabled*/ true);
    chat.config
        .permissions
        .approval_policy
        .set(AskForApproval::OnRequest.to_core())
        .expect("set approval policy");
    chat.config
        .permissions
        .set_permission_profile(PermissionProfile::workspace_write())
        .expect("set permission profile");
    chat.set_approvals_reviewer(ApprovalsReviewer::User);

    chat.open_permissions_popup();
    let popup = render_bottom_popup(&chat, /*width*/ 120);
    assert!(
        popup
            .lines()
            .any(|line| line.contains("(current)") && line.contains('›')),
        "expected permissions popup to open with the current preset selected: {popup}"
    );

    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    let popup = render_bottom_popup(&chat, /*width*/ 120);
    assert!(
        popup
            .lines()
            .any(|line| line.contains("Approve for me") && line.contains('›')),
        "expected one Down from Ask for approval to select Approve for me: {popup}"
    );
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let op = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::CodexOp(op @ Op::OverrideTurnContext { .. }) => Some(op),
            _ => None,
        })
        .expect("expected OverrideTurnContext op");

    assert_eq!(
        op,
        Op::OverrideTurnContext {
            cwd: None,
            approval_policy: Some(AskForApproval::OnRequest),
            approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
            permission_profile: Some(PermissionProfile::workspace_write()),
            active_permission_profile: Some(ActivePermissionProfile::new(
                BUILT_IN_PERMISSION_PROFILE_WORKSPACE,
            )),
            model: None,
            effort: None,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
        }
    );

    let active_permission_profile_update = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::UpdateActivePermissionProfile(active_permission_profile) => {
                Some(active_permission_profile)
            }
            _ => None,
        })
        .expect("expected UpdateActivePermissionProfile event");

    assert_eq!(
        active_permission_profile_update,
        ActivePermissionProfile::new(BUILT_IN_PERMISSION_PROFILE_WORKSPACE)
    );
}

#[tokio::test]
async fn permissions_full_access_history_cell_emitted_only_after_confirmation() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    #[cfg(target_os = "windows")]
    {
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    }
    chat.set_feature_enabled(Feature::GuardianApproval, /*enabled*/ false);
    chat.open_permissions_popup();
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    #[cfg(target_os = "windows")]
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let mut open_confirmation_event = None;
    let mut cells_before_confirmation = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            AppEvent::InsertHistoryCell(cell) => {
                cells_before_confirmation.push(cell.display_lines(/*width*/ 80));
            }
            AppEvent::OpenFullAccessConfirmation {
                preset,
                return_to_permissions,
                profile_selection,
            } => {
                open_confirmation_event = Some((preset, return_to_permissions, profile_selection));
            }
            _ => {}
        }
    }
    if cfg!(not(target_os = "windows")) {
        assert!(
            cells_before_confirmation.is_empty(),
            "did not expect history cell before confirming full access"
        );
    }
    let (preset, return_to_permissions, profile_selection) =
        open_confirmation_event.expect("expected full access confirmation event");
    chat.open_full_access_confirmation(preset, return_to_permissions, profile_selection);

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        popup.contains("Enable full access?"),
        "expected full access confirmation popup, got: {popup}"
    );

    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    let cells_after_confirmation = drain_insert_history(&mut rx);
    let total_history_cells = cells_before_confirmation.len() + cells_after_confirmation.len();
    assert_eq!(
        total_history_cells, 1,
        "expected one full access history cell total"
    );
    let rendered = if !cells_before_confirmation.is_empty() {
        lines_to_single_string(&cells_before_confirmation[0])
    } else {
        lines_to_single_string(&cells_after_confirmation[0])
    };
    assert!(
        rendered.contains("Permissions updated to Full Access"),
        "expected full access update history message, got: {rendered}"
    );
}

#[tokio::test]
async fn windows_sandbox_unelevated_policy_hides_admin_setup() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.windows_sandbox_config.requirements =
        Some(Some(vec![WindowsSandboxSetupMode::Unelevated]));
    chat.open_windows_sandbox_enable_prompt(
        builtin_approval_presets()
            .into_iter()
            .find(|preset| preset.id == "auto")
            .expect("auto preset"),
        /*profile_selection*/ None,
    );
    assert_chatwidget_snapshot!(
        "windows_sandbox_unelevated_policy",
        render_bottom_popup(&chat, /*width*/ 100)
    );
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::BeginWindowsSandboxLegacySetup { .. })
    ));
}
