//! Verify that remote lifecycle requests use workspace roots owned by the server.

use super::*;
use crate::legacy_core::config::ConfigBuilder;
use crate::legacy_core::config::ConfigOverrides;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::ServerNotification;
use core_test_support::responses;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn thread_start_preserves_foreign_workspace_and_writable_roots() -> Result<()> {
    use codex_protocol::permissions::FileSystemAccessMode;
    use codex_protocol::permissions::FileSystemSandboxEntry;
    let temp = tempfile::tempdir()?;
    let config = ConfigBuilder::default()
        .codex_home(temp.path().to_path_buf())
        .build()
        .await?;
    let (cwd, workspace, writable) = if cfg!(windows) {
        ("/repo", "/workspaces/shared", "/output")
    } else {
        (r"D:\repo", r"D:\workspaces\shared", r"E:\output")
    };
    let id = ThreadId::new();
    let response = serde_json::from_value(serde_json::json!({
        "thread": {
            "id": id, "sessionId": id, "preview": "", "ephemeral": false,
            "modelProvider": "openai", "createdAt": 0, "updatedAt": 0,
            "status": { "type": "idle" }, "cwd": cwd, "cliVersion": "test",
            "source": "cli", "turns": []
        },
        "cwd": cwd, "model": "model", "modelProvider": "openai",
        "approvalPolicy": "on-request", "approvalsReviewer": "user",
        "runtimeWorkspaceRoots": [workspace],
        "sandbox": { "type": "workspaceWrite", "writableRoots": [writable] }
    }))?;
    let path_uri = |text: &str| PathUri::try_from(LegacyAppPathString::from_string(text));
    let (started, _) = started_thread_from_start_response(
        response,
        &crate::test_support::client_settings(&config),
        &config,
        ThreadParamsMode::Remote,
        path_uri(cwd)?,
    )
    .await?;
    assert_eq!(started.session.cwd, path_uri(cwd)?);
    assert_eq!(
        started.session.runtime_workspace_roots,
        vec![path_uri(workspace)?]
    );
    let (mut chat, _sender, _events, _commands) =
        crate::chatwidget::tests::helpers::make_chatwidget_manual_with_sender().await;
    chat.handle_thread_session(started.session);
    let policy = chat.config_ref().permissions.file_system_sandbox_policy();
    for root in [workspace, writable] {
        assert!(policy.entries.contains(&FileSystemSandboxEntry::new(
            path_uri(root)?.into(),
            FileSystemAccessMode::Write,
        )));
    }
    Ok(())
}

