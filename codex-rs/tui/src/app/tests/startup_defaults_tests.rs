//! Startup boundary coverage for server defaults and connection ownership.

use super::*;
use crate::app::backend_sessions::InitialBackendSessions;
use crate::app::startup::prepare_fresh_startup_config;
use crate::app::startup::startup_config_cwd;
use crate::app::startup::startup_model;
use crate::app::startup::statusline_enabled;
use crate::app::startup_bootstrap::bootstrap_server_owned_start;
use pretty_assertions::assert_eq;

fn remote_target() -> AppServerTarget {
    AppServerTarget::Remote {
        endpoint: crate::RemoteAppServerEndpoint::WebSocket {
            websocket_url: "ws://127.0.0.1:1".into(),
            auth_token: None,
        },
    }
}

pub(super) async fn run_startup_for_test(
    tui: &mut crate::tui::Tui,
    initial_backends: InitialBackendSessions,
    config: Config,
    initial_prompt: Option<String>,
    bootstrap: Option<AppServerBootstrap>,
    selection: SessionSelection,
    app_server_target: AppServerTarget,
) -> Result<AppExitInfo> {
    let local_settings = crate::test_support::client_settings(&config);
    let mut daemon_update_task = None;
    crate::boxed_future!(App::run(
        tui,
        initial_backends,
        config.clone(),
        local_settings,
        Default::default(),
        config.otel.log_user_prompt,
        config.cwd.to_path_buf(),
        backend_selection::BackendPreferenceContext::new(
            &config,
            crate::backend_preference_local_cwd(
                config.cwd.as_path(),
                &app_server_target,
                &EnvironmentManager::default_for_tests(),
            ),
        ),
        Vec::new(),
        ConfigOverrides::default(),
        LoaderOverrides::default(),
        CloudConfigBundleLoader::default(),
        initial_prompt,
        Vec::new(),
        selection,
        /*initial_permission_config*/ None,
        codex_feedback::CodexFeedback::new(),
        config.log_dir.clone(),
        /*is_first_run*/ false,
        /*should_prompt_windows_sandbox_nux_at_startup*/ false,
        app_server_target,
        Arc::new(EnvironmentManager::default_for_tests()),
        Duration::ZERO,
        bootstrap,
        /*startup_hooks_browser*/ None,
        /*daemon_startup_warning*/ None,
        /*managed_daemon*/ false,
        &mut daemon_update_task,
        crate::startup_draft::tests::quiet_startup_test_pump(),
        /*managed_worktree*/ None,
        /*daemon_cli_executable*/ None,
    ))
    .await
}

#[tokio::test]
async fn cloud_login_completed_behind_a_modal_is_rechecked() {
    use crate::app::backend_sessions::confirm_cloud_login;
    use crate::reactive::Task;
    let (done, wait) = tokio::sync::oneshot::channel();
    let mut pending = Some(Task::spawn(async move { done.send(()).is_ok() }));
    wait.await.unwrap();
    assert!(!confirm_cloud_login(&mut pending, || Task::spawn(async { false })).await);
}

