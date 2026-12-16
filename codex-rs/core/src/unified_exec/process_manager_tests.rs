use super::*;
use crate::sandboxing::ExecOptions;
use crate::tools::handlers::unified_exec::preparation::ExecCommandLifetime;
use crate::tools::handlers::unified_exec::preparation::ParsedExecCommand;
use crate::unified_exec::clamp_yield_time;
use crate::unified_exec::process_tests::Cleanup;
use crate::unified_exec::process_tests::remote_process_with_cleanup;
use codex_exec_server::ExecOutputStream;
use codex_network_proxy::ManagedNetworkSandboxContext;
use codex_network_proxy::NetworkProxyConfig;
use codex_network_proxy::RemoteNetworkProxyConfig;
use codex_network_proxy::RemoteNetworkProxyLaunchConfig;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::sandbox::SandboxOverride;
use codex_sandboxing::SandboxExecRequest;
use codex_sandboxing::SandboxType;
use core_test_support::assert_regex_match;
use pretty_assertions::assert_eq;
use tokio::sync::Notify;
use tokio::time::Duration;
use tokio::time::Instant;

#[test]
fn unified_exec_env_injects_defaults() {
    let env = apply_unified_exec_env(HashMap::new());
    let expected = HashMap::from([
        ("NO_COLOR".to_string(), "1".to_string()),
        ("TERM".to_string(), "dumb".to_string()),
        ("LANG".to_string(), "C.UTF-8".to_string()),
        ("LC_CTYPE".to_string(), "C.UTF-8".to_string()),
        ("LC_ALL".to_string(), "C.UTF-8".to_string()),
        ("COLORTERM".to_string(), String::new()),
        ("PAGER".to_string(), "cat".to_string()),
        ("GIT_PAGER".to_string(), "cat".to_string()),
        ("GH_PAGER".to_string(), "cat".to_string()),
        ("CODEX_CI".to_string(), "1".to_string()),
    ]);

    assert_eq!(env, expected);
}

#[test]
fn unified_exec_env_overrides_existing_values() {
    let mut base = HashMap::new();
    base.insert("NO_COLOR".to_string(), "0".to_string());
    base.insert("PATH".to_string(), "/usr/bin".to_string());

    let env = apply_unified_exec_env(base);

    assert_eq!(env.get("NO_COLOR"), Some(&"1".to_string()));
    assert_eq!(env.get("PATH"), Some(&"/usr/bin".to_string()));
}

#[tokio::test]
async fn deterministic_process_ids_are_not_reused_after_release() {
    let manager = UnifiedExecProcessManager::default();
    let first = manager.reserve_process_id().await.id;
    let second = manager.reserve_process_id().await.id;

    assert_eq!((first, second), (1000, 1001));
}

#[tokio::test]
async fn deterministic_process_ids_are_not_reused_after_removal() {
    let (context, terminal, _cleanup) =
        remote_terminal(codex_exec_server::WriteStatus::Accepted, /*tty*/ true).await;
    let manager = &context.session.services.unified_exec_manager;
    let first = terminal.process_id;
    assert!(
        manager
            .process_store
            .lock()
            .await
            .try_reserve(first)
            .is_none()
    );
    manager.release_process(first, &terminal.process).await;
    let second = manager.reserve_process_id().await.id;

    assert_eq!((first, second), (1000, 1001));
}