#[test]
fn remote_workspace_roots_survive_start_turn_resume_and_fork() -> Result<()> {
    const TEST_STACK_SIZE_BYTES: usize = 16 * 1024 * 1024;

    std::thread::Builder::new()
        .name("remote-workspace-roots".to_string())
        .stack_size(TEST_STACK_SIZE_BYTES)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(async {
                let model_server = responses::start_mock_server().await;
                let response = responses::mount_sse_once(
                    &model_server,
                    responses::sse(vec![
                        responses::ev_response_created("response"),
                        responses::ev_completed("response"),
                    ]),
                )
                .await;
                let server_home = tempfile::tempdir()?;
                let client_home = tempfile::tempdir()?;
                let workspace = tempfile::tempdir()?;
                let remote_cwd =
                    AbsolutePathBuf::from_absolute_path(workspace.path().canonicalize()?)?;
                let extra_root = remote_cwd.join("shared");
                std::fs::create_dir(extra_root.as_path())?;
                let base_url = model_server.uri();
                let extra_root_toml = serde_json::to_string(&extra_root)?;
                std::fs::write(
                    server_home.path().join("config.toml"),
                    format!(
                        r#"
model = "gpt-5.2"
model_provider = "workspace-test"
sandbox_mode = "workspace-write"
[sandbox_workspace_write]
writable_roots = [{extra_root_toml}]
[model_providers.workspace-test]
name = "OpenAI"
base_url = "{base_url}/v1"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
"#
                    ),
                )?;
                let server_config = ConfigBuilder::default()
                    .codex_home(server_home.path().to_path_buf())
                    .harness_overrides(ConfigOverrides {
                        cwd: Some(remote_cwd.to_path_buf()),
                        ..Default::default()
                    })
                    .build()
                    .await?;
                let requirements = client_home.path().join("requirements.toml");
                std::fs::write(&requirements, r#"auto_review.ignore_rules = ["gpt-5.2"]"#)?;
                let client_config = ConfigBuilder::default()
                    .loader_overrides(codex_config::LoaderOverrides {
                        system_requirements_path: Some(requirements),
                        ..codex_config::LoaderOverrides::without_managed_config_for_tests()
                    })
                    .codex_home(client_home.path().to_path_buf())
                    .harness_overrides(ConfigOverrides {
                        cwd: Some(client_home.path().to_path_buf()),
                        ..Default::default()
                    })
                    .build()
                    .await?;
                let local_settings = crate::test_support::client_settings(&client_config);
                let expected_roots = vec![remote_cwd.clone(), extra_root.clone()];
                let expected_uris: Vec<PathUri> =
                    expected_roots.iter().map(PathUri::from_abs_path).collect();
                let mut app_server =
                    crate::start_embedded_app_server_for_picker(&server_config).await?;
                // Exercise remote request semantics with a real server and separate client config.
                app_server.thread_params_mode = ThreadParamsMode::Remote;
                app_server.remote_cwd_override = Some(remote_cwd.to_path_buf());
                let started = app_server.start_thread(&client_config).await?;
                let thread_id = started.session.thread_id;
                assert_eq!(started.session.cwd, remote_cwd.clone().into());
                assert_eq!(started.session.runtime_workspace_roots, expected_uris);

                let (mut chat, _sender, _events, _commands) =
                    crate::chatwidget::tests::helpers::make_chatwidget_manual_with_sender().await;
                chat.handle_thread_session(started.session);
                let config = chat.config_ref();
                assert_eq!(config.workspace_roots, expected_roots);
                app_server
                    .turn_start(
                        thread_id,
                        "user",
                        "user-message".to_string(),
                        vec![UserInput::Text {
                            text: "hello".to_string(),
                            text_elements: Vec::new(),
                        }],
                        config.cwd.to_path_buf(),
                        /*approval_policy*/ None,
                        /*approvals_reviewer*/ None,
                        TurnPermissionsOverride::Preserve,
                        "gpt-5.2".to_string(),
                        /*effort*/ None,
                        /*summary*/ None,
                        /*service_tier*/ None,
                        /*collaboration_mode*/ None,
                        /*output_schema*/ None,
                        /*cyber_access_program*/ None,
                        /*cloud_selection*/ None,
                    )
                    .await?;
                tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 30), async {
                    while let Some(event) = app_server.next_event().await {
                        if let AppServerEvent::ServerNotification(notification) = event.event
                            && let ServerNotification::TurnCompleted(completed) = *notification
                        {
                            assert_eq!(
                                completed.turn.status,
                                codex_app_server_protocol::TurnStatus::Completed
                            );
                            return;
                        }
                    }
                    panic!("app-server disconnected before completing the turn");
                })
                .await?;
                response.single_request();

                let resumed = app_server
                    .resume_thread(
                        &local_settings,
                        client_config.clone(),
                        thread_id,
                        ResumeModelSettings::RestoreFromThread,
                    )
                    .await?;
                assert_eq!(resumed.session.runtime_workspace_roots, expected_uris);
                let forked = app_server
                    .fork_thread(&local_settings, client_config.clone(), thread_id)
                    .await?;
                assert_eq!(forked.session.runtime_workspace_roots, expected_uris);

                let error = app_server.fork_thread_with_permission_mode(
                    &local_settings, client_config.clone(), thread_id, ForkPermissionMode::Launch(Default::default())
                ).await.expect_err("server honors prefix rules for the protected model");
                assert!(error.to_string().contains("did not confirm"));

                // Existing tasks may retain roots that are no longer in the server defaults.
                let config_path = server_home.path().join("config.toml");
                let updated_config = std::fs::read_to_string(&config_path)?.replace(
                    &format!("writable_roots = [{extra_root_toml}]"),
                    "writable_roots = []",
                );
                std::fs::write(config_path, updated_config)?;
                let mut session_config = chat.config_ref().clone();
                // Navigation has left a launch directory that belongs to a different thread.
                app_server.remote_cwd_override = Some(client_home.path().to_path_buf());
                let error = app_server
                    .fork_thread_with_permission_mode(
                        &local_settings,
                        client_config.clone(),
                        thread_id,
                        ForkPermissionMode::Launch(Default::default()),
                    )
                    .await
                    .expect_err("CLI fork cannot verify a different destination");
                insta::assert_snapshot!(
                    error.to_string(),
                    @"Cannot verify saved permissions when forking into another directory."
                );
                // A foreign session has no host-local workspace roots.
                session_config.workspace_roots.clear();
                let forked = app_server
                    .fork_thread_at(
                        &local_settings,
                        session_config.clone(),
                        chat.fork_parent_permissions().as_ref(),
                        thread_id,
                        /*last_turn_id*/ None,
                        /*before_turn_id*/ None,
                        ForkGoalContinuation::StartIfIdle,
                        /*selected_profile*/ None,
                    )
                    .await?;
                assert_eq!(forked.session.runtime_workspace_roots, expected_uris);
                assert_eq!(forked.session.cwd, PathUri::from_abs_path(&remote_cwd));
                let side = app_server
                    .fork_side_thread(
                        &local_settings,
                        session_config,
                        chat.fork_parent_permissions().as_ref(),
                        thread_id,
                        /*selected_profile*/ None,
                        crate::app_server_session::SideChatStorage::Temporary,
                    )
                    .await?;
                assert_eq!(side.session.runtime_workspace_roots, expected_uris);
                assert_eq!(side.session.cwd, PathUri::from_abs_path(&remote_cwd));

                app_server.remote_cwd_override = None;
                let started = app_server.start_thread(&client_config).await?;
                let default_cwd = AbsolutePathBuf::current_dir()?;
                assert_eq!(started.session.cwd, default_cwd.clone().into());
                assert_eq!(
                    started.session.runtime_workspace_roots,
                    vec![default_cwd.into()]
                );
                // A local New with an explicit server profile carries only --add-dir.
                app_server.thread_params_mode = ThreadParamsMode::Embedded;
                let mut choices = StartupLaunchChoices::default();
                let added = client_config.cwd.join(if cfg!(unix) { "shared\tfiles" } else { "shared files" });
                std::fs::create_dir(added.as_path())?;
                choices.additional_dirs = vec![added.to_path_buf()];
                let (selected, _) = app_server.start_thread_with_environment(
                    crate::session_start::SessionStartConfig {
                        local_settings: &local_settings,
                        config: &server_config,
                    },
                    crate::app_server_session::ThreadStartChoices::Launch(&choices),
                    /*session_start_source*/ None,
                    /*remote_cwd_override*/ None,
                    Some(&PermissionProfileSelection {
                        profile_id: ":read-only".into(),
                        approval_policy: None,
                        approvals_reviewer: None,
                        display_label: "Read Only".into(),
                    }),
                    CloudThreadStart::Project(None),
                ).await?;
                assert_eq!(selected.session.permission_profile, PermissionProfile::read_only());
                assert_eq!(selected.session.runtime_workspace_roots,
                    vec![server_config.cwd.clone().into(), added.into()]);
                let missing = confirm_added_directories(&selected.session, &[extra_root.to_path_buf()])
                    .unwrap_err().to_string().replace(&extra_root.display().to_string(), "<DIR>");
                insta::assert_snapshot!(missing, @"The app server did not confirm --add-dir <DIR>.");
                app_server.shutdown().await?;
                Ok(())
            })
        })?
        .join()
        .expect("remote workspace roots test thread")
}