#[tokio::test]
async fn agents_overview_startup_restores_saved_grouping_and_lists_late_cloud_threads() -> Result<()>
{
    let home = tempdir()?;
    std::fs::write(
        home.path().join("config.toml"),
        "[tui]\nagents_overview_grouping = \"status\"\nanimations = false\n",
    )?;
    let mut config = ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .build()
        .await?;
    let (mut server, _requests, proxy) = start_recording_remote_app_server(&config).await?;
    let bootstrap = server.bootstrap(&config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.pause_events();
    let endpoint = crate::resolve_remote_addr("ws://127.0.0.1:4500")?;
    // The saved client preference should win over the resolved core field.
    config.tui_agents_overview_grouping = codex_config::types::AgentsOverviewGrouping::Project;
    let (discover, pending) = tokio::sync::oneshot::channel();
    let mut backends = InitialBackendSessions::singleton(server);
    let mut pending = Some(pending);
    backends.discover_cloud = Some(Box::new(move || {
        let pending = pending.take().unwrap();
        Box::pin(async move { pending.await.ok() })
    }));
    backends.check_cloud_login = |_| crate::reactive::Task::spawn(async { true });
    let cloud_config = config.clone();
    let run = run_startup_for_test(
        &mut tui,
        backends,
        config,
        /*initial_prompt*/ None,
        Some(bootstrap),
        SessionSelection::AgentsOverview,
        AppServerTarget::LocalDaemon {
            allow_embedded_fallback: true,
            endpoint,
        },
    );
    // Thread discovery can start while the provisional loading frame is still visible.
    let (tx, mut frames) = tokio::sync::mpsc::unbounded_channel();
    let mut run = Box::pin(crate::custom_terminal::test_support::RENDERED_FRAMES.scope(tx, run));
    let grouping_header = tokio::time::timeout(Duration::from_secs(/*secs*/ 15), async {
        loop {
            tokio::select! {
                result = &mut run => {
                    result?;
                    return Err(color_eyre::eyre::eyre!("startup exited before rendering Command Center"));
                }
                Some(frame) = frames.recv() => {
                    let rendered = buffer_text(&frame);
                    if let Some(header) = rendered.lines().find(|line| line.contains("Group:")) {
                        return Ok(header.trim().to_owned());
                    }
                }
            }
        }
    })
    .await??;
    insta::assert_snapshot!(grouping_header, @"Agent command center  Group: Status  ⌃g");

    // Local renders before discovery finishes. Cross the old startup deadline without
    // a wall-clock sleep, then deliver Cloud while Command Center is still open.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(/*secs*/ 3)).await;
    tokio::time::resume();
    let (client, mut commands, _events) =
        codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
    assert!(
        discover
            .send(Box::new((
                codex_app_server_client::AppServerClient::Cloud(client),
                cloud_config
            )))
            .is_ok()
    );
    let command = tokio::select! {
        result = &mut run => {
            result?;
            color_eyre::eyre::bail!("startup exited before listing Cloud threads");
        }
        command = tokio::time::timeout(Duration::from_secs(/*secs*/ 15), commands.recv()) => {
            command?.expect("late Cloud request")
        }
    };
    assert!(matches!(
        command.operation,
        codex_app_server_client::CloudOperation::Request(request)
            if matches!(*request, codex_app_server_protocol::ClientRequest::ThreadList { .. })
    ));
    drop(run);
    stop_interrupted_startup_recorder(proxy).await
}

fn layered_config_read_count(requests: &RecordedRequests) -> usize {
    recorded_params(requests, "config/read")
        .iter()
        .filter(|params| params["includeLayers"] == true)
        .count()
}

#[tokio::test]
async fn cli_fork_omits_implicit_model_and_effort() -> Result<()> {
    let home = tempdir()?;
    std::fs::write(
        home.path().join("config.toml"),
        "model = \"gpt-5.5\"\nmodel_reasoning_effort = \"low\"\nservice_tier = \"flex\"\nfeatures.fast_mode = true\n",
    )?;
    let config = ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .build()
        .await?;
    let source = ThreadId::from_string(
        &app_test_support::create_fake_rollout(
            home.path(),
            "2026-01-01T00-00-00",
            "2026-01-01T00:00:00Z",
            "source prompt",
            Some(config.model_provider_id.as_str()),
            /*git_info*/ None,
        )
        .expect("create source rollout"),
    )?;
    let (mut server, requests, proxy) = start_recording_remote_app_server(&config).await?;
    let backend_id = server.backend_id();
    let mut bootstrap = server.bootstrap(&config).await?;
    let mut target_preset = bootstrap
        .available_models
        .iter()
        .find(|preset| preset.show_in_picker)
        .expect("visible migration target")
        .clone();
    target_preset.id = "server-model".into();
    target_preset.model = "server-model".into();
    bootstrap.available_models.push(target_preset);
    let client_preset = bootstrap
        .available_models
        .iter_mut()
        .find(|preset| preset.model == "gpt-5.5")
        .expect("client model in catalog");
    client_preset.upgrade = Some(codex_protocol::openai_models::ModelUpgrade {
        id: "server-model".into(),
        migration_config_key: "test-fork-migration".into(),
        model_link: None,
        upgrade_copy: None,
        migration_markdown: None,
        retirement_at: None,
    });
    assert!(
        crate::app::startup_prompts::should_show_model_migration_prompt(
            "openai",
            "gpt-5.5",
            "server-model",
            &Default::default(),
            &bootstrap.available_models,
        )
    );
    std::fs::write(
        home.path().join("config.toml"),
        "model = \"server-model\"\nmodel_reasoning_effort = \"high\"\n",
    )?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut run = Box::pin(run_startup_for_test(
        &mut tui,
        InitialBackendSessions::singleton(server),
        config,
        /*initial_prompt*/ None,
        Some(bootstrap),
        SessionSelection::Fork(crate::resume_picker::SessionTarget {
            backend_id,
            path: None,
            thread_id: source,
            cwd: None,
            history_mode: None,
        }),
        AppServerTarget::Embedded,
    ));
    tokio::time::timeout(Duration::from_secs(/*secs*/ 15), async {
        loop {
            if !recorded_params(&requests, "thread/fork").is_empty() {
                return Ok::<(), color_eyre::eyre::Report>(());
            }
            tokio::select! {
                result = &mut run => {
                    result?;
                    return Err(color_eyre::eyre::eyre!("startup exited before thread/fork"));
                }
                () = tokio::time::sleep(Duration::from_millis(/*millis*/ 20)) => {}
            }
        }
    })
    .await??;
    let fork = recorded_params(&requests, "thread/fork");
    assert_eq!(fork.len(), 1);
    assert_eq!(fork[0]["model"], serde_json::Value::Null);
    assert!(fork[0]["config"].get("model_reasoning_effort").is_none());
    assert!(fork[0].get("serviceTier").is_none());
    assert_eq!(layered_config_read_count(&requests), 0);
    drop(run);
    proxy.abort();
    Ok(())
}

// These tests drop startup with thread/start still in flight. Its recorder
// can still be waiting for a reply after the request assertions have passed.
async fn stop_interrupted_startup_recorder(
    proxy: tokio::task::JoinHandle<Result<()>>,
) -> Result<()> {
    proxy.abort();
    match tokio::time::timeout(Duration::from_secs(15), proxy).await? {
        Err(error) if error.is_cancelled() => Ok(()),
        result => result?,
    }
}

async fn run_until_thread_start(
    server: AppServerSession,
    config: Config,
    bootstrap: AppServerBootstrap,
    requests: &RecordedRequests,
) -> Result<()> {
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.pause_events();
    let run = run_startup_for_test(
        &mut tui,
        InitialBackendSessions::singleton(server),
        config,
        /*initial_prompt*/ None,
        Some(bootstrap),
        SessionSelection::StartFresh,
        AppServerTarget::Embedded,
    );
    run_until_startup_request(run, requests, "thread/start").await
}

async fn run_until_startup_request(
    run: impl std::future::Future<Output = Result<AppExitInfo>>,
    requests: &RecordedRequests,
    method: &str,
) -> Result<()> {
    tokio::pin!(run);
    tokio::time::timeout(Duration::from_secs(/*secs*/ 15), async {
        loop {
            if !recorded_params(requests, method).is_empty() {
                return Ok::<(), color_eyre::eyre::Report>(());
            }
            tokio::select! {
                result = &mut run => {
                    result?;
                    return Err(color_eyre::eyre::eyre!("startup exited before {method}"));
                }
                () = tokio::time::sleep(Duration::from_millis(/*millis*/ 20)) => {}
            }
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn fresh_startup_uses_server_defaults_with_explicit_and_managed_precedence() -> Result<()> {
    for (choice, managed, expected_model, expected_effort, expected_provider) in [
        ("saved", false, None, None, None),
        ("tier_reset", false, None, None, None),
        ("disabled_fast", false, None, None, None),
        ("embedded_saved", false, None, None, None),
        ("embedded_picker", false, None, None, None),
        ("named", false, None, None, None),
        ("selector_precedence", false, None, None, None),
        ("sandbox", false, None, None, None),
        ("typed_reviewer", false, None, None, None),
        ("kv_reviewer", false, None, None, None),
        ("cli_model", true, Some("cli-model"), None, None),
        ("kv_model", false, Some("kv-model"), None, None),
        (
            "migration",
            false,
            Some("upgraded-model"),
            Some("high"),
            None,
        ),
        ("cli_effort", true, None, Some("low"), None),
        ("cli_provider", false, None, None, Some("openai")),
        (
            "oss_daemon",
            false,
            Some("local-model"),
            None,
            Some("ollama"),
        ),
        ("kv_provider", false, None, None, Some("openai")),
        ("profile_workspace", false, None, None, None),
        ("profile_model", false, Some("profile-model"), None, None),
        ("profile_effort", false, None, Some("low"), None),
        ("managed", true, Some("managed-model"), Some("medium"), None),
    ]
    .into_iter()
    .chain(
        [
            "managed_embedded",
            "managed_daemon",
            "managed_remote",
            "managed_preset",
        ]
        .map(|choice| {
            (
                choice,
                true,
                Some("managed-model"),
                Some("medium"),
                Some("openai"),
            )
        }),
    ) {
        let client_home = tempdir()?;
        let server_home = tempdir()?;
        std::fs::write(
            client_home.path().join("config.toml"),
            r#"
model = "client-model"
model_reasoning_effort = "low"
model_provider = "client-provider"
approval_policy = "never"
approvals_reviewer = "auto_review"
[model_providers.client-provider]
name = "Client provider"
base_url = "http://127.0.0.1:9/v1"
wire_api = "responses"
requires_openai_auth = false
"#,
        )?;
        std::fs::write(
            server_home.path().join("config.toml"),
            match choice {
                "managed" => "",
                "named" => {
                    "model = 'server-model'\ndefault_permissions = ':workspace'\n[permissions.server-only]\nextends = ':read-only'\n"
                }
                "kv_reviewer" => {
                    "model = \"server-model\"\napproval_policy = { granular = { sandbox_approval = false, rules = false, request_permissions = true, mcp_elicitations = false } }\n"
                }
                _ => {
                    "model = \"server-model\"\nmodel_reasoning_effort = \"high\"\napproval_policy = \"on-request\"\napprovals_reviewer = \"user\"\n"
                }
            },
        )?;
        if managed {
            let reviewer_requirement = if choice == "managed_preset" {
                "allowed_approvals_reviewers = ['user']\n"
            } else {
                ""
            };
            std::fs::write(
                server_home.path().join("requirements.toml"),
                format!(
                    "{reviewer_requirement}[models.new_thread]\nmodel = \"managed-model\"\nmodel_reasoning_effort = \"medium\"\n"
                ),
            )?;
        }
        let mut harness_overrides = ConfigOverrides::default();
        let mut cli_kv_overrides = Vec::new();
        let mut loader_overrides = LoaderOverrides::without_managed_config_for_tests();
        match choice {
            "embedded_saved" => harness_overrides
                .additional_writable_roots
                .push(client_home.path().canonicalize()?.abs().into_path_buf()),
            "selector_precedence" => {
                std::fs::write(
                    server_home.path().join("managed.toml"),
                    "default_permissions = ':read-only'\napproval_policy = 'on-request'\napprovals_reviewer = 'user'",
                )?;
            }
            "sandbox" => {
                harness_overrides.sandbox_mode =
                    Some(codex_protocol::config_types::SandboxMode::ReadOnly)
            }
            "tier_reset" => harness_overrides.service_tier = Some(None),
            "disabled_fast" => cli_kv_overrides.extend([
                ("service_tier".into(), "fast".into()),
                ("features.fast_mode".into(), false.into()),
                ("notice.fast_default_opt_out".into(), true.into()),
            ]),
            "cli_model" => harness_overrides.model = Some("cli-model".to_string()),
            "kv_model" => cli_kv_overrides.extend([
                ("model".into(), "earlier-model".into()),
                ("model".into(), "kv-model".into()),
                ("approval_policy".into(), "never".into()),
            ]),
            "migration" => harness_overrides.model = Some("old-model".into()),
            "oss_daemon" => {
                harness_overrides.model = Some("local-model".into());
                harness_overrides.model_provider = Some("ollama".into());
                cli_kv_overrides.push(("model_provider".into(), "ollama".into()));
            }
            "cli_provider" => harness_overrides.model_provider = Some("openai".into()),
            "kv_provider" | "managed_embedded" | "managed_daemon" | "managed_remote"
            | "managed_preset" => cli_kv_overrides.push(("model_provider".into(), "openai".into())),
            "cli_effort" => cli_kv_overrides.push((
                "model_reasoning_effort".to_string(),
                TomlValue::String("low".to_string()),
            )),
            "typed_reviewer" => {
                harness_overrides.approval_policy = Some(AskForApproval::OnRequest.to_core());
                harness_overrides.approvals_reviewer = Some(ApprovalsReviewer::User);
                cli_kv_overrides.push(("approval_policy".into(), "never".into()));
                cli_kv_overrides.push(("approvals_reviewer".into(), "auto_review".into()));
            }
            "kv_reviewer" => {
                cli_kv_overrides.extend([
                    ("approvals_reviewer".into(), "user".into()),
                    ("approvals_reviewer".into(), "auto_review".into()),
                ]);
                cli_kv_overrides.extend(
                    ["sandbox_approval", "rules", "mcp_elicitations"]
                        .map(|key| (format!("approval_policy.granular.{key}"), true.into())),
                );
            }
            "profile_model" | "profile_effort" | "profile_workspace" => {
                let path = client_home.path().join("work.config.toml");
                let profile = match choice {
                    "profile_model" => "model = \"profile-model\"\n",
                    "profile_effort" => {
                        "model_reasoning_effort = \"low\"\nsandbox_mode = 'read-only'\n"
                    }
                    _ => {
                        std::fs::write(
                            client_home.path().join("config.toml"),
                            "model = 'client-model'\n",
                        )?;
                        "default_permissions = ':workspace'\n"
                    }
                };
                std::fs::write(&path, profile)?;
                loader_overrides.user_config_path = Some(path.abs());
                loader_overrides.user_config_profile = Some("work".parse()?);
            }
            _ => {}
        }
        let (target, server_home) = match choice {
            "embedded_picker" => (AppServerTarget::Embedded, &client_home),
            "embedded_saved" | "managed_embedded" => (AppServerTarget::Embedded, &server_home),
            "managed_daemon" | "managed_preset" | "oss_daemon" => (
                AppServerTarget::LocalDaemon {
                    endpoint: crate::resolve_remote_addr("ws://127.0.0.1:4500")?,
                    allow_embedded_fallback: true,
                },
                &server_home,
            ),
            _ => (remote_target(), &server_home),
        };
        let server_owned = crate::app::startup_bootstrap::uses_server_owned_fresh_bootstrap(
            &SessionSelection::StartFresh,
            &loader_overrides,
        );
        let mut config = ConfigBuilder::default()
            .codex_home(client_home.path().to_path_buf())
            .loader_overrides(loader_overrides.clone())
            .cli_overrides(cli_kv_overrides.clone())
            .harness_overrides(harness_overrides.clone())
            .build()
            .await?;
        // These inputs are deliberately absent from the client config.
        if choice == "named" {
            harness_overrides.default_permissions = Some("server-only".into());
        } else if choice == "selector_precedence" {
            cli_kv_overrides.extend([
                ("default_permissions".into(), ":danger-full-access".into()),
                ("approval_policy".into(), "never".into()),
                ("approvals_reviewer".into(), "auto_review".into()),
            ]);
        }
        let mut launch_choices = crate::app_server_session::StartupLaunchChoices::from_launch(
            &cli_kv_overrides,
            &harness_overrides,
            &loader_overrides,
            &config.config_layer_stack,
        );
        let mut server_config = config.clone();
        server_config.codex_home = server_home.path().to_path_buf().abs();
        server_config.sqlite = SqliteConfig::new_for_testing(server_home.path().abs());
        server_config.model_catalog = Some(Default::default());
        let (mut server, requests, proxy) = start_recording_app_server_with_history(
            &server_config,
            HistoryCapabilities::Current,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
            target.thread_params_mode(),
            LoaderOverrides {
                user_config_path: Some(server_home.path().join("config.toml").abs()),
                managed_config_path: (choice == "selector_precedence")
                    .then(|| server_home.path().join("managed.toml")),
                system_requirements_path: Some(server_home.path().join("requirements.toml")),
                ..LoaderOverrides::without_managed_config_for_tests()
            },
        )
        .await?;
        server = server.with_remote_cwd_override(Some(server_config.cwd.to_path_buf()));
        server
            .model_provider_override
            .clone_from(&harness_overrides.model_provider);
        if !server_owned {
            server.bootstrap(&config).await?;
        }
        let defaults = crate::config_update::read_effective_config_with_layers(
            &server.request_handle(),
            startup_config_cwd(&config, &server, &target, /*resumed_cwd*/ None)
                .display()
                .to_string(),
        )
        .await?;
        prepare_fresh_startup_config(
            &mut config,
            &server,
            &defaults,
            &cli_kv_overrides,
            &harness_overrides,
            &EnvironmentManager::default_for_tests(),
        );
        if server_owned {
            bootstrap_server_owned_start(
                &mut server,
                &mut config,
                &mut launch_choices,
                &cli_kv_overrides,
                &harness_overrides,
            )
            .await?;
        }
        if choice == "migration" {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            apply_accepted_model_migration(
                &mut config,
                &mut launch_choices,
                &AppEventSender::new(tx),
                "old-model".into(),
                "upgraded-model".into(),
                ReasoningEffortConfig::High,
            );
        }
        if choice == "managed_preset" {
            let preset = ConfigBuilder::default()
                .codex_home(client_home.path().to_path_buf())
                .loader_overrides(LoaderOverrides {
                    system_requirements_path: Some(server_home.path().join("requirements.toml")),
                    ..loader_overrides.clone()
                })
                .cli_overrides(vec![
                    ("approvals_reviewer".into(), "auto_review".into()),
                    ("approval_policy".into(), "on-request".into()),
                    ("sandbox_mode".into(), "workspace-write".into()),
                ])
                .build()
                .await?;
            launch_choices.select_startup_permissions(
                Some(&preset),
                &crate::projectless::AppliedDefaults::default(),
                /*bootstrap*/ None,
            );
            config.permissions = preset.permissions;
            config.approvals_reviewer = preset.approvals_reviewer;
        }
        let started = crate::app_server_session::start_thread_with_request_handle(
            server.request_handle(),
            &crate::test_support::client_settings(&config),
            config,
            server.thread_params_mode(),
            server.remote_cwd_override().map(Path::to_path_buf),
            server.thread_tool_transport(),
            launch_choices,
        )
        .await?;
        if choice == "oss_daemon" {
            assert_eq!(started.session.model_provider_id, "ollama");
            assert_eq!(started.session.model, "local-model");
        }
        if choice.starts_with("managed_") {
            assert_eq!(started.session.model, "managed-model");
            assert_eq!(
                started.session.reasoning_effort,
                Some(ReasoningEffortConfig::Medium)
            );
        }
        let starts = recorded_params(&requests, "thread/start");
        assert_eq!(starts.len(), 1, "{choice}");
        match choice {
            "tier_reset" => {
                assert_eq!(starts[0].get("serviceTier"), Some(&serde_json::Value::Null))
            }
            "disabled_fast" => assert_eq!(starts[0]["serviceTier"], "default"),
            "saved" | "embedded_saved" => assert!(starts[0].get("serviceTier").is_none()),
            "sandbox" => assert_eq!(starts[0]["sandbox"], "read-only"),
            "named" => {
                assert_eq!(starts[0]["permissions"], "server-only");
                let active = started.session.active_permission_profile.as_ref().unwrap();
                assert_eq!(active.id, "server-only");
            }
            "selector_precedence" => {
                let flags = &starts[0]["config"];
                assert_eq!(flags["default_permissions"], ":danger-full-access");
                assert_eq!(flags["approval_policy"], "never");
                assert_eq!(flags["approvals_reviewer"], "auto_review");
                assert_eq!(
                    started.session.active_permission_profile,
                    Some(ActivePermissionProfile::read_only())
                );
                assert_eq!(started.session.approval_policy, AskForApproval::OnRequest);
                assert_eq!(started.session.approvals_reviewer, ApprovalsReviewer::User);
            }
            _ => {}
        }
        if matches!(choice, "saved" | "embedded_saved") || choice.starts_with("profile_") {
            assert!(starts[0]["permissions"].is_null());
            assert!(starts[0]["sandbox"].is_null());
            assert!(starts[0]["config"]["default_permissions"].is_null());
            assert!(starts[0]["config"]["sandbox_mode"].is_null());
        }
        let expected_reviewer = match choice {
            "managed_preset" => Some("auto_review"),
            "typed_reviewer" => Some("user"),
            _ => None,
        };
        assert_eq!(
            starts[0]["approvalsReviewer"],
            serde_json::json!(expected_reviewer),
            "{choice}"
        );
        if choice.starts_with("profile_") {
            assert_eq!(started.session.approvals_reviewer, ApprovalsReviewer::User);
            assert_eq!(started.session.approval_policy, AskForApproval::OnRequest);
        }
        let expected_policy = match choice {
            "typed_reviewer" | "managed_preset" => Some(AskForApproval::OnRequest),
            _ => None,
        };
        assert_eq!(
            starts[0]["approvalPolicy"],
            serde_json::json!(expected_policy),
            "{choice}"
        );
        if choice == "kv_model" {
            assert_eq!(starts[0]["config"]["approval_policy"], "never");
            assert_eq!(started.session.approval_policy, AskForApproval::Never);
        }
        if choice == "kv_reviewer" {
            assert_eq!(
                started.session.approvals_reviewer,
                ApprovalsReviewer::AutoReview
            );
            assert_eq!(
                started.session.approval_policy,
                AskForApproval::Granular {
                    sandbox_approval: true,
                    rules: true,
                    skill_approval: false,
                    request_permissions: true,
                    mcp_elicitations: true,
                }
            );
        }
        if choice == "managed_preset" {
            assert_eq!(started.session.approvals_reviewer, ApprovalsReviewer::User);
            tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
                loop {
                    let event = server.next_event().await.expect("connected app-server");
                    if let AppServerEvent::ServerNotification(notification) = event.event
                        && let ServerNotification::ConfigWarning(warning) = notification.as_ref()
                        && warning
                            .summary
                            .contains("`approvals_reviewer` is disallowed by requirements")
                    {
                        break;
                    }
                }
            })
            .await?;
        }
        if choice == "embedded_saved" {
            assert!(
                started
                    .session
                    .runtime_workspace_roots
                    .contains(&client_home.path().canonicalize()?.abs().into())
            );
        }
        assert_eq!(
            (
                starts[0]["model"].clone(),
                starts[0]["config"].get("model_reasoning_effort").cloned(),
                starts[0]["modelProvider"].clone()
            ),
            (
                serde_json::json!(expected_model),
                expected_effort.map(serde_json::Value::from),
                serde_json::json!(expected_provider),
            ),
            "{choice}"
        );
        assert_eq!(
            recorded_params(&requests, "config/read")
                .into_iter()
                .filter(|params| !params["cwd"].is_null())
                .collect::<Vec<_>>(),
            vec![
                serde_json::json!({"cwd": server_config.cwd.display().to_string(), "includeLayers": true, "excludeOrigins": null})
            ],
        );
        if matches!(choice, "saved" | "embedded_saved" | "embedded_picker") {
            let editing = choice == "embedded_picker";
            let (expected_turn_policy, reviewer) = if editing {
                (AskForApproval::Never, ApprovalsReviewer::AutoReview)
            } else {
                (AskForApproval::OnRequest, ApprovalsReviewer::User)
            };
            assert_eq!(started.session.approvals_reviewer, reviewer);
            let (mut app, _events, mut ops) = make_test_app_with_channels().await;
            app.app_server_target = target;
            app.config.permissions.approval_policy =
                codex_config::Constrained::allow_only(AskForApproval::Never.to_core());
            app.set_approvals_reviewer_in_app_and_widget(ApprovalsReviewer::AutoReview);
            let server_profile = started.session.active_permission_profile.clone();
            if choice == "embedded_saved" {
                app.chat_widget.set_permission_profile_with_active_profile(
                    PermissionProfile::Disabled,
                    /*active_permission_profile*/ None,
                )?;
                assert!(server_profile.is_some());
            }
            app.pending_startup_thread_start = true;
            let thread_id = started.session.thread_id;
            app.handle_startup_thread_started(&mut server, Ok(started))
                .await?;
            assert_eq!(
                app.config.permissions.approval_policy.value(),
                expected_turn_policy.to_core()
            );
            if choice == "embedded_saved" {
                assert_eq!(
                    app.chat_widget
                        .config_ref()
                        .permissions
                        .active_permission_profile(),
                    server_profile
                );
            }
            app.chat_widget.insert_str("first turn");
            app.chat_widget
                .handle_key_event(KeyEvent::from(KeyCode::Enter));
            let op = next_user_turn_op(&mut ops);
            if editing {
                // The prompt was composed before the edit. Its confirmation is still queued.
                app.select_permission_profile(
                    &mut server,
                    PermissionProfileSelection {
                        profile_id: ":read-only".into(),
                        approval_policy: Some(AskForApproval::OnRequest),
                        approvals_reviewer: Some(ApprovalsReviewer::User),
                        display_label: "Read only".into(),
                    },
                )
                .await;
            }
            app.submit_thread_op(&mut server, thread_id, op).await?;
            let turn = &recorded_params(&requests, "turn/start")[0];
            if editing {
                assert_eq!(turn["permissions"], ":read-only");
                assert_eq!(turn["approvalPolicy"], "on-request");
                assert_eq!(turn["approvalsReviewer"], "user");
            } else {
                assert!(turn["permissions"].is_null());
                assert!(turn["approvalsReviewer"].is_null());
                assert!(turn["approvalPolicy"].is_null());
            }
            assert!(turn["sandboxPolicy"].is_null());
            assert!(turn["runtimeWorkspaceRoots"].is_null());
            assert!(turn["cwd"].is_null());
        }
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[tokio::test]
async fn first_prompt_uses_the_workspace_selected_after_startup() -> Result<()> {
    use codex_app_server_protocol::ThreadSettingsUpdateParams;
    use codex_app_server_protocol::TurnEnvironmentParams;
    use core_test_support::responses;

    let (mut app, _events, mut ops) = make_test_app_with_channels().await;
    let model = responses::start_mock_server().await;
    let sent = responses::mount_sse_once(&model, responses::sse_completed("ok")).await;
    app_test_support::MockResponsesConfig::new(&model.uri()).write(&app.config.codex_home)?;
    app.config = app
        .rebuild_config_for_cwd(app.config.cwd.to_path_buf())
        .await?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let started = server.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    app.pending_startup_thread_start = true;
    app.handle_startup_thread_started(&mut server, Ok(started))
        .await?;

    // Another client changes the environment before the TUI receives the update.
    let workspace = tempdir()?;
    let selected = dunce::canonicalize(workspace.path())?;
    assert!(
        server
            .thread_settings_update(ThreadSettingsUpdateParams {
                thread_id: thread_id.to_string(),
                environments: Some(vec![TurnEnvironmentParams {
                    environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.to_string(),
                    cwd: selected.clone().abs().into(),
                    runtime_workspace_roots: None,
                }]),
                ..Default::default()
            })
            .await?
    );
    app.chat_widget.insert_str("first prompt");
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    app.submit_thread_op(&mut server, thread_id, next_user_turn_op(&mut ops))
        .await?;
    super::super::safety_buffering::wait_for_turn_completed(&mut app, &mut server, thread_id).await;
    // Match the unique leaf so XML escaping in the temporary directory prefix is irrelevant.
    let leaf = selected.file_name().unwrap().to_string_lossy();
    let cwd = format!("{leaf}</cwd>");
    let input = sent.single_request().message_input_texts("user");
    assert!(input.iter().any(|message| message.contains(&cwd)));
    server.shutdown().await?;
    Ok(())
}

#[test]
fn daybreak_off_respects_server_only_command_auth_on_first_turn() -> Result<()> {
    run_embedded_tui_scenario("tui-daybreak-proxy", server_only_command_auth_startup)
}

async fn server_only_command_auth_startup() -> Result<()> {
    let client_home = tempdir()?;
    let cwd = tempdir()?;
    let build_config = |home: &Path| {
        ConfigBuilder::default()
            .codex_home(home.to_path_buf())
            .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
            .fallback_cwd(Some(cwd.path().to_path_buf()))
            .build()
    };
    let client = build_config(client_home.path()).await?;
    let mut catalog = codex_models_manager::bundled_models_response()?;
    for model in &mut catalog.models {
        model.available_access_programs = Some(crate::test_support::DAYBREAK_PROGRAMS.clone());
    }
    let catalog_path = client_home.path().join("catalog.json");
    std::fs::write(&catalog_path, serde_json::to_vec(&catalog)?)?;
    let (command, args) = if cfg!(windows) {
        ("cmd.exe", vec!["/D", "/C", "echo", "proxy-token"])
    } else {
        ("echo", vec!["proxy-token"])
    };
    let args = serde_json::to_string(&args)?;
    for forwarding in [false, true] {
        let home = tempdir()?;
        std::fs::write(
            home.path().join("config.toml"),
            format!(
                r#"model_provider = "proxy"
model = "gpt-6-luna"
model_catalog_json = {catalog_path:?}
daybreak = false
features.api_key_cyber_access_programs = {forwarding}
[model_providers.proxy]
name = "Proxy"
base_url = "http://127.0.0.1:1/v1"
wire_api = "responses"
capabilities.cyber_access_programs = true
auth.command = "{command}"
auth.args = {args}
"#,
            ),
        )?;
        let config = build_config(home.path()).await?;
        let (server, requests, proxy) = start_recording_remote_app_server(&config).await?;
        let server = server.with_remote_cwd_override(Some(client.cwd.to_path_buf()));
        let mut tui = crate::tui::test_support::make_test_tui()?;
        tui.pause_events();
        let run = run_startup_for_test(
            &mut tui,
            InitialBackendSessions::singleton(server),
            client.clone(),
            Some("first turn".into()),
            /*bootstrap*/ None,
            SessionSelection::StartFresh,
            remote_target(),
        );
        // Inspect the first turn before any user interaction can refresh the model picker.
        run_until_startup_request(run, &requests, "turn/start").await?;
        assert_eq!(
            recorded_params(&requests, "turn/start")[0]["cyberAccessProgram"],
            serde_json::json!(forwarding.then_some("standard"))
        );
        stop_interrupted_startup_recorder(proxy).await?;
    }
    Ok(())
}

#[tokio::test]
async fn fresh_startup_reads_destination_and_cleared_model_uses_catalog() -> Result<()> {
    for (remote, override_cwd) in [(false, false), (true, false), (true, true)] {
        let client_home = tempdir()?;
        let server_home = tempdir()?;
        let destination = tempdir()?;
        let launch_cwd = tempdir()?;
        std::fs::write(
            client_home.path().join("config.toml"),
            "model = \"stale-client-model\"\nmodel_reasoning_effort = \"low\"\nmodel_reasoning_summary = \"detailed\"\nfeatures.concurrent_reasoning_summaries = true\n",
        )?;
        std::fs::write(
            server_home.path().join("config.toml"),
            "model_reasoning_effort = \"high\"\nsandbox_mode = \"read-only\"\nmodel_reasoning_summary = \"concise\"\n[model_providers.server-only]\nname = \"OpenAI\"\nwire_api = \"responses\"\n",
        )?;
        let mut config = ConfigBuilder::default()
            .codex_home(client_home.path().to_path_buf())
            .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
            .harness_overrides(ConfigOverrides {
                cwd: Some(destination.path().to_path_buf()),
                ..Default::default()
            })
            .build()
            .await?;
        let mut server_config = config.clone();
        server_config.codex_home = server_home.path().to_path_buf().abs();
        server_config.sqlite = SqliteConfig::new_for_testing(server_home.path().abs());
        let mode = if remote {
            crate::app_server_session::ThreadParamsMode::Remote
        } else {
            crate::app_server_session::ThreadParamsMode::Embedded
        };
        let (mut server, requests, proxy) = start_recording_app_server_with_history(
            &server_config,
            HistoryCapabilities::Current,
            /*blocked_thread_list*/ None,
            /*failed_thread_name*/ None,
            mode,
            LoaderOverrides {
                user_config_path: Some(server_home.path().join("config.toml").abs()),
                ..LoaderOverrides::default()
            },
        )
        .await?;
        if override_cwd {
            server = server.with_remote_cwd_override(Some(launch_cwd.path().to_path_buf()));
        }
        if !remote {
            // Direct starts must inherit summaries even without a preceding defaults read.
            server.start_thread(&config).await?;
        }
        assert!(config.config_layer_stack.is_projectless());
        let target = if remote {
            remote_target()
        } else {
            AppServerTarget::Embedded
        };
        if remote {
            assert_eq!(
                startup_config_cwd(&config, &server, &target, Some(destination.path())),
                if override_cwd {
                    launch_cwd.path()
                } else {
                    destination.path()
                },
            );
        }
        let bootstrap = server.bootstrap(&config).await?;
        assert_eq!(
            bootstrap.default_model.as_deref(),
            Some("stale-client-model")
        );
        let defaults = crate::config_update::read_effective_config_with_layers(
            &server.request_handle(),
            startup_config_cwd(&config, &server, &target, /*resumed_cwd*/ None)
                .display()
                .to_string(),
        )
        .await?;
        assert!(statusline_enabled(&bootstrap, Some(&defaults), &[]));
        let disable = [(
            "features.tui_extensions_statusline".to_string(),
            TomlValue::Boolean(false),
        )];
        assert!(!statusline_enabled(&bootstrap, Some(&defaults), &disable));
        assert!(!statusline_enabled(
            &bootstrap,
            /*startup_config*/ None,
            &[]
        ));
        let defaults_read = prepare_fresh_startup_config(
            &mut config,
            &server,
            &defaults,
            &[],
            &ConfigOverrides::default(),
            &EnvironmentManager::default_for_tests(),
        );
        assert!(!defaults_read.prompt_windows_sandbox);
        assert_eq!(
            config.model_reasoning_summary,
            Some(codex_protocol::config_types::ReasoningSummary::Concise)
        );
        assert!(config.model_providers["server-only"].is_openai());
        assert_eq!(config.model, None);
        let selected_model =
            startup_model(&config, &bootstrap, /*server_defaults_read*/ true)?;
        assert_ne!(selected_model, "stale-client-model");
        let started = crate::app_server_session::start_thread_with_request_handle(
            server.request_handle(),
            &crate::test_support::client_settings(&config),
            config,
            server.thread_params_mode(),
            server.remote_cwd_override().map(Path::to_path_buf),
            server.thread_tool_transport(),
            crate::app_server_session::StartupLaunchChoices::default(),
        )
        .await?;
        assert_eq!(started.session.model, selected_model);
        let cwd = started.session.cwd.to_path_buf();
        assert!(
            !started
                .session
                .permission_profile
                .file_system_sandbox_policy()
                .can_write_local_path_with_cwd(&cwd, &cwd)
        );
        let starts = recorded_params(&requests, "thread/start");
        assert_eq!(starts.len(), if remote { 1 } else { 2 });
        let latest = starts.last().unwrap();
        assert_eq!(latest["model"], serde_json::Value::Null);
        assert!(latest["config"].get("model_reasoning_effort").is_none());
        for start in &starts {
            assert!(start["config"].get("model_reasoning_summary").is_none());
            assert!(
                start["config"]["features"]
                    .get("concurrent_reasoning_summaries")
                    .is_none()
            );
        }
        let (mut app, _, _) = make_test_app_with_channels().await;
        app.configure_test_session_quiet(started.session);
        if !remote {
            let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 120)
                .replace(&destination.path().display().to_string(), "<PROJECT>");
            insta::assert_snapshot!(rendered, @"
            › Ask Codex to do anything

              GPT-6.3-Astra high · <PROJECT>
              ? for shortcuts
            ");
        }
        let expected_cwd = if override_cwd {
            launch_cwd.path().display().to_string()
        } else if !remote {
            destination.path().display().to_string()
        } else {
            ".".to_string()
        };
        let reads = recorded_params(&requests, "config/read")
            .into_iter()
            .filter(|params| !params["cwd"].is_null())
            .collect::<Vec<_>>();
        assert!(!reads.is_empty());
        assert!(
            reads.iter().all(|params| params["cwd"] == expected_cwd),
            "{reads:?}"
        );
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}

#[test]
fn fresh_startup_observes_config_edits_after_directory_trust() -> Result<()> {
    run_embedded_tui_scenario("tui-startup-after-trust", startup_after_directory_trust)
}

async fn startup_after_directory_trust() -> Result<()> {
    let home = tempdir()?;
    let destination = tempdir()?;
    std::fs::create_dir(destination.path().join(".git"))?;
    let config_path = home.path().join("config.toml");
    let project = serde_json::to_string(&destination.path().display().to_string())?;
    let write_tier = |tier: &str| {
        std::fs::write(
            &config_path,
            format!("service_tier = \"{tier}\"\n[projects.{project}]\ntrust_level = \"trusted\"\n"),
        )
    };
    write_tier("priority")?;
    let config = ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .harness_overrides(ConfigOverrides {
            cwd: Some(destination.path().to_path_buf()),
            ..Default::default()
        })
        .build()
        .await?;
    let (mut server, requests, proxy) = start_recording_app_server_with_history(
        &config,
        HistoryCapabilities::Current,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides {
            user_config_path: Some(config_path.clone().abs()),
            ..LoaderOverrides::default()
        },
    )
    .await?;
    let bootstrap = server.bootstrap(&config).await?;
    let reads_before = layered_config_read_count(&requests);
    let trust = crate::config_update::read_remote_project_trust(
        server.request_handle(),
        config.cwd.as_path(),
        crate::config_update::ProjectTrustHost::Local,
    )
    .await?;
    assert_eq!(trust, None);
    // A different process can edit this file even when the app server is embedded.
    write_tier("flex")?;
    run_until_thread_start(server, config, bootstrap, &requests).await?;
    let starts = recorded_params(&requests, "thread/start");
    assert_eq!(
        (
            starts.len(),
            &starts[0]["serviceTier"],
            layered_config_read_count(&requests) - reads_before,
        ),
        (1, &serde_json::json!("flex"), 2),
    );
    proxy.abort();
    Ok(())
}

#[test]
fn startup_reads_server_defaults_before_starting_thread() -> Result<()> {
    run_embedded_tui_scenario("tui-startup-defaults", startup_with_server_defaults)
}

async fn startup_with_server_defaults() -> Result<()> {
    let client_home = tempdir()?;
    let server_home = tempdir()?;
    let projectless_cwd = tempdir()?;
    std::fs::write(
        client_home.path().join("config.toml"),
        "model = \"client-model\"\nmodel_reasoning_effort = \"low\"\napproval_policy = \"never\"\n",
    )?;
    std::fs::write(
        server_home.path().join("config.toml"),
        "model = \"server-model\"\nmodel_reasoning_effort = \"high\"\n",
    )?;
    let config = ConfigBuilder::default()
        .codex_home(client_home.path().to_path_buf())
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .harness_overrides(ConfigOverrides {
            cwd: Some(projectless_cwd.path().to_path_buf()),
            ..Default::default()
        })
        .build()
        .await?;
    let mut server_config = config.clone();
    server_config.codex_home = server_home.path().to_path_buf().abs();
    server_config.sqlite = SqliteConfig::new_for_testing(server_home.path().abs());
    let (mut server, requests, proxy) = start_recording_app_server_with_history(
        &server_config,
        HistoryCapabilities::Current,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides {
            user_config_path: Some(server_home.path().join("config.toml").abs()),
            ..LoaderOverrides::without_managed_config_for_tests()
        },
    )
    .await?;
    let mut bootstrap = server.bootstrap(&config).await?;
    let mut model = crate::test_support::TEST_MODEL_PRESETS[0].clone();
    model.show_in_picker = true;
    model
        .supported_reasoning_efforts
        .push(codex_protocol::openai_models::ReasoningEffortPreset {
            effort: codex_protocol::openai_models::ReasoningEffort::Persistent,
            description: "Continue working".into(),
        });
    bootstrap.available_models = vec![model];
    bootstrap.catalog_provider = Some(config.model_provider_id.clone());
    run_until_thread_start(server, config, bootstrap, &requests).await?;
    let start = &recorded_params(&requests, "thread/start")[0];
    assert_eq!(start["config"]["features.goals"], serde_json::json!(false));
    {
        let recorded = requests.lock().expect("request recorder lock");
        let read = recorded
            .iter()
            .position(|request| request.method == "config/read")
            .expect("startup must read server defaults");
        let start = recorded
            .iter()
            .position(|request| request.method == "thread/start")
            .expect("startup must start a thread");
        assert!(read < start);
    }
    let starts = recorded_params(&requests, "thread/start");
    assert_eq!(starts.len(), 1);
    assert!(starts[0]["approvalPolicy"]["granular"].is_object());
    assert_eq!(
        (
            &starts[0]["model"],
            &starts[0]["config"]["model_reasoning_effort"]
        ),
        (&serde_json::Value::Null, &serde_json::Value::Null),
    );
    stop_interrupted_startup_recorder(proxy).await?;
    Ok(())
}

#[test]
fn cloud_startup_sends_the_initial_prompt_to_the_new_thread() -> Result<()> {
    run_embedded_tui_scenario("tui-cloud-startup", cloud_startup_with_prompt)
}

async fn cloud_startup_with_prompt() -> Result<()> {
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use codex_app_server_client::CloudOperation;
    use codex_app_server_protocol::ClientRequest;
    use codex_app_server_protocol::UserInput;

    let home = tempdir()?;
    let config = ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .harness_overrides(ConfigOverrides {
            cwd: Some(home.path().to_path_buf()),
            ..Default::default()
        })
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .build()
        .await?;
    let mut embedded = Box::pin(crate::start_embedded_app_server_for_picker(&config)).await?;
    let mut bootstrap = embedded.bootstrap(&config).await?;
    bootstrap.default_model = None;
    bootstrap.available_models.clear();
    let proxy = embedded.request_handle();
    let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 8);
    let cloud = AppServerSession::new(
        crate::backend_id::BackendId::new(),
        AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Cloud,
    );
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.pause_events();
    let prompt = "check the build";
    let startup = run_startup_for_test(
        &mut tui,
        InitialBackendSessions::singleton(cloud),
        config,
        Some(prompt.to_string()),
        Some(bootstrap),
        SessionSelection::StartFresh,
        AppServerTarget::Cloud,
    );
    let observe = async {
        let mut created = None;
        while let Some(command) = commands.recv().await {
            let CloudOperation::Request(request) = command.operation else {
                panic!("expected a Cloud request");
            };
            if let ClientRequest::TurnStart { params, .. } = *request {
                // A CLI prompt starts only when idle. Direct Enter may also steer a running turn.
                assert_eq!(Some(params.thread_id), created);
                assert_eq!(
                    params.input,
                    vec![UserInput::Text {
                        text: prompt.into(),
                        text_elements: Vec::new(),
                    }]
                );
                return;
            }
            let start = matches!(&*request, ClientRequest::ThreadStart { .. });
            assert!(
                !matches!(&*request, ClientRequest::ConfigRead { .. }),
                "Cloud has no startup config/read RPC"
            );
            let response = proxy.request(*request).await;
            if start {
                let body = response.as_ref().unwrap().as_ref().unwrap();
                let id = body["thread"]["id"].as_str().unwrap().to_owned();
                assert!(created.replace(id).is_none());
            }
            let _ = command.response.send(response);
        }
        panic!("Cloud closed before the first prompt was submitted");
    };
    tokio::select! {
        result = startup => panic!("startup exited before Cloud submission: {result:?}"),
        () = observe => {}
    }
    embedded.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn startup_read_failure_exits_before_thread_creation() -> Result<()> {
    let (app, _, _) = make_test_app_with_channels().await;
    let home = tempdir()?;
    let mut config = app.config.clone();
    config.codex_home = home.path().to_path_buf().abs();
    config.sqlite = SqliteConfig::new_for_testing(home.path().abs());
    let (mut server, requests, proxy) = start_recording_app_server_with_history(
        &config,
        HistoryCapabilities::ConfigReadFails,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
        crate::app_server_session::ThreadParamsMode::Embedded,
        LoaderOverrides::default(),
    )
    .await?;
    let bootstrap = server.bootstrap(&config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let result = run_startup_for_test(
        &mut tui,
        InitialBackendSessions::singleton(server),
        config,
        /*initial_prompt*/ None,
        Some(bootstrap),
        SessionSelection::StartFresh,
        AppServerTarget::Embedded,
    )
    .await;
    insta::assert_snapshot!(result.expect_err("startup read must fail").to_string(), @"config/read failed in TUI");
    assert_eq!(recorded_params(&requests, "config/read").len(), 1);
    assert!(recorded_params(&requests, "thread/start").is_empty());
    proxy.await??;
    Ok(())
}

#[tokio::test]
async fn startup_failure_shuts_down_every_initial_backend() -> Result<()> {
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use codex_app_server_client::CloudOperation;

    let app = make_test_app().await;
    let (first, mut first_commands, _first_events) = CloudClient::channel(/*capacity*/ 1);
    let (second, mut second_commands, _second_events) = CloudClient::channel(/*capacity*/ 1);
    let [first, second] = [first, second].map(|client| {
        AppServerSession::new(
            crate::backend_id::BackendId::new(),
            AppServerClient::Cloud(client),
            crate::app_server_session::ThreadParamsMode::Embedded,
        )
    });
    let mut initial_backends = InitialBackendSessions::singleton(first);
    initial_backends.others.push(second);
    let (discover, pending) = tokio::sync::oneshot::channel();
    let mut pending = Some(pending);
    initial_backends.discover_cloud = Some(Box::new(move || {
        let pending = pending.take().unwrap();
        Box::pin(async move { pending.await.ok() })
    }));
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (result, ()) = tokio::join!(
        run_startup_for_test(
            &mut tui,
            initial_backends,
            app.config.clone(),
            /*initial_prompt*/ None,
            /*bootstrap*/ None,
            SessionSelection::StartFresh,
            AppServerTarget::Embedded,
        ),
        async {
            let request = first_commands.recv().await.expect("initial config read");
            assert!(matches!(
                request.operation,
                CloudOperation::Request(request)
                    if matches!(*request, codex_app_server_protocol::ClientRequest::ConfigRead { .. })
            ));
            request
                .response
                .send(Err(std::io::Error::other("bootstrap unavailable")))
                .unwrap();
            for commands in [&mut first_commands, &mut second_commands] {
                let command = commands.recv().await.expect("startup shutdown");
                assert!(matches!(command.operation, CloudOperation::Shutdown));
                command
                    .response
                    .send(Ok(Ok(serde_json::Value::Null)))
                    .unwrap();
            }
        }
    );
    assert!(discover.is_closed());
    assert!(result.unwrap_err().to_string().contains("config/read"));
    Ok(())
}
