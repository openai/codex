use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use codex_exec_server_protocol::JSONRPCErrorError;
#[cfg(unix)]
use codex_file_system::WindowsSandboxSelection;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use codex_network_proxy::ManagedNetworkSandboxContext;
use codex_network_proxy::NetworkPolicyAuditObserver;
use codex_network_proxy::NetworkPolicyDecider;
use codex_network_proxy::NetworkProxyConfig;
use codex_network_proxy::NetworkProxyHandle;
#[cfg(target_os = "macos")]
use codex_network_proxy::NetworkUnixSocketPermission;
#[cfg(target_os = "macos")]
use codex_network_proxy::NetworkUnixSocketPermissions;
use codex_network_proxy::PROXY_ATTRIBUTION_TOKEN_ENV_KEY;
use codex_network_proxy::RemoteNetworkProxyConfig;
use codex_network_proxy::RemoteNetworkProxyLaunchConfig;
#[cfg(windows)]
use codex_protocol::config_types::WindowsSandboxLevel;
#[cfg(any(unix, windows))]
use codex_protocol::models::PermissionProfile;
use codex_sandboxing::WrappedSandboxCommand;
#[cfg(target_os = "linux")]
use codex_sandboxing::linux::CODEX_LINUX_SANDBOX_ARG0;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;
#[cfg(unix)]
use tempfile::tempdir;
use test_case::test_case;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::time::timeout;

use super::prepare_exec_request_with_telemetry;
#[cfg(unix)]
use crate::CODEX_ARG0_EXEC_HELPER_ARG1;
use crate::ExecParams;
use crate::ExecServerRuntimeOptions;
#[cfg(any(unix, windows))]
use crate::FileSystemSandboxContext;
use crate::ProcessId;
use crate::process_telemetry::ProcessTelemetry;