#[test]
fn env_overlay_for_exec_server_keeps_runtime_changes_only() {
    let local_policy_env = HashMap::from([
        ("HOME".to_string(), "/client-home".to_string()),
        ("PATH".to_string(), "/client-path".to_string()),
        ("SHELL_SET".to_string(), "policy".to_string()),
        (
            CODEX_VERSION_ENV_VAR.to_string(),
            "client-version".to_string(),
        ),
        (
            CODEX_PERMISSION_PROFILE_ENV_VAR.to_string(),
            "current-profile".to_string(),
        ),
        (
            codex_apply_patch::CODEX_APPLY_PATCH_PRESERVE_LINE_ENDINGS_ENV_VAR.to_string(),
            "1".to_string(),
        ),
    ]);
    let request_env = HashMap::from([
        ("HOME".to_string(), "/client-home".to_string()),
        ("PATH".to_string(), "/sandbox-path".to_string()),
        ("OpenAI_Federation_Rule_Id".to_string(), "rule".to_string()),
        ("SHELL_SET".to_string(), "policy".to_string()),
        ("CODEX_THREAD_ID".to_string(), "thread-1".to_string()),
        (
            CODEX_VERSION_ENV_VAR.to_string(),
            "client-version".to_string(),
        ),
        (
            CODEX_PERMISSION_PROFILE_ENV_VAR.to_string(),
            "current-profile".to_string(),
        ),
        (
            codex_apply_patch::CODEX_APPLY_PATCH_PRESERVE_LINE_ENDINGS_ENV_VAR.to_string(),
            "1".to_string(),
        ),
        (
            "CODEX_SANDBOX_NETWORK_DISABLED".to_string(),
            "1".to_string(),
        ),
    ]);

    assert_eq!(
        env_overlay_for_exec_server(&request_env, &local_policy_env),
        HashMap::from([
            ("PATH".to_string(), "/sandbox-path".to_string()),
            ("CODEX_THREAD_ID".to_string(), "thread-1".to_string()),
            (
                CODEX_VERSION_ENV_VAR.to_string(),
                "client-version".to_string()
            ),
            (
                CODEX_PERMISSION_PROFILE_ENV_VAR.to_string(),
                "current-profile".to_string(),
            ),
            (
                codex_apply_patch::CODEX_APPLY_PATCH_PRESERVE_LINE_ENDINGS_ENV_VAR.to_string(),
                "1".to_string(),
            ),
            (
                "CODEX_SANDBOX_NETWORK_DISABLED".to_string(),
                "1".to_string()
            ),
        ])
    );
}

#[test]
fn exec_env_policy_excludes_non_inheritable_and_runtime_variables() {
    let policy = ShellEnvironmentPolicy {
        r#set: HashMap::from([
            ("codex_version".to_string(), "stale-version".to_string()),
            (
                "codex_permission_profile".to_string(),
                "stale-profile".to_string(),
            ),
            (
                "openai_identity_token_file".to_string(),
                "/run/identity-token".to_string(),
            ),
            (
                "codex_apply_patch_preserve_line_endings".to_string(),
                "1".to_string(),
            ),
            (
                "codex_plugin_metrics_output".to_string(),
                "/stale/sidecar".to_string(),
            ),
            ("KEEP".to_string(), "value".to_string()),
        ]),
        ..Default::default()
    };

    assert_eq!(
        exec_env_policy_from_shell_policy(&policy),
        codex_exec_server::ExecEnvPolicy {
            inherit: policy.inherit,
            ignore_default_excludes: policy.ignore_default_excludes,
            exclude: vec![
                CODEX_PERMISSION_PROFILE_ENV_VAR.to_string(),
                CODEX_VERSION_ENV_VAR.to_string(),
                codex_apply_patch::CODEX_APPLY_PATCH_PRESERVE_LINE_ENDINGS_ENV_VAR.to_string(),
                PLUGIN_METRICS_OUTPUT_ENV_VAR.to_string(),
            ],
            r#set: HashMap::from([("KEEP".to_string(), "value".to_string())]),
            include_only: Vec::new(),
        }
    );
}