#[tokio::test]
async fn embedded_lifecycle_requests_preserve_constrained_profile_and_workspace_roots() -> Result<()>
{
    let home = tempfile::tempdir()?;
    let requirements = home.path().join("requirements.toml");
    std::fs::write(
        &requirements,
        r#"allowed_sandbox_modes = ["read-only", "workspace-write"]"#,
    )?;
    std::fs::write(
        home.path().join("config.toml"),
        r#"
default_permissions = "dev"
approval_policy = "on-request"
[permissions.dev.filesystem]
":root" = "write"
":workspace_roots" = "deny"
"#,
    )?;
    let overrides = ConfigOverrides {
        default_permissions: Some("dev".into()),
        additional_writable_roots: vec![home.path().to_path_buf()],
        ..Default::default()
    };
    let config = ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .loader_overrides(codex_config::LoaderOverrides {
            system_requirements_path: Some(requirements),
            ..codex_config::LoaderOverrides::without_managed_config_for_tests()
        })
        .harness_overrides(overrides.clone())
        .build()
        .await?;
    let expected = Some(LegacyAppPathString::from_abs_paths(&config.workspace_roots));
    assert_eq!(config.permissions.active_permission_profile(), None);
    let thread_id = ThreadId::new();
    let start = thread_start_params_from_config(
        crate::app_server_session::LaunchOverrides::for_session(
            &config,
            ThreadParamsMode::Embedded,
        ),
        &config,
        ThreadParamsMode::Embedded,
        /*remote_cwd_override*/ None,
        /*session_start_source*/ None,
    );
    let resume = thread_resume_params_from_config(
        crate::app_server_session::LaunchOverrides::for_session(
            &config,
            ThreadParamsMode::Embedded,
        ),
        config.clone(),
        thread_id,
        ThreadParamsMode::Embedded,
        /*remote_cwd_override*/ None,
        ResumeModelSettings::RestoreFromThread,
        crate::resume_permissions::ResumePermissions::from_overrides(&config, &overrides),
    );
    let fork = thread_fork_params_from_config(
        crate::app_server_session::LaunchOverrides::for_session(
            &config,
            ThreadParamsMode::Embedded,
        ),
        config,
        thread_id,
        ThreadParamsMode::Embedded,
        /*remote_cwd_override*/ None,
    );
    for (sandbox, permissions) in [
        (start.sandbox, start.permissions),
        (resume.sandbox, resume.permissions),
        (fork.sandbox, fork.permissions),
    ] {
        assert_eq!((sandbox, permissions.as_deref()), (None, Some("dev")));
    }
    assert_eq!(
        [
            start.runtime_workspace_roots,
            resume.runtime_workspace_roots,
            fork.runtime_workspace_roots
        ],
        [expected.clone(), None, expected]
    );
    Ok(())
}