async fn prepare_exec_request(
    params: &ExecParams,
    env: HashMap<String, String>,
    runtime_paths: Option<&ExecServerRuntimeOptions>,
    network_policy_decider: Option<Arc<dyn NetworkPolicyDecider>>,
    network_policy_audit_observer: Option<NetworkPolicyAuditObserver>,
) -> Result<(WrappedSandboxCommand, Option<NetworkProxyHandle>), JSONRPCErrorError> {
    prepare_exec_request_with_telemetry(
        params,
        env,
        runtime_paths,
        network_policy_decider,
        network_policy_audit_observer,
        &codex_network_proxy::RemoteCredentialBrokerCache::default(),
        &ProcessTelemetry::default(),
    )
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_request_wraps_native_argv_on_executor() {
    let command_directory = tempdir().expect("command directory");
    let cwd = AbsolutePathBuf::from_absolute_path(command_directory.path()).expect("absolute cwd");
    let cwd_uri = PathUri::from_abs_path(&cwd);
    let self_exe = std::env::current_exe().expect("current executable");
    let runtime_paths =
        ExecServerRuntimeOptions::new(self_exe.clone(), Some(self_exe)).expect("runtime paths");
    let sandbox = FileSystemSandboxContext::from_permission_profile(
        PermissionProfile::workspace_write(),
        cwd_uri.clone(),
    );
    let params = ExecParams {
        metadata: Default::default(),
        process_id: ProcessId::from("process-1"),
        argv: vec![
            "/bin/bash".to_string(),
            "-lc".to_string(),
            "pwd".to_string(),
        ],
        cwd: cwd_uri,
        shell_snapshot: None,
        env_policy: None,
        env: HashMap::new(),
        tty: false,
        pipe_stdin: false,
        arg0: None,
        sandbox: Some(sandbox),
        enforce_managed_network: false,
        managed_network: None,
        network_proxy: None,
    };

    let (prepared, _) = prepare_exec_request(
        &params,
        HashMap::new(),
        Some(&runtime_paths),
        /*network_policy_decider*/ None,
        /*network_policy_audit_observer*/ None,
    )
    .await
    .expect("prepare sandboxed request");
    let prepared = prepared.into_command_request().expect("command request");

    assert_ne!(prepared.command, params.argv);
    assert_eq!(prepared.cwd, params.cwd);
    #[cfg(target_os = "linux")]
    {
        assert_eq!(
            prepared.command.first(),
            Some(&runtime_paths.codex_self_exe.to_string_lossy().into_owned())
        );
        let permission_profile_json = prepared
            .command
            .iter()
            .position(|arg| arg == "--permission-profile")
            .and_then(|index| prepared.command.get(index + 1))
            .expect("sandbox wrapper permission profile");
        let permission_profile: PermissionProfile =
            serde_json::from_str(permission_profile_json).expect("permission profile JSON");
        assert_eq!(
            permission_profile,
            PermissionProfile::workspace_write_with(
                &[],
                codex_protocol::permissions::NetworkSandboxPolicy::Restricted,
                // This Linux launch has no TMPDIR to grant to the command.
                /*exclude_tmpdir_env_var*/
                true,
                /*exclude_slash_tmp*/ false,
            )
            .materialize_project_roots_with_workspace_roots(std::slice::from_ref(&cwd))
        );

        let policy_directory = tempdir().expect("policy directory");
        let explicit_cwd =
            AbsolutePathBuf::from_absolute_path(policy_directory.path()).expect("policy cwd");
        let mut params = params.clone();
        for policy_cwd in [&cwd, &explicit_cwd] {
            params.sandbox.as_mut().expect("sandbox").cwd = PathUri::from_abs_path(policy_cwd);
            let (prepared, _) = prepare_exec_request(
                &params,
                HashMap::new(),
                Some(&runtime_paths),
                /*network_policy_decider*/ None,
                /*network_policy_audit_observer*/ None,
            )
            .await
            .expect("prepare sandboxed request");
            let prepared = prepared.into_command_request().expect("command request");
            let actual_cwds = prepared
                .command
                .windows(4)
                .find(|args| args[0] == "--sandbox-policy-cwd")
                .expect("sandbox wrapper cwd arguments");
            assert_eq!(
                actual_cwds,
                [
                    "--sandbox-policy-cwd",
                    policy_cwd.to_string_lossy().as_ref(),
                    "--command-cwd",
                    cwd.to_string_lossy().as_ref(),
                ]
            );
        }
    }
    #[cfg(target_os = "macos")]
    assert_eq!(
        prepared.command.first().map(String::as_str),
        Some("/usr/bin/sandbox-exec")
    );

    let mut params = params;
    params.sandbox.as_mut().unwrap().windows_sandbox_selection = WindowsSandboxSelection::Mxc;
    let error = prepare_exec_request(
        &params,
        HashMap::new(),
        Some(&runtime_paths),
        /*network_policy_decider*/ None,
        /*network_policy_audit_observer*/ None,
    )
    .await
    .err()
    .expect("unsupported MXC must fail closed");
    assert_eq!(error.message, "native MXC is unavailable on this executor");
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_request_routes_custom_arg0_to_inner_helper() {
    let cwd: AbsolutePathBuf = std::env::current_dir()
        .expect("current directory")
        .try_into()
        .expect("absolute cwd");
    let cwd_uri = PathUri::from_abs_path(&cwd);
    let self_exe = std::env::current_exe().expect("current executable");
    let runtime_paths =
        ExecServerRuntimeOptions::new(self_exe.clone(), Some(self_exe)).expect("runtime paths");
    let sandbox = FileSystemSandboxContext::from_permission_profile(
        PermissionProfile::workspace_write(),
        cwd_uri.clone(),
    );
    let params = ExecParams {
        metadata: Default::default(),
        process_id: ProcessId::from("process-custom-arg0"),
        argv: vec!["/bin/sh".to_string(), "-c".to_string(), "true".to_string()],
        cwd: cwd_uri,
        shell_snapshot: None,
        env_policy: None,
        env: HashMap::new(),
        tty: false,
        pipe_stdin: false,
        arg0: Some("custom-arg0".to_string()),
        sandbox: Some(sandbox),
        enforce_managed_network: false,
        managed_network: None,
        network_proxy: None,
    };

    let (prepared, _) = prepare_exec_request(
        &params,
        HashMap::new(),
        Some(&runtime_paths),
        /*network_policy_decider*/ None,
        /*network_policy_audit_observer*/ None,
    )
    .await
    .expect("prepare sandboxed request");
    let prepared = prepared.into_command_request().expect("command request");
    let helper_mode = prepared
        .command
        .iter()
        .position(|arg| arg == CODEX_ARG0_EXEC_HELPER_ARG1)
        .expect("sandboxed command should invoke arg0 helper");

    assert_eq!(
        prepared.command[helper_mode..],
        [
            CODEX_ARG0_EXEC_HELPER_ARG1,
            "custom-arg0",
            "/bin/sh",
            "-c",
            "true",
        ]
    );
    #[cfg(target_os = "linux")]
    assert_eq!(prepared.arg0, Some(CODEX_LINUX_SANDBOX_ARG0.to_string()));
    #[cfg(target_os = "macos")]
    assert_eq!(prepared.arg0, None);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn managed_network_sandbox_request() -> (ExecParams, ExecServerRuntimeOptions) {
    let cwd: AbsolutePathBuf = std::env::current_dir()
        .expect("current directory")
        .try_into()
        .expect("absolute cwd");
    let cwd_uri = PathUri::from_abs_path(&cwd);
    let self_exe = std::env::current_exe().expect("current executable");
    let runtime_paths =
        ExecServerRuntimeOptions::new(self_exe.clone(), Some(self_exe)).expect("runtime paths");
    let sandbox = FileSystemSandboxContext::from_permission_profile(
        PermissionProfile::workspace_write(),
        cwd_uri.clone(),
    );
    let params = ExecParams {
        metadata: Default::default(),
        process_id: ProcessId::from("process-managed-network"),
        argv: vec!["/usr/bin/true".to_string()],
        cwd: cwd_uri,
        shell_snapshot: None,
        env_policy: None,
        env: HashMap::new(),
        tty: false,
        pipe_stdin: false,
        arg0: None,
        sandbox: Some(sandbox),
        enforce_managed_network: true,
        managed_network: None,
        network_proxy: None,
    };
    (params, runtime_paths)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn proxy_config_selects_transparent_tcp_without_executor_switch() {
    let (mut params, runtime_paths) = managed_network_sandbox_request();
    params.enforce_managed_network = false;
    let prepare = async |params: &ExecParams| {
        prepare_exec_request(
            params,
            HashMap::new(),
            Some(&runtime_paths),
            /*network_policy_decider*/ None,
            /*network_policy_audit_observer*/ None,
        )
        .await
    };
    for (toml, expected) in [
        ("enabled = true", false),
        ("enabled = true\ntransparent_tcp = true", true),
    ] {
        let network: codex_config::permissions_toml::NetworkToml = toml::from_str(toml).unwrap();
        params.network_proxy = Some(RemoteNetworkProxyLaunchConfig::new(
            RemoteNetworkProxyConfig::from_effective_config(&network.to_network_proxy_config())
                .unwrap(),
        ));
        let (prepared, proxy_handle) = prepare(&params).await.unwrap();
        let prepared = prepared.into_command_request().unwrap();
        assert_eq!(
            prepared
                .command
                .iter()
                .any(|arg| arg == "--transparent-tcp"),
            expected,
            "{toml}"
        );
        proxy_handle.unwrap().shutdown().await.unwrap();
    }
    params.network_proxy = None;
    params.managed_network = Some(ManagedNetworkSandboxContext {
        transparent_tcp: true,
        ..Default::default()
    });
    let (local, _) = prepare(&params).await.unwrap();
    let local = local.into_command_request().unwrap();
    assert!(local.command.iter().any(|arg| arg == "--transparent-tcp"));
    let remote = crate::local_process::LocalProcess::default()
        .exec(params.clone(), ProcessTelemetry::default())
        .await
        .unwrap_err();
    assert!(
        remote
            .message
            .contains("requires an executor-local managed proxy")
    );
    params.sandbox = None;
    let err = prepare(&params)
        .await
        .err()
        .expect("cannot honor capture on a native launch");
    assert!(err.message.contains("requires a managed Linux sandbox"));
}

#[cfg(target_os = "macos")]
fn seatbelt_policy_arg(command: &[String]) -> &str {
    command
        .windows(2)
        .find_map(|args| (args[0] == "-p").then_some(args[1].as_str()))
        .expect("Seatbelt policy argument")
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn sandbox_request_preserves_prepared_managed_network_policy() {
    let (mut params, runtime_paths) = managed_network_sandbox_request();
    let socket_dir = tempfile::tempdir().expect("temporary socket directory");
    let allowed_socket = socket_dir
        .path()
        .canonicalize()
        .expect("canonical socket directory")
        .join("allowed.sock")
        .to_string_lossy()
        .into_owned();
    params.managed_network = Some(ManagedNetworkSandboxContext {
        transparent_tcp: false,
        loopback_ports: vec![43123],
        allow_local_binding: false,
        allow_unix_sockets: vec![allowed_socket.clone()],
        dangerously_allow_all_unix_sockets: false,
    });

    let (prepared, _) = prepare_exec_request(
        &params,
        HashMap::new(),
        Some(&runtime_paths),
        /*network_policy_decider*/ None,
        /*network_policy_audit_observer*/ None,
    )
    .await
    .expect("prepare managed-network sandbox request");
    let prepared = prepared.into_command_request().expect("command request");
    let policy = seatbelt_policy_arg(&prepared.command);
    let unix_socket_definitions = prepared
        .command
        .iter()
        .filter(|arg| arg.starts_with("-DUNIX_SOCKET_PATH_"))
        .cloned()
        .collect::<Vec<_>>();

    assert!(policy.contains("(allow network-outbound (remote ip \"localhost:43123\"))"));
    assert!(policy.contains("(allow system-socket (socket-domain AF_UNIX))"));
    assert!(policy.contains(
        "(allow network-outbound (remote unix-socket (subpath (param \"UNIX_SOCKET_PATH_0\"))))"
    ));
    assert_eq!(
        unix_socket_definitions,
        vec![format!("-DUNIX_SOCKET_PATH_0={allowed_socket}")]
    );
    assert!(!policy.contains("(allow network-outbound (remote unix-socket))"));
    assert!(!policy.contains("(allow network-outbound)\n"));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn sandbox_request_only_allows_all_unix_sockets_when_configured() {
    let (mut params, runtime_paths) = managed_network_sandbox_request();
    params.managed_network = Some(ManagedNetworkSandboxContext {
        loopback_ports: vec![43123],
        ..ManagedNetworkSandboxContext::default()
    });

    for allow_all in [false, true] {
        params
            .managed_network
            .as_mut()
            .expect("managed network context")
            .dangerously_allow_all_unix_sockets = allow_all;
        let (prepared, _) = prepare_exec_request(
            &params,
            HashMap::new(),
            Some(&runtime_paths),
            /*network_policy_decider*/ None,
            /*network_policy_audit_observer*/ None,
        )
        .await
        .expect("prepare managed-network sandbox request");
        let prepared = prepared.into_command_request().expect("command request");
        let policy = seatbelt_policy_arg(&prepared.command);

        assert_eq!(
            (
                policy.contains("(allow system-socket (socket-domain AF_UNIX))"),
                policy.contains("(allow network-bind (local unix-socket))"),
                policy.contains("(allow network-outbound (remote unix-socket))"),
            ),
            (allow_all, allow_all, allow_all)
        );
        assert!(!policy.contains("(allow network-outbound)\n"));
        assert!(
            !prepared
                .command
                .iter()
                .any(|arg| arg.starts_with("-DUNIX_SOCKET_PATH_"))
        );
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn sandbox_request_preserves_executor_local_proxy_unix_socket_policy() {
    let (mut params, runtime_paths) = managed_network_sandbox_request();
    params.argv = ["/bin/sh", "-lc", "true"].map(str::to_owned).to_vec();
    let socket_dir = tempfile::tempdir().expect("temporary socket directory");
    let socket_root = socket_dir
        .path()
        .canonicalize()
        .expect("canonical socket directory");
    let allowed_socket = socket_root
        .join("allowed.sock")
        .to_string_lossy()
        .into_owned();
    let denied_socket = socket_root
        .join("denied.sock")
        .to_string_lossy()
        .into_owned();
    let config = NetworkProxyConfig {
        enabled: true,
        enable_socks5: false,
        unix_sockets: Some(NetworkUnixSocketPermissions {
            entries: [
                (allowed_socket.clone(), NetworkUnixSocketPermission::Allow),
                (denied_socket, NetworkUnixSocketPermission::Deny),
            ]
            .into_iter()
            .collect(),
        }),
        ..NetworkProxyConfig::default()
    };
    params.network_proxy = Some(RemoteNetworkProxyLaunchConfig::new(
        RemoteNetworkProxyConfig::from_effective_config(&config)
            .expect("supported remote proxy config"),
    ));

    let (wrapped, proxy_handle) = prepare_exec_request(
        &params,
        HashMap::new(),
        Some(&runtime_paths),
        /*network_policy_decider*/ None,
        /*network_policy_audit_observer*/ None,
    )
    .await
    .expect("prepare sandbox request with executor-local proxy");
    let capture = wrapped
        .shell_snapshot_capture_command(&params.argv, "true")
        .expect("prepared workload");
    let argv = capture
        .get_args()
        .map(|arg| arg.to_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    let policy = seatbelt_policy_arg(&argv);
    let proxy_addr: SocketAddr = capture
        .get_envs()
        .find_map(|(key, value)| (key == "HTTP_PROXY").then_some(value).flatten())
        .and_then(std::ffi::OsStr::to_str)
        .expect("HTTP proxy env")
        .strip_prefix("http://")
        .expect("HTTP proxy scheme")
        .parse()
        .expect("HTTP proxy address");
    let proxy_port = proxy_addr.port();
    assert_eq!(
        proxy_handle
            .as_ref()
            .and_then(NetworkProxyHandle::proxy)
            .expect("running executor proxy")
            .local_runtime()
            .unwrap()
            .http_addr(),
        proxy_addr
    );
    let unix_socket_definitions = argv
        .iter()
        .filter(|arg| arg.starts_with("-DUNIX_SOCKET_PATH_"))
        .cloned()
        .collect::<Vec<_>>();

    assert!(policy.contains(&format!(
        "(allow network-outbound (remote ip \"localhost:{proxy_port}\"))"
    )));
    assert!(policy.contains(
        "(allow network-outbound (remote unix-socket (subpath (param \"UNIX_SOCKET_PATH_0\"))))"
    ));
    assert_eq!(
        unix_socket_definitions,
        vec![format!("-DUNIX_SOCKET_PATH_0={allowed_socket}")]
    );
    assert!(!policy.contains("(allow network-outbound (remote unix-socket))"));
    assert!(!policy.contains("(allow network-outbound)\n"));
}

#[tokio::test]
async fn native_request_preserves_native_launch_fields() {
    let cwd: AbsolutePathBuf = std::env::current_dir()
        .expect("current directory")
        .try_into()
        .expect("absolute cwd");
    let cwd_uri = PathUri::from_abs_path(&cwd);
    let env = HashMap::from([("TEST_ENV".to_string(), "value".to_string())]);
    let params = ExecParams {
        metadata: Default::default(),
        process_id: ProcessId::from("process-1"),
        argv: vec!["echo".to_string(), "hello".to_string()],
        cwd: cwd_uri,
        shell_snapshot: None,
        env_policy: None,
        env: HashMap::new(),
        tty: false,
        pipe_stdin: false,
        arg0: Some("custom-arg0".to_string()),
        sandbox: None,
        enforce_managed_network: false,
        managed_network: None,
        network_proxy: None,
    };

    let (prepared, _) = prepare_exec_request(
        &params,
        env.clone(),
        /*runtime_paths*/ None,
        /*network_policy_decider*/ None,
        /*network_policy_audit_observer*/ None,
    )
    .await
    .expect("prepare native request");
    let prepared = prepared.into_command_request().expect("command request");

    assert_eq!(prepared.command, params.argv);
    assert_eq!(prepared.cwd, params.cwd);
    assert_eq!(prepared.env, env);
    assert_eq!(prepared.arg0, params.arg0);

    let mut legacy = params;
    legacy.enforce_managed_network = true;
    let mut runtime = ExecServerRuntimeOptions::new(
        std::env::current_exe().unwrap(),
        /*codex_linux_sandbox_exe*/ None,
    )
    .unwrap();
    runtime.tcp_upstream_proxy = Some("127.0.0.1:8088".parse().unwrap());
    let error = prepare_exec_request(
        &legacy,
        env,
        Some(&runtime),
        /*network_policy_decider*/ None,
        /*network_policy_audit_observer*/ None,
    )
    .await
    .err()
    .expect("legacy enforcement must require the mandatory upstream");
    assert!(error.message.contains("executor-local managed proxy"));
}

#[test_case(false, None, &["-c", "true"]; "unmasked")]
#[test_case(true, Some("BASH_ENV"), &["-c", "true"]; "masking_with_startup_hook")]
#[test_case(true, Some("SSH_CLIENT"), &["-c", "true"]; "masking_with_remote_shell_startup")]
#[test_case(true, None, &["-c", "-l", "true"]; "masking_with_extra_login_option")]
#[tokio::test]
async fn native_request_handles_remote_proxy_config_for_platform(
    credential_masking: bool,
    startup_env: Option<&str>,
    shell_args: &[&str],
) {
    let cwd: AbsolutePathBuf = std::env::current_dir()
        .expect("current directory")
        .try_into()
        .expect("absolute cwd");
    let mut config = NetworkProxyConfig {
        enabled: true,
        ..NetworkProxyConfig::default()
    };
    config.set_allowed_domains(vec!["allowed.example".to_string()]);
    let mut proxy_config = RemoteNetworkProxyConfig::from_effective_config(&config)
        .expect("supported remote proxy config");
    if credential_masking {
        proxy_config.enable_credential_masking(Default::default());
    }
    let params = ExecParams {
        metadata: Default::default(),
        process_id: ProcessId::from("process-remote-proxy"),
        argv: std::iter::once("/bin/bash")
            .chain(shell_args.iter().copied())
            .map(str::to_string)
            .collect(),
        cwd: PathUri::from_abs_path(&cwd),
        shell_snapshot: None,
        env_policy: None,
        env: HashMap::new(),
        tty: false,
        pipe_stdin: false,
        arg0: None,
        sandbox: None,
        enforce_managed_network: false,
        managed_network: None,
        network_proxy: Some(
            RemoteNetworkProxyLaunchConfig::new(proxy_config)
                .for_execution("remote".to_string(), "execution-1".to_string()),
        ),
    };
    let stale_proxy = "http://127.0.0.1:9".to_string();
    let mut env = HashMap::from([
        ("HTTP_PROXY".to_string(), stale_proxy.clone()),
        ("TEST_ENV".to_string(), "value".to_string()),
        ("PATH".to_string(), "/devbox/bin:/usr/bin:/bin".to_string()),
        (
            "OPENAI_API_KEY".to_string(),
            "sk-proj-executor-only-0000000000000000000000000000000000".to_string(),
        ),
        (
            PROXY_ATTRIBUTION_TOKEN_ENV_KEY.to_string(),
            "foreign-token".to_string(),
        ),
    ]);
    if let Some(key) = startup_env {
        env.insert(key.to_string(), "startup-hook".to_string());
    }

    let (wrapped, proxy_handle) = prepare_exec_request(
        &params,
        env.clone(),
        /*runtime_paths*/ None,
        /*network_policy_decider*/ None,
        /*network_policy_audit_observer*/ None,
    )
    .await
    .expect("prepare request with executor-local proxy");

    let command = wrapped.into_direct_command().expect("native command");
    assert_eq!(command.get_program(), std::ffi::OsStr::new(&params.argv[0]));
    assert_eq!(
        command.get_args().collect::<Vec<_>>(),
        params.argv[1..]
            .iter()
            .map(std::ffi::OsStr::new)
            .collect::<Vec<_>>()
    );
    let prepared_env = command
        .get_envs()
        .map(|(key, value)| (key.to_str().unwrap(), value.unwrap().to_str().unwrap()))
        .collect::<HashMap<_, _>>();
    for key in ["PATH", "OPENAI_API_KEY"].into_iter().chain(startup_env) {
        assert_eq!(
            prepared_env.get(key).copied(),
            env.get(key).map(String::as_str),
            "{key}"
        );
    }

    if cfg!(target_os = "windows") {
        assert_eq!(prepared_env.get("HTTP_PROXY"), None);
        assert_eq!(prepared_env.get("TEST_ENV"), Some(&"value"));
        assert!(proxy_handle.is_none());
        return;
    }

    let http_proxy = *prepared_env.get("HTTP_PROXY").expect("HTTP proxy env");
    assert_ne!(http_proxy, stale_proxy);
    assert!(http_proxy.starts_with("http://127.0.0.1:"));
    assert!(!prepared_env.contains_key(PROXY_ATTRIBUTION_TOKEN_ENV_KEY));
    let proxy_addr: SocketAddr = http_proxy
        .strip_prefix("http://")
        .expect("HTTP proxy scheme")
        .parse()
        .expect("HTTP proxy address");
    let mut stream = tokio::net::TcpStream::connect(proxy_addr)
        .await
        .expect("connect to executor proxy");
    stream
        .write_all(b"CONNECT blocked.example:443 HTTP/1.1\r\nHost: blocked.example:443\r\n\r\n")
        .await
        .expect("write CONNECT request");
    let mut response = [0_u8; 256];
    let response_len = timeout(Duration::from_secs(2), stream.read(&mut response))
        .await
        .expect("proxy response timeout")
        .expect("read proxy response");
    assert!(String::from_utf8_lossy(&response[..response_len]).starts_with("HTTP/1.1 403"));
}

#[cfg(not(target_os = "windows"))]
#[tokio::test]
async fn disabled_remote_proxy_config_is_rejected_before_exporting_ports() {
    let cwd: AbsolutePathBuf = std::env::current_dir()
        .expect("current directory")
        .try_into()
        .expect("absolute cwd");
    let mut proxy_config =
        RemoteNetworkProxyConfig::from_effective_config(&NetworkProxyConfig::default())
            .expect("serializable disabled proxy config");
    proxy_config.enable_credential_masking(Default::default());
    let params = ExecParams {
        metadata: Default::default(),
        process_id: ProcessId::from("process-disabled-remote-proxy"),
        argv: vec![
            "/bin/bash".to_string(),
            "-lc".to_string(),
            "true".to_string(),
        ],
        cwd: PathUri::from_abs_path(&cwd),
        shell_snapshot: None,
        env_policy: None,
        env: HashMap::new(),
        tty: false,
        pipe_stdin: false,
        arg0: None,
        sandbox: None,
        enforce_managed_network: false,
        managed_network: None,
        network_proxy: Some(RemoteNetworkProxyLaunchConfig::new(proxy_config)),
    };

    let error = prepare_exec_request(
        &params,
        HashMap::new(),
        /*runtime_paths*/ None,
        /*network_policy_decider*/ None,
        /*network_policy_audit_observer*/ None,
    )
    .await
    .err()
    .expect("disabled executor proxy launch must fail closed");

    assert_eq!(error.code, -32602);
    assert!(
        error
            .message
            .contains("executor-local network proxy launch requires an enabled proxy")
    );
}

#[cfg(windows)]
#[test_case(WindowsSandboxLevel::RestrictedToken ; "unelevated is rejected")]
#[test_case(WindowsSandboxLevel::Elevated ; "elevated is accepted")]
#[tokio::test]
async fn managed_network_honors_windows_sandbox_level(windows_sandbox_level: WindowsSandboxLevel) {
    let cwd: AbsolutePathBuf = std::env::current_dir()
        .expect("current directory")
        .try_into()
        .expect("absolute cwd");
    let cwd_uri = PathUri::from_abs_path(&cwd);
    let self_exe = std::env::current_exe().expect("current executable");
    let runtime_paths = ExecServerRuntimeOptions::new(self_exe, None).expect("runtime paths");
    let permissions = PermissionProfile::read_only();
    let mut sandbox =
        FileSystemSandboxContext::from_permission_profile(permissions.clone(), cwd_uri.clone());
    sandbox.windows_sandbox_selection = windows_sandbox_level.into();
    sandbox.windows_sandbox_proxy_settings_mode =
        Some(codex_sandboxing::WindowsSandboxProxySettingsMode::Preserve);
    let proxy_config = RemoteNetworkProxyConfig::from_effective_config(&NetworkProxyConfig {
        enabled: true,
        enable_socks5: false,
        ..NetworkProxyConfig::default()
    })
    .expect("supported remote proxy config");
    let params = ExecParams {
        metadata: Default::default(),
        process_id: ProcessId::from("process-managed-network"),
        argv: vec!["cmd.exe".to_string(), "/c".to_string(), "exit".to_string()],
        cwd: cwd_uri,
        shell_snapshot: None,
        env_policy: None,
        env: HashMap::new(),
        tty: false,
        pipe_stdin: false,
        arg0: None,
        sandbox: Some(sandbox),
        enforce_managed_network: true,
        managed_network: None,
        network_proxy: Some(RemoteNetworkProxyLaunchConfig::new(proxy_config)),
    };

    let prepared = prepare_exec_request(
        &params,
        HashMap::new(),
        Some(&runtime_paths),
        /*network_policy_decider*/ None,
        /*network_policy_audit_observer*/ None,
    )
    .await;

    if windows_sandbox_level == WindowsSandboxLevel::RestrictedToken {
        let error = prepared
            .err()
            .expect("managed networking must reject an unelevated Windows sandbox");
        assert_eq!(error.code, -32602);
        assert!(
            error
                .message
                .contains("managed networking requires the elevated Windows sandbox backend")
        );
        return;
    }

    let (prepared, _proxy_handle) = prepared.expect("prepared Windows sandbox");
    assert_eq!(
        prepared
            .into_command_request()
            .expect_err("the token must be applied during spawn")
            .kind(),
        std::io::ErrorKind::Unsupported
    );
}