#[tokio::test]
async fn exec_server_params_use_path_uri_and_env_policy_overlay_contract() {
    let policy_cwd = PathUri::parse("file:///workspace").expect("policy cwd");
    let command_cwd = PathUri::parse("file:///workspace/subdir").expect("command cwd");
    let permission_profile = codex_protocol::models::PermissionProfile::Disabled;
    let managed_network = ManagedNetworkSandboxContext {
        loopback_ports: vec![43123],
        allow_local_binding: false,
        transparent_tcp: true,
        ..Default::default()
    };
    let launch = SandboxExecRequest {
        command: vec!["bash".to_string(), "-lc".to_string(), "true".to_string()],
        native_program: None,
        attached_fds: Vec::new(),
        cwd: command_cwd.clone(),
        sandbox_policy_cwd: policy_cwd.clone(),
        env: HashMap::from([
            ("HOME".to_string(), "/client-home".to_string()),
            ("PATH".to_string(), "/sandbox-path".to_string()),
            ("CODEX_THREAD_ID".to_string(), "thread-1".to_string()),
            (
                "HTTP_PROXY".to_string(),
                "http://127.0.0.1:43123".to_string(),
            ),
            ("CODEX_NETWORK_PROXY_ACTIVE".to_string(), "1".to_string()),
            (
                "SSL_CERT_FILE".to_string(),
                "/client/custom-ca.pem".to_string(),
            ),
        ]),
        network: None,
        network_environment_id: None,
        sandbox: SandboxType::None,
        sandbox_override: SandboxOverride::NoOverride,
        windows_sandbox_level: WindowsSandboxLevel::Disabled,
        permission_profile: permission_profile.clone(),
        arg0: None,
    };
    let mut request = ExecRequest::from_sandbox_exec_request(
        launch,
        ExecOptions {
            expiration: crate::exec::ExecExpiration::DefaultTimeout,
            capture_policy: crate::exec::ExecCapturePolicy::ShellTool,
        },
        &[],
    )
    .await
    .expect("exec request");
    request.exec_server_env_config = Some(ExecServerEnvConfig {
        policy: codex_exec_server::ExecEnvPolicy {
            inherit: codex_protocol::config_types::ShellEnvironmentPolicyInherit::Core,
            ignore_default_excludes: false,
            exclude: Vec::new(),
            r#set: HashMap::new(),
            include_only: Vec::new(),
        },
        local_policy_env: HashMap::from([
            ("HOME".to_string(), "/client-home".to_string()),
            ("PATH".to_string(), "/client-path".to_string()),
            (
                "HTTP_PROXY".to_string(),
                "http://127.0.0.1:43123".to_string(),
            ),
            ("CODEX_NETWORK_PROXY_ACTIVE".to_string(), "1".to_string()),
            (
                "SSL_CERT_FILE".to_string(),
                "/client/custom-ca.pem".to_string(),
            ),
        ]),
    });
    request.exec_server_enforce_managed_network = true;
    request.exec_server_managed_network = Some(managed_network.clone());
    let proxy_settings_mode = codex_sandboxing::WindowsSandboxProxySettingsMode::Preserve;
    let params_for_request = |request: &ExecRequest| {
        exec_server_params_for_request(
            /*process_id*/ 123,
            request,
            /*tool_ctx*/ None,
            proxy_settings_mode,
            /*tty*/ true,
        )
    };
    let params = params_for_request(&request);

    assert_regex_match(
        r"^123-[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$",
        params.process_id.as_str(),
    );
    assert_ne!(params.process_id, params_for_request(&request).process_id);
    assert_eq!(params.metadata, None);
    assert!(params.enforce_managed_network);
    assert_eq!(
        params.managed_network,
        Some(ManagedNetworkSandboxContext {
            transparent_tcp: false,
            ..managed_network
        })
    );
    assert!(params.env_policy.is_some());
    assert_eq!(
        params.env,
        HashMap::from([
            ("PATH".to_string(), "/sandbox-path".to_string()),
            ("CODEX_THREAD_ID".to_string(), "thread-1".to_string()),
            (
                "HTTP_PROXY".to_string(),
                "http://127.0.0.1:43123".to_string(),
            ),
            ("CODEX_NETWORK_PROXY_ACTIVE".to_string(), "1".to_string(),),
        ])
    );
    request.exec_server_shell_snapshot = Some(codex_exec_server::ShellSnapshotRequest {
        scope_id: "attachment-1".to_string(),
        shell: codex_exec_server::ShellInfo {
            name: "bash".to_string(),
            path: "/bin/bash".to_string(),
        },
    });
    let mut snapshot_env = params.env;
    snapshot_env.remove("PATH");
    assert_eq!(params_for_request(&request).env, snapshot_env);
    request.exec_server_sandbox = Some(
        codex_exec_server::FileSystemSandboxContext::from_permission_profile(
            permission_profile,
            request.sandbox_policy_cwd().clone(),
        ),
    );
    let first = params_for_request(&request);
    let second = params_for_request(&request);
    assert_eq!(first.cwd, command_cwd);
    assert_eq!(
        first.sandbox.as_ref().map(|sandbox| &sandbox.cwd),
        Some(&policy_cwd)
    );
    assert_eq!(first.requests_transparent_tcp(), cfg!(target_os = "linux"));
    assert_eq!(
        first
            .sandbox
            .as_ref()
            .and_then(|sandbox| sandbox.windows_sandbox_proxy_settings_mode),
        Some(codex_sandboxing::WindowsSandboxProxySettingsMode::Preserve)
    );
    assert!(first.process_id.as_str().starts_with("123-"));
    assert!(second.process_id.as_str().starts_with("123-"));
    assert_ne!(first.process_id, second.process_id);

    request.exec_server_shell_snapshot = None;
    request.exec_server_managed_network = None;
    request.exec_server_network_proxy = Some(RemoteNetworkProxyLaunchConfig::new(
        RemoteNetworkProxyConfig::from_effective_config(&NetworkProxyConfig {
            enabled: true,
            transparent_tcp: true,
            ..Default::default()
        })
        .unwrap(),
    ));
    assert!(params_for_request(&request).requests_transparent_tcp());
    request.exec_server_sandbox = None;
    let proxy = params_for_request(&request).network_proxy.unwrap().proxy;
    assert!(proxy.enabled);
    assert!(!proxy.transparent_tcp);
}

#[cfg(windows)]
#[test]
fn initial_exec_yield_time_uses_windows_floor() {
    let above_max_yield_time_ms = crate::unified_exec::MAX_YIELD_TIME_MS + 1;

    assert_eq!(
        clamp_yield_time(/*yield_time_ms*/ 1_000),
        crate::unified_exec::WINDOWS_INITIAL_EXEC_YIELD_TIME_FLOOR_MS
    );
    assert_eq!(
        clamp_yield_time(/*yield_time_ms*/ 2_000),
        crate::unified_exec::WINDOWS_INITIAL_EXEC_YIELD_TIME_FLOOR_MS
    );
    assert_eq!(
        clamp_yield_time(/*yield_time_ms*/ 5_000),
        crate::unified_exec::WINDOWS_INITIAL_EXEC_YIELD_TIME_FLOOR_MS
    );
    assert_eq!(clamp_yield_time(/*yield_time_ms*/ 10_000), 10_000);
    assert_eq!(
        clamp_yield_time(/*yield_time_ms*/ above_max_yield_time_ms),
        crate::unified_exec::MAX_YIELD_TIME_MS
    );
}

#[cfg(not(windows))]
#[test]
fn initial_exec_yield_time_has_no_platform_floor() {
    assert_eq!(clamp_yield_time(/*yield_time_ms*/ 1_000), 1_000);
    assert_eq!(
        clamp_yield_time(/*yield_time_ms*/ 1),
        crate::unified_exec::MIN_YIELD_TIME_MS
    );
}

#[tokio::test(start_paused = true)]
async fn output_collection_stays_bounded_across_repeated_drains() {
    let output = OutputHandles {
        output_buffer: Arc::new(tokio::sync::Mutex::new(OutputBuffers::<10>::default())),
        output_notify: Arc::new(Notify::new()),
        output_closed: CancellationToken::new(),
        cancellation_token: CancellationToken::new(),
        collection_finished: CancellationToken::new(),
        drain_policy: OutputDrainPolicy::BoundedAfterExit,
    };
    let collect = UnifiedExecProcessManager::collect_output_until_deadline(
        &output,
        /*pause_state*/ None,
        Instant::now() + Duration::from_secs(5),
    );
    tokio::pin!(collect);

    let chunks: [&[u8]; 3] = [b"01234567", b"89ABCDEF", b"ghijklmnopq"];
    for chunk in chunks {
        output
            .output_buffer
            .lock()
            .await
            .push_chunk(ExecOutputStream::Stdout, chunk);
        output.output_notify.notify_waiters();
        assert!(futures::poll!(collect.as_mut()).is_pending());
        assert_eq!(output.output_buffer.lock().await.pending.total_bytes(), 0);
    }

    // Closure alone must wake the post-exit wait and drain the last bytes.
    output.cancellation_token.cancel();
    assert!(futures::poll!(collect.as_mut()).is_pending());
    output
        .output_buffer
        .lock()
        .await
        .push_chunk(ExecOutputStream::Stdout, b"rs");
    output.output_closed.cancel();

    let mut expected = HeadTailBuffer::<10>::default();
    expected.push_chunk(b"0123456789ABCDEFghijklmnopqrs");
    assert_eq!(collect.await, expected);
    assert_eq!(output.output_buffer.lock().await.transcript, expected);
}

#[tokio::test]
async fn output_collection_preserves_omissions_from_drained_buffer() {
    let mut buffered_output = OutputBuffers::<10>::default();
    buffered_output.push_chunk(ExecOutputStream::Stdout, &[b'a'; 10]);
    buffered_output.push_chunk(ExecOutputStream::Stdout, b"overflow");
    let mut expected = HeadTailBuffer::<10>::default();
    expected.push_chunk(&[b'a'; 10]);
    expected.push_chunk(b"overflow");
    let output_buffer = Arc::new(tokio::sync::Mutex::new(buffered_output));
    let output_notify = Arc::new(Notify::new());
    let output = OutputHandles {
        output_buffer,
        output_notify,
        output_closed: CancellationToken::new(),
        cancellation_token: CancellationToken::new(),
        collection_finished: CancellationToken::new(),
        drain_policy: OutputDrainPolicy::BoundedAfterExit,
    };

    output.output_closed.cancel();
    output.cancellation_token.cancel();
    let collected = UnifiedExecProcessManager::collect_output_until_deadline(
        &output,
        /*pause_state*/ None,
        Instant::now() + Duration::from_secs(1),
    )
    .await;

    assert_eq!(collected, expected);
}

#[tokio::test]
async fn network_denial_fallback_message_names_sandbox_network_proxy() {
    let message = network_denial_message(/*deferred*/ None);

    assert_eq!(
        message,
        "Network access was denied by the Codex sandbox network proxy."
    );
}

#[tokio::test(start_paused = true)]
async fn late_network_denial_grace_observes_cancellation_after_exit() -> anyhow::Result<()> {
    use crate::environment_selection::EnvironmentAttachment;
    use crate::environment_selection::TurnEnvironmentSnapshot;
    use crate::environment_selection::TurnEnvironmentState;
    use crate::guardian::GuardianNetworkAccessTrigger;
    use crate::tools::network_approval::NetworkApprovalSpec;
    use crate::tools::network_approval::begin_network_approval;
    use crate::tools::network_approval::build_blocked_request_observer;
    use codex_network_proxy::BlockedRequest;
    use codex_network_proxy::BlockedRequestArgs;
    use codex_network_proxy::environment_policy_from_config;
    use codex_tools::ToolName;

    let (session, mut turn) = crate::session::tests::make_session_and_context().await;
    let session = Arc::new(session);
    Arc::make_mut(&mut turn.config).permissions.network = None;
    let mut remote = turn
        .initial_environments
        .resolve_env(/*target*/ None)
        .expect("default environment")
        .clone();
    let remote_id = codex_exec_server::REMOTE_ENVIRONMENT_ID;
    let (attachment, _guard, _) = EnvironmentAttachment::new(
        remote_id,
        Arc::new(codex_exec_server::Environment::create_for_tests(Some(
            "ws://127.0.0.1:1".into(),
        ))?),
    );
    remote.attachment = attachment;
    remote.selection.environment_id = remote_id.to_string();
    remote.config_mut().permission_profile =
        codex_protocol::models::PermissionProfileSnapshot::legacy(
            codex_protocol::models::PermissionProfile::workspace_write(),
        );
    remote.config_mut().network_policy = Some(environment_policy_from_config(
        &codex_network_proxy::NetworkProxyConfig {
            enabled: true,
            ..Default::default()
        },
        /*managed_allowed_domains_only*/ false,
    ));
    let environments = TurnEnvironmentSnapshot {
        environments: vec![TurnEnvironmentState::Ready(remote)],
    };
    let remote = environments
        .resolve_env(/*target*/ None)
        .expect("remote environment");

    for register_shared_listener in [false, true] {
        let approval = begin_network_approval(
            &session,
            &turn,
            &environments,
            /*managed_network_active*/ true,
            Some(NetworkApprovalSpec {
                network: None,
                environment_id: remote_id.to_string(),
                tool_name: ToolName::plain("exec_command"),
                command: "pwd".into(),
                trigger: GuardianNetworkAccessTrigger {
                    call_id: "exec".into(),
                    tool_name: "exec_command".into(),
                    command: vec!["pwd".into()],
                    cwd: remote.cwd().clone(),
                    sandbox_permissions: crate::sandboxing::SandboxPermissions::UseDefault,
                    additional_permissions: None,
                    justification: None,
                    tty: None,
                },
                permission_profile: remote.permission_profile().clone(),
                network_policy: remote.config().network_policy.clone(),
            }),
        )
        .expect("build network proxy")
        .expect("network approval");
        let callback = approval
            .execution_proxy()
            .remote_policy_decider(/*allow_local_binding*/ true)
            .expect("remote policy callback");
        let finish =
            finish_deferred_network_approval_after_process_exit(Some(approval.into_deferred()));
        tokio::pin!(finish);
        assert!(futures::poll!(&mut finish).is_pending());

        let observer = register_shared_listener.then(|| {
            build_blocked_request_observer(Arc::clone(&session.services.network_approval))
        });
        drop(callback);
        if let Some(observer) = observer {
            // A shared listener started during the command and can report an untagged denial.
            tokio::time::advance(Duration::from_millis(10)).await;
            assert!(futures::poll!(&mut finish).is_pending());
            let blocked = BlockedRequest::new(BlockedRequestArgs {
                host: "blocked.example".into(),
                protocol: "http".into(),
                port: Some(80),
                reason: "not_allowed".into(),
                decision: Some("deny".into()),
                source: Some("decider".into()),
                client: None,
                method: None,
                mode: None,
            });
            let expected = crate::network_policy_decision::denied_network_policy_message(&blocked)
                .expect("blocked request must describe the denied host");
            observer.on_blocked_request(blocked).await;
            assert_eq!(finish.await, Err(expected));
        } else {
            assert_eq!(futures::poll!(&mut finish), std::task::Poll::Ready(Ok(())));
        }
    }

    Ok(())
}

async fn remote_terminal(
    write_status: codex_exec_server::WriteStatus,
    tty: bool,
) -> (
    UnifiedExecContext,
    TerminalSession,
    tokio::sync::mpsc::UnboundedReceiver<Cleanup>,
) {
    let (session, turn, _events) = crate::session::tests::make_session_and_context_with_rx().await;
    let manager = &session.services.unified_exec_manager;
    let context = UnifiedExecContext::new(
        Arc::clone(&session),
        crate::session::step_context::StepContext::for_test(Arc::clone(&turn)),
        CancellationToken::new(),
        "call".to_string(),
    );
    let environment = turn
        .initial_environments
        .resolve_env(/*target*/ None)
        .expect("default environment");
    let (process, observed) = remote_process_with_cleanup(
        write_status,
        /*terminate_error*/ None,
        /*sandbox_type*/ None,
    )
    .await;
    let process = Arc::new(process);
    let reservation = manager.reserve_process_id().await;
    start_streaming_output(&process, &context);
    UnifiedExecProcessManager::handoff_to_exit_watcher(
        Some(manager.process_store.lock().await),
        /*pending_begin*/ None::<std::future::Ready<()>>,
        Arc::clone(&process),
        &context,
        &["command".to_string()],
        "command".to_string(),
        environment.cwd().clone(),
        environment.selection.environment_id.clone(),
        super::super::TerminalPermissions::for_launch(
            environment,
            &turn,
            super::super::TerminalSandboxSource::Native,
            crate::sandboxing::SandboxPermissions::UseDefault,
            /*additional_permissions*/ None,
            /*internal_permissions*/ None,
        ),
        /*plugin_attribution*/ None,
        Instant::now(),
        &reservation,
        tty,
        /*network_approval*/ None,
        /*network_denial_monitor*/ None,
        /*publication*/ None,
        /*metrics_sidecar*/ None,
        Arc::clone(&process.output_handles().output_buffer),
        Arc::new(AtomicBool::new(false)),
    );
    let terminal = manager.resolve_terminal(reservation.id).await.unwrap();
    (context, terminal, observed)
}

#[tokio::test(start_paused = true)]
async fn accepted_terminal_input_starts_the_output_window_immediately() {
    let (context, terminal, _cleanup) =
        remote_terminal(codex_exec_server::WriteStatus::Accepted, /*tty*/ true).await;
    let manager = &context.session.services.unified_exec_manager;
    let mut write = Box::pin(
        manager.write_stdin(
            &context,
            WriteStdinRequest {
                terminal: &terminal,
                input: "hello\n",
                yield_time_ms: MIN_YIELD_TIME_MS,
                max_output_tokens: None,
                truncation_policy: context
                    .step_context
                    .turn
                    .model_info()
                    .truncation_policy
                    .into(),
                interaction_event: None,
            },
        ),
    );
    // The mock acknowledges immediately. Output can arrive anywhere in the yield window.
    let started = Instant::now();
    assert!(futures::poll!(&mut write).is_pending());
    let output = terminal.process.output_handles();
    output
        .output_buffer
        .lock()
        .await
        .push_chunk(ExecOutputStream::Stdout, b"reply");
    output.output_notify.notify_waiters();
    assert!(futures::poll!(&mut write).is_pending());
    let response = write.await.unwrap();
    assert_eq!(started.elapsed(), response.wall_time);
    assert_eq!(response.raw_output, CapturedStream::from("reply"));
    assert_eq!(response.process_id, Some(terminal.process_id));
    manager
        .release_process(terminal.process_id, &terminal.process)
        .await;
}

#[tokio::test(start_paused = true)]
async fn cancelled_write_after_remote_exit_preserves_output_and_normal_cleanup() {
    let (context, terminal, mut observed) = remote_terminal(
        codex_exec_server::WriteStatus::StdinClosed,
        /*tty*/ false,
    )
    .await;
    let manager = &context.session.services.unified_exec_manager;
    let process_id = terminal.process_id;
    let process = &terminal.process;

    // A rejected write ends collection without an exit report from the executor.
    assert!(matches!(
        process.write(b"input").await,
        Err(UnifiedExecError::WriteToStdin)
    ));
    process
        .output_handles()
        .output_buffer
        .lock()
        .await
        .push_chunk(ExecOutputStream::Stdout, b"final output");

    // A surviving Code Mode call still has a live call token after its turn is cancelled.
    let request = |input| WriteStdinRequest {
        terminal: &terminal,
        input,
        yield_time_ms: MIN_YIELD_TIME_MS,
        max_output_tokens: None,
        truncation_policy: context
            .step_context
            .turn
            .model_info()
            .truncation_policy
            .into(),
        interaction_event: None,
    };
    context.step_context.turn_cancellation.cancel();
    let write = manager.write_stdin(&context, request("stale")).await;
    assert!(
        matches!(write, Err(UnifiedExecError::Cancelled)),
        "{write:?}"
    );
    let poll = manager.write_stdin(&context, request("")).await.unwrap();
    assert_eq!(poll.raw_output, CapturedStream::from("final output"));

    manager.release_process(process_id, process).await;
    drop(terminal);
    assert_eq!(observed.recv().await, Some(Cleanup::Terminate));
    assert_eq!(observed.recv().await, None);
}

#[tokio::test]
async fn failed_initial_end_for_unstored_process_uses_fallback_output() {
    let (session, turn, rx_event) = crate::session::tests::make_session_and_context_with_rx().await;
    let context = UnifiedExecContext::new(
        Arc::clone(&session),
        crate::session::step_context::StepContext::for_test(Arc::clone(&turn)),
        tokio_util::sync::CancellationToken::new(),
        "call-unified-denied".to_string(),
    );
    let environment = turn
        .initial_environments
        .resolve_env(/*target*/ None)
        .expect("default environment");
    let prepared = ParsedExecCommand::parse(
        r#"{"cmd":"echo before"}"#,
        &session,
        &context.step_context,
        environment,
    )
    .expect("parse command")
    .prepare(ExecCommandLifetime::Interactive)
    .expect("prepare command");
    let request = ExecCommandRequest {
        prepared,
        reservation: session
            .services
            .unified_exec_manager
            .reserve_process_id()
            .await,
        network: None,
    };

    let output_buffer = Arc::new(tokio::sync::Mutex::new(OutputBuffers::default()));
    output_buffer
        .lock()
        .await
        .push_chunk(ExecOutputStream::Stdout, b"PARTIAL_TRANSCRIPT");

    let mut process = crate::unified_exec::process_tests::remote_process(
        codex_exec_server::WriteStatus::Accepted,
        /*terminate_error*/ None,
        Some(codex_protocol::sandbox::SandboxType::WindowsMxc),
    )
    .await;
    process.executor_environment_id = Some("executor".to_string());
    emit_failed_initial_exec_end_if_unstored(
        /*process_stored*/ false,
        &process,
        &context,
        &request,
        request.prepared.cwd.clone(),
        /*plugin_attribution*/ None,
        output_buffer,
        "PRE_DENIAL_MARKER".to_string(),
        "Network access denied".to_string(),
        Duration::from_millis(7),
    )
    .await;

    let event = tokio::time::timeout(Duration::from_secs(1), rx_event.recv())
        .await
        .expect("timed out waiting for failed command execution item")
        .expect("event channel closed");
    let codex_protocol::protocol::EventMsg::ItemCompleted(completed_event) = event.msg else {
        panic!("expected ItemCompleted event");
    };
    let codex_protocol::items::TurnItem::CommandExecution(item) = completed_event.item else {
        panic!("expected CommandExecution item");
    };
    assert_eq!(item.id, "call-unified-denied");
    assert_eq!(item.executor_environment_id.as_deref(), Some("executor"));
    assert_eq!(
        item.sandbox_type,
        Some(codex_protocol::sandbox::SandboxType::WindowsMxc)
    );
    assert_eq!(
        item.status,
        codex_protocol::items::CommandExecutionStatus::Failed
    );
    assert_eq!(item.exit_code, Some(-1));
    assert_eq!(item.process_id, Some(request.reservation.id.to_string()));
    assert_eq!(
        item.aggregated_output.as_deref(),
        Some("PRE_DENIAL_MARKER\nNetwork access denied")
    );
}

#[test]
fn pruning_prefers_exited_processes_outside_recently_used() {
    let now = Instant::now();
    let meta = vec![
        (1, now - Duration::from_secs(40), false),
        (2, now - Duration::from_secs(30), true),
        (3, now - Duration::from_secs(20), false),
        (4, now - Duration::from_secs(19), false),
        (5, now - Duration::from_secs(18), false),
        (6, now - Duration::from_secs(17), false),
        (7, now - Duration::from_secs(16), false),
        (8, now - Duration::from_secs(15), false),
        (9, now - Duration::from_secs(14), false),
        (10, now - Duration::from_secs(13), false),
    ];

    let candidate = UnifiedExecProcessManager::process_id_to_prune_from_meta(&meta);

    assert_eq!(candidate, Some(2));
}

#[test]
fn pruning_falls_back_to_lru_when_no_exited() {
    let now = Instant::now();
    let meta = vec![
        (1, now - Duration::from_secs(40), false),
        (2, now - Duration::from_secs(30), false),
        (3, now - Duration::from_secs(20), false),
        (4, now - Duration::from_secs(19), false),
        (5, now - Duration::from_secs(18), false),
        (6, now - Duration::from_secs(17), false),
        (7, now - Duration::from_secs(16), false),
        (8, now - Duration::from_secs(15), false),
        (9, now - Duration::from_secs(14), false),
        (10, now - Duration::from_secs(13), false),
    ];

    let candidate = UnifiedExecProcessManager::process_id_to_prune_from_meta(&meta);

    assert_eq!(candidate, Some(1));
}

#[test]
fn pruning_protects_recent_processes_even_if_exited() {
    let now = Instant::now();
    let meta = vec![
        (1, now - Duration::from_secs(40), false),
        (2, now - Duration::from_secs(30), false),
        (3, now - Duration::from_secs(20), true),
        (4, now - Duration::from_secs(19), false),
        (5, now - Duration::from_secs(18), false),
        (6, now - Duration::from_secs(17), false),
        (7, now - Duration::from_secs(16), false),
        (8, now - Duration::from_secs(15), false),
        (9, now - Duration::from_secs(14), false),
        (10, now - Duration::from_secs(13), true),
    ];

    let candidate = UnifiedExecProcessManager::process_id_to_prune_from_meta(&meta);

    // (10) is exited but among the last 8; we should drop the LRU outside that set.
    assert_eq!(candidate, Some(1));
}

#[cfg(unix)]
#[tokio::test]
async fn pruning_does_not_evict_live_process_while_exited_process_is_finalizing() {
    let (_, turn) = crate::session::tests::make_session_and_context().await;
    let exited_process = Arc::new(
        crate::unified_exec::process_tests::remote_process(
            codex_exec_server::WriteStatus::Accepted,
            /*terminate_error*/ None,
            codex_sandboxing::SandboxType::None,
        )
        .await,
    );
    exited_process
        .terminate_confirmed()
        .await
        .expect("exited process should terminate");
    let live_process = Arc::new(
        crate::unified_exec::process_tests::remote_process(
            codex_exec_server::WriteStatus::Accepted,
            /*terminate_error*/ None,
            codex_sandboxing::SandboxType::None,
        )
        .await,
    );
    let _interaction_guard = exited_process.interaction_lock().lock_owned().await;
    let now = Instant::now();
    let cwd = PathUri::parse("file:///tmp").expect("test cwd should be valid");
    let mut store = ProcessStore::default();
    let max_process_id =
        i32::try_from(MAX_UNIFIED_EXEC_PROCESSES).expect("process cap should fit in i32");

    for process_id in 1..=max_process_id {
        let is_exited = process_id == 1;
        store.processes.insert(
            process_id,
            ProcessEntry {
                process: if is_exited {
                    Arc::clone(&exited_process)
                } else {
                    Arc::clone(&live_process)
                },
                plugin_metrics_sidecar: None,
                call_id: format!("call-{process_id}"),
                process_id,
                cwd: cwd.clone(),
                initial_exec_command_active: Arc::new(AtomicBool::new(false)),
                hook_command: format!("command-{process_id}"),
                tty: false,
                environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.to_string(),
                permissions: super::super::TerminalPermissions::for_launch(
                    turn.initial_environments
                        .resolve_env(/*target*/ None)
                        .expect("turn environment"),
                    &turn,
                    super::super::TerminalSandboxSource::Native,
                    crate::sandboxing::SandboxPermissions::UseDefault,
                    /*additional_permissions*/ None,
                    /*internal_permissions*/ None,
                ),
                network_approval: None,
                session: std::sync::Weak::new(),
                last_used: if is_exited {
                    now - Duration::from_secs(1)
                } else {
                    now
                },
            },
        );
    }

    let pruned = UnifiedExecProcessManager::prune_processes_if_needed(&mut store);

    assert_eq!(
        (pruned.map(|entry| entry.process_id), store.processes.len()),
        (None, MAX_UNIFIED_EXEC_PROCESSES)
    );
}
