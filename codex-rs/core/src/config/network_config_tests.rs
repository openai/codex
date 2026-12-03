//! Network policy projection, proxy startup and managed credential settings.

use super::*;
use crate::config::Config;
use crate::config::ConfigBuilder;
use crate::config::ConfigOverrides;
use crate::config::resolve_bootstrap_auth_route_config;
use crate::config::resolve_bootstrap_http_client_factory;
use crate::config::resolve_bootstrap_respect_system_proxy;
use codex_config::CONFIG_TOML_FILE;
use codex_config::FeatureRequirementsToml;
use codex_config::LoaderOverrides;
use codex_config::RequirementSource;
use codex_config::Sourced;
use codex_config::config_toml::ConfigToml;
use codex_config::loader::project_trust_key;
use codex_config::permissions_toml::FilesystemPermissionToml;
use codex_config::permissions_toml::FilesystemPermissionsToml;
use codex_config::permissions_toml::NetworkDomainPermissionToml;
use codex_config::permissions_toml::NetworkDomainPermissionsToml;
use codex_config::permissions_toml::NetworkMitmActionToml;
use codex_config::permissions_toml::NetworkMitmHookToml;
use codex_config::permissions_toml::NetworkMitmToml;
use codex_config::permissions_toml::NetworkToml;
use codex_config::permissions_toml::PermissionProfileToml;
use codex_config::permissions_toml::PermissionsToml;
use codex_config::test_support::CloudConfigBundleFixture;
use codex_config::types::SandboxWorkspaceWrite;
use codex_config::types::WindowsSandboxModeToml;
use codex_config::types::WindowsToml;
use codex_features::Feature;
use codex_network_proxy::NetworkMode;
use codex_network_proxy::NetworkProxyConstraints;
use codex_network_proxy::build_config_state;
use codex_network_proxy::environment_policy_from_config;
use codex_protocol::config_types::SandboxMode;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_WORKSPACE;
use codex_protocol::models::ManagedFileSystemPermissions;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_utils_path_uri::Platform;
use core_test_support::TempDirExt;
use indexmap::IndexMap;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::collections::HashMap;
use tempfile::TempDir;
use tempfile::tempdir;
use toml::Value as TomlValue;

#[test]
fn environment_policy_presence_keeps_selected_and_managed_denials() {
    let mut configured_proxy = NetworkProxyConfig::default();
    configured_proxy.set_denied_domains(vec!["blocked.example".to_string()]);
    let expected = environment_policy_from_config(
        &configured_proxy,
        /*managed_allowed_domains_only*/ false,
    );
    for (has_selected_policy, requirements, has_policy) in [
        (false, None, false),
        (true, None, true),
        (
            false,
            Some(NetworkConstraints {
                enabled: Some(false),
                ..Default::default()
            }),
            true,
        ),
    ] {
        let actual = PreparedNetworkConfig {
            configured_proxy: configured_proxy.clone(),
        }
        .build_environment_policy(
            requirements.map(|value| Sourced::new(value, RequirementSource::Unknown)),
            &PermissionProfile::read_only(),
            has_selected_policy,
        )
        .unwrap();
        assert_eq!(actual, has_policy.then(|| expected.clone()));
    }
}

#[test]
fn attachment_projection_preserves_policy_and_drops_listener_addresses() {
    for executor_os in [
        Platform::Linux,
        Platform::Macos,
        Platform::Windows,
        Platform::Unknown,
    ] {
        for (raw, windows_only) in [
            ("", false),
            (
                r#"
enabled = false
allow_upstream_proxy = false
dangerously_allow_all_unix_sockets = false
allow_local_binding = false
[domains]
'allowed.example' = 'allow'
'blocked.example' = 'deny'
[unix_sockets]
'/tmp/allowed.sock' = 'allow'
'/tmp/blocked.sock' = 'deny'
'relative.sock' = 'deny'
'~/blocked.sock' = 'deny'
'C:\blocked.sock' = 'deny'
"#,
                false,
            ),
            (
                r#"[unix_sockets]
'C:\allowed.sock' = 'allow'
'\\server\share\allowed.sock' = 'allow'
"#,
                true,
            ),
        ] {
            let expected: NetworkToml = toml::from_str(raw).unwrap();
            let accepted =
                !windows_only || matches!(executor_os, Platform::Windows | Platform::Unknown);
            assert_eq!(
                build_config_state(
                    expected.to_network_proxy_config(),
                    NetworkProxyConstraints::default(),
                    executor_os,
                )
                .is_ok(),
                accepted,
                "native validation: {executor_os:?}, {raw}"
            );
            assert_eq!(
                validate_environment_network_policy(
                    &environment_policy_from_config(
                        &expected.to_network_proxy_config(),
                        /*managed_allowed_domains_only*/ false,
                    ),
                    &PermissionProfile::read_only(),
                    executor_os,
                )
                .is_ok(),
                accepted,
                "environment validation: {executor_os:?}, {raw}"
            );
            let network = NetworkToml {
                proxy_url: Some("not a listener URL".to_string()),
                socks_url: Some("socks5://127.0.0.1:1080".to_string()),
                ..expected.clone()
            };
            assert_eq!(
                project_environment_profile_network(Some(network)),
                Ok(Some(expected)),
                "projection: {executor_os:?}, {raw}"
            );
        }
        assert_eq!(
            project_environment_profile_network(/*network*/ None),
            Ok(None)
        );
    }
}

#[test]
fn attachment_projection_rejects_unsupported_restrictions_and_defers_policy_validation() {
    for raw in [
        "mode = 'full'",
        "mode = 'limited'",
        r#"
[mitm.actions.redact]
strip_request_headers = ['Authorization']
[mitm.hooks.api]
host = 'api.example'
methods = ['GET']
path_prefixes = ['/']
action = ['redact']
"#,
    ] {
        let network: NetworkToml = toml::from_str(raw).unwrap();
        assert_eq!(
            project_environment_profile_network(Some(network)),
            Err(EnvironmentNetworkConfigError),
            "{raw}"
        );
    }

    for raw in [
        "[unix_sockets]\n'relative.sock' = 'allow'",
        "[unix_sockets]\n'~/allowed.sock' = 'allow'",
        "[unix_sockets]\n\"/tmp/\\u0000allowed.sock\" = 'allow'",
        "[domains]\n'api[12].example' = 'allow'",
    ] {
        let network: NetworkToml = toml::from_str(raw).unwrap();
        let projected = project_environment_profile_network(Some(network.clone()))
            .unwrap()
            .unwrap();
        assert_eq!(projected, network);
        let configured_proxy = projected.to_network_proxy_config();
        assert!(
            PreparedNetworkConfig {
                configured_proxy: configured_proxy.clone()
            }
            .build(/*requirements*/ None, &PermissionProfile::read_only())
            .expect("a disabled unmanaged profile can load unused selectors")
            .is_none()
        );
        let policy = environment_policy_from_config(
            &configured_proxy,
            /*managed_allowed_domains_only*/ false,
        );
        assert_eq!(
            validate_environment_network_policy(
                &policy,
                &PermissionProfile::read_only(),
                Platform::Unknown,
            ),
            Err(EnvironmentNetworkConfigError),
            "{raw}"
        );

        // Managed requirements replace the invalid Allow entries before validation.
        let policy = PreparedNetworkConfig { configured_proxy }
            .build_environment_policy(
                Some(Sourced::new(
                    NetworkConstraints {
                        enabled: Some(true),
                        managed_allowed_domains_only: Some(true),
                        unix_sockets: Some(Default::default()),
                        ..Default::default()
                    },
                    RequirementSource::Unknown,
                )),
                &PermissionProfile::read_only(),
                /*has_selected_policy*/ true,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            policy,
            environment_policy_from_config(
                &NetworkProxyConfig {
                    enabled: true,
                    unix_sockets: Some(Default::default()),
                    ..Default::default()
                },
                /*managed_allowed_domains_only*/ true,
            )
        );
        assert_eq!(
            validate_environment_network_policy(
                &policy,
                &PermissionProfile::read_only(),
                Platform::Unknown,
            ),
            Ok(()),
            "{raw}"
        );
    }
}

#[test]
fn permissions_profile_network_to_proxy_config_preserves_mitm_hooks() {
    let network = NetworkToml {
        mode: Some(NetworkMode::Full),
        mitm: Some(NetworkMitmToml {
            version: None,
            hooks: Some(IndexMap::from([(
                "github_write".to_string(),
                NetworkMitmHookToml {
                    schemes: Vec::new(),
                    ports: Vec::new(),
                    host: "api.github.com".to_string(),
                    methods: vec!["POST".to_string()],
                    path_prefixes: vec!["/repos/openai/".to_string()],
                    action: vec!["strip_auth".to_string()],
                    ..NetworkMitmHookToml::default()
                },
            )])),
            actions: Some(IndexMap::from([(
                "strip_auth".to_string(),
                NetworkMitmActionToml {
                    body_secret_substitution: None,
                    aws_sigv4: None,
                    strip_request_headers: vec!["authorization".to_string()],
                    inject_request_headers: Vec::new(),
                },
            )])),
        }),
        ..NetworkToml::default()
    };

    let config = network.to_network_proxy_config();

    assert_eq!(config.mode, NetworkMode::Full);
    assert!(config.mitm);
    assert_eq!(config.mitm_hooks.len(), 1);
    assert_eq!(config.mitm_hooks[0].host, "api.github.com");
    assert_eq!(
        config.mitm_hooks[0].matcher.methods,
        vec!["POST".to_string()]
    );
    assert_eq!(
        config.mitm_hooks[0].actions.strip_request_headers,
        vec!["authorization".to_string()]
    );
}

#[test]
fn permissions_profile_network_to_proxy_config_preserves_mitm_hook_declaration_order() {
    let toml = r#"
default_permissions = "workspace"

[permissions.workspace.network.mitm.actions.noop]
strip_request_headers = ["authorization"]

[permissions.workspace.network.mitm.hooks.z_first]
host = "api.github.com"
methods = ["POST"]
path_prefixes = ["/repos/openai/"]
action = ["noop"]

[permissions.workspace.network.mitm.hooks.a_second]
host = "api.github.com"
methods = ["POST"]
path_prefixes = ["/repos/"]
action = ["noop"]
"#;
    let cfg: ConfigToml = toml::from_str(toml).expect("permissions profile should deserialize");
    let permissions = cfg.permissions.expect("permissions should deserialize");
    let network = permissions
        .entries
        .get("workspace")
        .expect("workspace profile should exist")
        .network
        .as_ref()
        .expect("network profile should exist");

    let config = network.to_network_proxy_config();

    assert_eq!(config.mitm_hooks.len(), 2);
    assert_eq!(
        config.mitm_hooks[0].matcher.path_prefixes,
        vec!["/repos/openai/".to_string()]
    );
    assert_eq!(
        config.mitm_hooks[1].matcher.path_prefixes,
        vec!["/repos/".to_string()]
    );
}

#[tokio::test]
async fn permissions_profiles_proxy_policy_does_not_start_managed_network_proxy_without_feature()
-> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let cwd = TempDir::new()?;
    std::fs::write(cwd.path().join(".git"), "gitdir: nowhere")?;

    let config = Config::load_from_base_config_with_overrides(
        ConfigToml {
            default_permissions: Some("dev".to_string()),
            permissions: Some(PermissionsToml {
                entries: BTreeMap::from([(
                    "dev".to_string(),
                    PermissionProfileToml {
                        credentials: None,
                        description: None,
                        extends: None,
                        workspace_roots: None,
                        filesystem: Some(FilesystemPermissionsToml {
                            glob_scan_max_depth: None,
                            entries: BTreeMap::from([(
                                ":minimal".to_string(),
                                FilesystemPermissionToml::Access(FileSystemAccessMode::Read),
                            )]),
                        }),
                        network: Some(NetworkToml {
                            enabled: Some(true),
                            ..Default::default()
                        }),
                    },
                )]),
            }),
            ..Default::default()
        },
        ConfigOverrides {
            cwd: Some(cwd.path().to_path_buf()),
            ..Default::default()
        },
        codex_home.abs(),
    )
    .await?;
    assert_eq!(
        config.permissions.network_sandbox_policy(),
        NetworkSandboxPolicy::Enabled
    );
    assert!(
        config.permissions.network.is_none(),
        "bare profile network.enabled should not start the managed network proxy"
    );
    Ok(())
}

#[tokio::test]
async fn permissions_profiles_proxy_policy_starts_managed_network_proxy() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let cwd = TempDir::new()?;
    std::fs::write(cwd.path().join(".git"), "gitdir: nowhere")?;

    let config = Config::load_from_base_config_with_overrides(
        ConfigToml {
            default_permissions: Some("dev".to_string()),
            permissions: Some(PermissionsToml {
                entries: BTreeMap::from([(
                    "dev".to_string(),
                    PermissionProfileToml {
                        credentials: None,
                        description: None,
                        extends: None,
                        workspace_roots: None,
                        filesystem: Some(FilesystemPermissionsToml {
                            glob_scan_max_depth: None,
                            entries: BTreeMap::from([(
                                ":minimal".to_string(),
                                FilesystemPermissionToml::Access(FileSystemAccessMode::Read),
                            )]),
                        }),
                        network: Some(NetworkToml {
                            enabled: Some(true),
                            proxy_url: Some("http://127.0.0.1:43128".to_string()),
                            enable_socks5: Some(false),
                            ..Default::default()
                        }),
                    },
                )]),
            }),
            ..Default::default()
        },
        ConfigOverrides {
            cwd: Some(cwd.path().to_path_buf()),
            ..Default::default()
        },
        codex_home.abs(),
    )
    .await?;
    assert_eq!(
        config.permissions.network_sandbox_policy(),
        NetworkSandboxPolicy::Enabled
    );
    assert!(
        config.permissions.network.is_none(),
        "profile proxy policy should not start the managed network proxy without the feature"
    );
    Ok(())
}

#[tokio::test]
async fn network_proxy_feature_is_no_op_without_sandbox_network() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let cwd = TempDir::new()?;
    let config = Config::load_from_base_config_with_overrides(
        ConfigToml {
            features: Some(toml::from_str("network_proxy = true").expect("valid features")),
            ..Default::default()
        },
        ConfigOverrides {
            cwd: Some(cwd.path().to_path_buf()),
            ..Default::default()
        },
        codex_home.abs(),
    )
    .await?;

    assert_eq!(
        config.permissions.network_sandbox_policy(),
        NetworkSandboxPolicy::Restricted
    );
    assert!(
        config.permissions.network.is_none(),
        "network_proxy should not start the managed network proxy while network access is off"
    );
    Ok(())
}

#[tokio::test]
async fn network_proxy_feature_matrix_preserves_sandbox_network_semantics() -> std::io::Result<()> {
    #[derive(Clone, Copy)]
    enum Surface {
        PermissionProfile,
        LegacyWorkspaceWrite,
    }

    struct Case {
        name: &'static str,
        surface: Surface,
        network_enabled: bool,
        proxy_enabled: bool,
        expected_network_policy: NetworkSandboxPolicy,
    }

    let cases = [
        Case {
            name: "permission profile network disabled without proxy",
            surface: Surface::PermissionProfile,
            network_enabled: false,
            proxy_enabled: false,
            expected_network_policy: NetworkSandboxPolicy::Restricted,
        },
        Case {
            name: "permission profile network disabled with proxy",
            surface: Surface::PermissionProfile,
            network_enabled: false,
            proxy_enabled: true,
            expected_network_policy: NetworkSandboxPolicy::Restricted,
        },
        Case {
            name: "permission profile network enabled without proxy",
            surface: Surface::PermissionProfile,
            network_enabled: true,
            proxy_enabled: false,
            expected_network_policy: NetworkSandboxPolicy::Enabled,
        },
        Case {
            name: "permission profile network enabled with proxy",
            surface: Surface::PermissionProfile,
            network_enabled: true,
            proxy_enabled: true,
            expected_network_policy: NetworkSandboxPolicy::Enabled,
        },
        Case {
            name: "legacy workspace write network disabled without proxy",
            surface: Surface::LegacyWorkspaceWrite,
            network_enabled: false,
            proxy_enabled: false,
            expected_network_policy: NetworkSandboxPolicy::Restricted,
        },
        Case {
            name: "legacy workspace write network disabled with proxy",
            surface: Surface::LegacyWorkspaceWrite,
            network_enabled: false,
            proxy_enabled: true,
            expected_network_policy: NetworkSandboxPolicy::Restricted,
        },
        Case {
            name: "legacy workspace write network enabled without proxy",
            surface: Surface::LegacyWorkspaceWrite,
            network_enabled: true,
            proxy_enabled: false,
            expected_network_policy: NetworkSandboxPolicy::Enabled,
        },
        Case {
            name: "legacy workspace write network enabled with proxy",
            surface: Surface::LegacyWorkspaceWrite,
            network_enabled: true,
            proxy_enabled: true,
            expected_network_policy: NetworkSandboxPolicy::Enabled,
        },
    ];

    for case in cases {
        let codex_home = TempDir::new()?;
        let cwd = TempDir::new()?;
        std::fs::write(cwd.path().join(".git"), "gitdir: nowhere")?;
        let features = case
            .proxy_enabled
            .then(|| toml::from_str("network_proxy = true").expect("valid features"));
        let base_config = match case.surface {
            Surface::PermissionProfile => ConfigToml {
                default_permissions: Some("dev".to_string()),
                permissions: Some(PermissionsToml {
                    entries: BTreeMap::from([(
                        "dev".to_string(),
                        PermissionProfileToml {
                            credentials: None,
                            description: None,
                            extends: None,
                            workspace_roots: None,
                            filesystem: Some(FilesystemPermissionsToml {
                                glob_scan_max_depth: None,
                                entries: BTreeMap::from([(
                                    ":minimal".to_string(),
                                    FilesystemPermissionToml::Access(FileSystemAccessMode::Read),
                                )]),
                            }),
                            network: Some(NetworkToml {
                                enabled: Some(case.network_enabled),
                                ..Default::default()
                            }),
                        },
                    )]),
                }),
                features,
                ..Default::default()
            },
            Surface::LegacyWorkspaceWrite => ConfigToml {
                sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                sandbox_workspace_write: Some(SandboxWorkspaceWrite {
                    network_access: case.network_enabled,
                    ..Default::default()
                }),
                windows: Some(WindowsToml {
                    sandbox: Some(WindowsSandboxModeToml::Elevated),
                    ..Default::default()
                }),
                features,
                ..Default::default()
            },
        };
        let config = Config::load_from_base_config_with_overrides(
            base_config,
            ConfigOverrides {
                cwd: Some(cwd.path().to_path_buf()),
                ..Default::default()
            },
            codex_home.abs(),
        )
        .await?;

        assert_eq!(
            config.permissions.network_sandbox_policy(),
            case.expected_network_policy,
            "{}",
            case.name
        );
        assert_eq!(
            config.permissions.network.is_some(),
            case.network_enabled && case.proxy_enabled,
            "{}",
            case.name
        );
    }

    Ok(())
}

#[tokio::test]
async fn network_proxy_cli_overrides_merge_toggle_with_proxy_config() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let cwd = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"
sandbox_mode = "workspace-write"

[sandbox_workspace_write]
network_access = true

[windows]
sandbox = "elevated"
"#,
    )?;
    let config = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home.path().to_path_buf())
        .cli_overrides(vec![
            (
                "features.network_proxy.enabled".to_string(),
                toml::Value::Boolean(true),
            ),
            (
                "features.network_proxy.enable_socks5".to_string(),
                toml::Value::Boolean(false),
            ),
        ])
        .harness_overrides(ConfigOverrides {
            cwd: Some(cwd.path().to_path_buf()),
            ..Default::default()
        })
        .build()
        .await?;

    assert_eq!(
        config.permissions.network_sandbox_policy(),
        NetworkSandboxPolicy::Enabled
    );
    let network = config
        .permissions
        .network
        .as_ref()
        .expect("network_proxy should start the managed network proxy");
    assert_eq!(network.proxy_host_and_port(), "127.0.0.1:3128");
    assert!(!network.socks_enabled());
    Ok(())
}

#[tokio::test]
async fn respect_system_proxy_feature_resolves_enabled() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let config = Config::load_from_base_config_with_overrides(
        ConfigToml {
            features: Some(
                toml::from_str(
                    r#"
respect_system_proxy = true
"#,
                )
                .expect("valid features"),
            ),
            ..Default::default()
        },
        ConfigOverrides::default(),
        codex_home.abs(),
    )
    .await?;

    assert!(config.respect_system_proxy);
    assert_eq!(
        config.http_client_factory().outbound_proxy_policy(),
        codex_http_client::OutboundProxyPolicy::RespectSystemProxy
    );
    assert_eq!(
        config
            .auth_route_config()
            .http_client_factory()
            .outbound_proxy_policy(),
        codex_http_client::OutboundProxyPolicy::RespectSystemProxy
    );
    assert_eq!(
        config
            .plugins_config_input()
            .remote_plugin_service_config(/*runtime_auth*/ None),
        codex_core_plugins::remote::RemotePluginServiceConfig::new(
            config.chatgpt_base_url,
            codex_http_client::HttpClientFactory::new(
                codex_http_client::OutboundProxyPolicy::RespectSystemProxy,
            ),
            /*product_sku*/ None,
        )
    );
    Ok(())
}

#[test]
fn bootstrap_respect_system_proxy_honors_feature_requirements() -> std::io::Result<()> {
    let configured = ConfigToml {
        features: Some(
            toml::from_str(
                r#"
respect_system_proxy = true
"#,
            )
            .expect("valid features"),
        ),
        ..Default::default()
    };
    let disabled = Sourced::new(
        FeatureRequirementsToml {
            entries: BTreeMap::from([("respect_system_proxy".to_string(), false)]),
            ..Default::default()
        },
        RequirementSource::Unknown,
    );
    assert!(!resolve_bootstrap_respect_system_proxy(
        &configured,
        Some(&disabled)
    )?);
    assert_eq!(
        resolve_bootstrap_auth_route_config(&configured, Some(&disabled))?
            .http_client_factory()
            .outbound_proxy_policy(),
        codex_http_client::OutboundProxyPolicy::ReqwestDefault
    );
    assert!(
        resolve_bootstrap_http_client_factory(&configured, Some(&disabled))?
            .allows_system_proxy_fallback()
    );

    let configured = ConfigToml::default();
    let enabled = Sourced::new(
        FeatureRequirementsToml {
            entries: BTreeMap::from([("respect_system_proxy".to_string(), true)]),
            ..Default::default()
        },
        RequirementSource::Unknown,
    );
    assert!(resolve_bootstrap_respect_system_proxy(
        &configured,
        Some(&enabled)
    )?);
    assert_eq!(
        resolve_bootstrap_auth_route_config(&configured, Some(&enabled))?
            .http_client_factory()
            .outbound_proxy_policy(),
        codex_http_client::OutboundProxyPolicy::RespectSystemProxy
    );
    assert!(
        !resolve_bootstrap_http_client_factory(&configured, Some(&enabled))?
            .allows_system_proxy_fallback()
    );
    assert!(
        resolve_bootstrap_http_client_factory(&configured, /*feature_requirements*/ None)?
            .allows_system_proxy_fallback()
    );
    Ok(())
}

#[tokio::test]
async fn system_proxy_fallback_config_matches_bootstrap() -> std::io::Result<()> {
    for (features, expected_fallback, expected_policy) in [
        (
            "",
            true,
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
        (
            "respect_system_proxy = false",
            true,
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
        (
            "system_proxy_fallback = false",
            false,
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
        (
            "respect_system_proxy = true",
            false,
            codex_http_client::OutboundProxyPolicy::RespectSystemProxy,
        ),
        (
            "respect_system_proxy = true\nsystem_proxy_fallback = false",
            false,
            codex_http_client::OutboundProxyPolicy::RespectSystemProxy,
        ),
    ] {
        let codex_home = TempDir::new()?;
        std::fs::write(
            codex_home.path().join(CONFIG_TOML_FILE),
            format!("[features]\n{features}\n"),
        )?;
        let config = ConfigBuilder::without_managed_config_for_tests()
            .codex_home(codex_home.path().to_path_buf())
            .build()
            .await?;
        let bootstrap = ConfigToml {
            features: Some(toml::from_str(features).expect("valid feature configuration")),
            ..Default::default()
        };
        let factory =
            resolve_bootstrap_http_client_factory(&bootstrap, /*feature_requirements*/ None)?;
        assert_eq!(
            factory.allows_system_proxy_fallback(),
            expected_fallback,
            "{features}"
        );
        assert_eq!(
            factory.outbound_proxy_policy(),
            expected_policy,
            "{features}"
        );
        assert_eq!(config.http_client_factory(), factory, "{features}");
        assert_eq!(
            config.auth_route_config().http_client_factory(),
            &factory,
            "{features}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn system_proxy_fallback_honors_feature_requirements() -> std::io::Result<()> {
    for (configured, required) in [(true, false), (false, true)] {
        let cfg = ConfigToml {
            features: Some(
                toml::from_str(&format!("system_proxy_fallback = {configured}"))
                    .expect("valid features"),
            ),
            ..Default::default()
        };
        let requirements = Sourced::new(
            FeatureRequirementsToml {
                entries: BTreeMap::from([("system_proxy_fallback".to_string(), required)]),
                ..Default::default()
            },
            RequirementSource::Unknown,
        );
        let bootstrap = resolve_bootstrap_http_client_factory(&cfg, Some(&requirements))?;
        assert_eq!(bootstrap.allows_system_proxy_fallback(), required);
        let codex_home = TempDir::new()?;
        std::fs::write(
            codex_home.path().join(CONFIG_TOML_FILE),
            format!("[features]\nsystem_proxy_fallback = {configured}\n"),
        )?;
        let config = ConfigBuilder::without_managed_config_for_tests()
            .codex_home(codex_home.path().to_path_buf())
            .cloud_config_bundle(
                CloudConfigBundleFixture::loader_with_enterprise_requirement(format!(
                    "[features]\nsystem_proxy_fallback = {required}\n"
                )),
            )
            .build()
            .await?;
        assert_eq!(config.http_client_factory(), bootstrap);
    }
    Ok(())
}

#[tokio::test]
async fn respect_system_proxy_cli_override_enables_feature() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join(CONFIG_TOML_FILE),
        r#"
[features]
respect_system_proxy = false
"#,
    )?;

    let config = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home.path().to_path_buf())
        .cli_overrides(vec![(
            "features.respect_system_proxy".to_string(),
            toml::Value::Boolean(true),
        )])
        .build()
        .await?;

    assert!(config.respect_system_proxy);
    Ok(())
}

#[tokio::test]
async fn experimental_network_requirements_enable_proxy_without_feature() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let config = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .cloud_config_bundle(
            CloudConfigBundleFixture::loader_with_enterprise_requirement(
                r#"
[experimental_network]
enabled = true
"#,
            ),
        )
        .build()
        .await?;

    assert!(!config.features.enabled(Feature::NetworkProxy));
    assert!(config.managed_network_requirements_enabled());
    assert!(
        config
            .permissions
            .network
            .as_ref()
            .expect("experimental_network should configure the managed proxy")
            .enabled()
    );
    Ok(())
}

#[tokio::test]
async fn managed_network_requirements_ignore_disabled_proxy_feature_config() -> std::io::Result<()>
{
    let feature_config = r#"
[features.network_proxy]
enabled = true
dangerously_allow_all_unix_sockets = true
allow_local_binding = true
domains = { "unmanaged.example" = "allow" }
unix_sockets = { "/tmp/unmanaged.sock" = "allow" }
"#;
    let requirements = r#"
default_permissions = "managed-primary"

[features]
network_proxy = false

[allowed_permission_profiles]
managed-primary = true
managed-secondary = true

[permissions.network]
enabled = true
allow_upstream_proxy = false
domains = { "shared.example" = "allow", "blocked.example" = "deny" }

[permissions.managed-primary]
extends = ":workspace"

[permissions.managed-primary.network]
enabled = true
proxy_url = "http://127.0.0.1:43128"
dangerously_allow_all_unix_sockets = false
domains = { "primary.example" = "allow" }
unix_sockets = { "/tmp/primary.sock" = "allow" }

[permissions.managed-secondary]
extends = "managed-primary"

[permissions.managed-secondary.network]
proxy_url = "http://127.0.0.1:43129"
"#;
    let mut baseline: Option<(NetworkProxySpec, NetworkProxySpec)> = None;

    for source in ["baseline", "user", "trusted project"] {
        let codex_home = TempDir::new()?;
        let workspace = TempDir::new()?;
        let workspace_key = TomlValue::String(project_trust_key(workspace.path()));
        let user_features = if source == "user" { feature_config } else { "" };
        std::fs::write(
            codex_home.path().join(CONFIG_TOML_FILE),
            format!(
                r#"
[projects.{workspace_key}]
trust_level = "trusted"
{user_features}
"#
            ),
        )?;
        if source == "trusted project" {
            let project_config_dir = workspace.path().join(".codex");
            std::fs::create_dir_all(&project_config_dir)?;
            std::fs::write(project_config_dir.join(CONFIG_TOML_FILE), feature_config)?;
        }

        let config = ConfigBuilder::without_managed_config_for_tests()
            .codex_home(codex_home.path().to_path_buf())
            .harness_overrides(ConfigOverrides {
                cwd: Some(workspace.path().to_path_buf()),
                ..Default::default()
            })
            .cloud_config_bundle(
                CloudConfigBundleFixture::loader_with_enterprise_requirement(requirements),
            )
            .build()
            .await?;

        assert!(!config.features.enabled(Feature::NetworkProxy), "{source}");
        assert!(config.managed_network_requirements_enabled(), "{source}");
        let active_profile = config
            .permissions
            .active_permission_profile()
            .expect("managed profile should be active");
        let initial = config
            .permissions
            .network
            .as_ref()
            .expect("shared requirements should enable the proxy");
        let mut selected_profile = active_profile;
        selected_profile.id = "managed-secondary".to_string();
        let reselected = config
            .network_proxy_spec_for_active_permission_profile(
                &selected_profile,
                config.permissions.permission_profile(),
            )?
            .expect("reselected managed profile should retain the proxy");

        if let Some((baseline_initial, baseline_reselected)) = &baseline {
            assert_eq!(initial, baseline_initial, "{source} initial");
            assert_eq!(&reselected, baseline_reselected, "{source} reselected");
        } else {
            assert!(initial.enabled());
            assert!(reselected.enabled());
            assert_eq!(initial.proxy_host_and_port(), "127.0.0.1:43128");
            assert_eq!(reselected.proxy_host_and_port(), "127.0.0.1:43129");
            baseline = Some((initial.clone(), reselected));
        }
    }
    Ok(())
}

#[tokio::test]
async fn network_proxy_feature_uses_profile_network_proxy_settings() -> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let cwd = TempDir::new()?;
    let config = Config::load_from_base_config_with_overrides(
        ConfigToml {
            features: Some(toml::from_str("network_proxy = true").expect("valid features")),
            default_permissions: Some("dev".to_string()),
            permissions: Some(PermissionsToml {
                entries: BTreeMap::from([(
                    "dev".to_string(),
                    PermissionProfileToml {
                        credentials: None,
                        description: None,
                        extends: None,
                        workspace_roots: None,
                        filesystem: Some(FilesystemPermissionsToml {
                            glob_scan_max_depth: None,
                            entries: BTreeMap::from([(
                                ":minimal".to_string(),
                                FilesystemPermissionToml::Access(FileSystemAccessMode::Read),
                            )]),
                        }),
                        network: Some(NetworkToml {
                            enabled: Some(true),
                            proxy_url: Some("http://127.0.0.1:43128".to_string()),
                            enable_socks5: Some(false),
                            ..Default::default()
                        }),
                    },
                )]),
            }),
            ..Default::default()
        },
        ConfigOverrides {
            cwd: Some(cwd.path().to_path_buf()),
            ..Default::default()
        },
        codex_home.abs(),
    )
    .await?;

    assert_eq!(
        config.permissions.network_sandbox_policy(),
        NetworkSandboxPolicy::Enabled
    );
    let network = config
        .permissions
        .network
        .as_ref()
        .expect("network_proxy should start the managed network proxy");
    assert_eq!(network.proxy_host_and_port(), "127.0.0.1:43128");
    assert!(!network.socks_enabled());
    Ok(())
}

#[tokio::test]
async fn disabled_network_proxy_feature_does_not_start_profile_proxy_policy() -> std::io::Result<()>
{
    let codex_home = TempDir::new()?;
    let cwd = TempDir::new()?;
    let config = Config::load_from_base_config_with_overrides(
        ConfigToml {
            features: Some(
                toml::from_str(
                    r#"
[network_proxy]
enabled = false
"#,
                )
                .expect("valid features"),
            ),
            default_permissions: Some("dev".to_string()),
            permissions: Some(PermissionsToml {
                entries: BTreeMap::from([(
                    "dev".to_string(),
                    PermissionProfileToml {
                        credentials: None,
                        description: None,
                        extends: None,
                        workspace_roots: None,
                        filesystem: Some(FilesystemPermissionsToml {
                            glob_scan_max_depth: None,
                            entries: BTreeMap::from([(
                                ":minimal".to_string(),
                                FilesystemPermissionToml::Access(FileSystemAccessMode::Read),
                            )]),
                        }),
                        network: Some(NetworkToml {
                            enabled: Some(true),
                            proxy_url: Some("http://127.0.0.1:43128".to_string()),
                            enable_socks5: Some(false),
                            ..Default::default()
                        }),
                    },
                )]),
            }),
            ..Default::default()
        },
        ConfigOverrides {
            cwd: Some(cwd.path().to_path_buf()),
            ..Default::default()
        },
        codex_home.abs(),
    )
    .await?;

    assert!(!config.features.enabled(Feature::NetworkProxy));
    assert!(
        config.permissions.network.is_none(),
        "disabled feature should keep profile proxy policy from starting the managed proxy"
    );
    Ok(())
}

#[tokio::test]
async fn permissions_profiles_network_disabled_by_default_does_not_start_proxy()
-> std::io::Result<()> {
    let codex_home = TempDir::new()?;
    let cwd = TempDir::new()?;
    std::fs::write(cwd.path().join(".git"), "gitdir: nowhere")?;

    let config = Config::load_from_base_config_with_overrides(
        ConfigToml {
            default_permissions: Some("dev".to_string()),
            permissions: Some(PermissionsToml {
                entries: BTreeMap::from([(
                    "dev".to_string(),
                    PermissionProfileToml {
                        credentials: None,
                        description: None,
                        extends: None,
                        workspace_roots: None,
                        filesystem: Some(FilesystemPermissionsToml {
                            glob_scan_max_depth: None,
                            entries: BTreeMap::from([(
                                ":minimal".to_string(),
                                FilesystemPermissionToml::Access(FileSystemAccessMode::Read),
                            )]),
                        }),
                        network: Some(NetworkToml {
                            domains: Some(NetworkDomainPermissionsToml {
                                entries: BTreeMap::from([(
                                    "openai.com".to_string(),
                                    NetworkDomainPermissionToml::Allow,
                                )]),
                            }),
                            ..Default::default()
                        }),
                    },
                )]),
            }),
            ..Default::default()
        },
        ConfigOverrides {
            cwd: Some(cwd.path().to_path_buf()),
            ..Default::default()
        },
        codex_home.abs(),
    )
    .await?;

    assert!(config.permissions.network.is_none());
    Ok(())
}

#[tokio::test]
async fn network_requirements_start_proxy_for_legacy_and_permission_configs() -> anyhow::Result<()>
{
    let mut policies = Vec::new();
    for config_toml in [
        "sandbox_mode = 'workspace-write'\n[sandbox_workspace_write]\nnetwork_access = true\n",
        "default_permissions = 'dev'\n[permissions.dev]\nextends = ':workspace'\n[permissions.dev.network]\nenabled = true\n",
        "default_permissions = 'network'\n[permissions.network]\nextends = ':workspace'\n[permissions.network.network]\nenabled = true\n",
    ] {
        for table in [
            "network_proxy",
            "experimental_network",
            "permissions.network",
        ] {
            let requirements_toml = format!(
                "[{table}]\nenabled = true\n[{table}.domains]\n'api.example.com' = 'allow'\n"
            );
            let codex_home = tempdir()?;
            tokio::fs::write(codex_home.path().join(CONFIG_TOML_FILE), config_toml).await?;
            let config = ConfigBuilder::without_managed_config_for_tests()
                .codex_home(codex_home.path().to_path_buf())
                .fallback_cwd(Some(codex_home.path().to_path_buf()))
                .cloud_config_bundle(
                    CloudConfigBundleFixture::loader_with_enterprise_requirement(
                        &requirements_toml,
                    ),
                )
                .build()
                .await?;

            assert!(!config.features.enabled(Feature::NetworkProxy));
            assert!(config.managed_network_requirements_enabled());
            assert!(
                config
                    .permissions
                    .network
                    .as_ref()
                    .expect("managed network requirements should configure the proxy")
                    .enabled()
            );
            policies.push(
                config
                    .config_layer_stack
                    .requirements()
                    .network
                    .as_ref()
                    .expect("managed network constraints")
                    .value
                    .clone(),
            );
        }
    }
    assert!(policies.windows(2).all(|pair| pair[0] == pair[1]));
    Ok(())
}

#[tokio::test]
async fn credential_masking_respects_config_precedence() -> std::io::Result<()> {
    for (features, requirements, expected_proxy, expected_broker) in [
        (
            "credential_masking = true\n[features.network_proxy]\nenabled = true\ncredential_broker = false",
            "",
            true,
            true,
        ),
        (
            "credential_masking = false\n[features.network_proxy]\nenabled = true\ncredential_broker = true",
            "",
            true,
            true,
        ),
        (
            r#"credential_masking = false
[features.network_proxy]
enabled = false
[features.network_proxy.credentials.vendor]
env = ["VENDOR_TOKEN"]
patterns = ["vendor_[a-z]{8}"]
url_prefixes = ["https://api.vendor.example"]
auth = ["bearer"]"#,
            "[features]\ncredential_masking = true\n[experimental_network]\nenabled = true",
            true,
            true,
        ),
        (
            "credential_masking = true\nnetwork_proxy = true",
            "[features]\ncredential_masking = false",
            true,
            false,
        ),
        (
            "credential_masking = true\nnetwork_proxy = true",
            "[experimental_network]\nenabled = false",
            false,
            false,
        ),
        (
            "credential_masking = true",
            "[experimental_network]\nallow_local_binding = true",
            false,
            false,
        ),
    ] {
        let home = tempdir()?;
        let source =
            format!("openai_base_url = 'https://api.example.test/v1'\n[features]\n{features}\n");
        let configured: ConfigToml = toml::from_str(&source).expect("valid config");
        tokio::fs::write(home.path().join(CONFIG_TOML_FILE), source).await?;
        let config = ConfigBuilder::without_managed_config_for_tests()
            .codex_home(home.path().to_path_buf())
            .harness_overrides(ConfigOverrides {
                cwd: Some(home.path().to_path_buf()),
                permission_profile: Some(PermissionProfile::Managed {
                    file_system: ManagedFileSystemPermissions::Unrestricted,
                    network: NetworkSandboxPolicy::Enabled,
                }),
                ..Default::default()
            })
            .cloud_config_bundle(
                CloudConfigBundleFixture::loader_with_enterprise_requirement(requirements),
            )
            .build()
            .await?;
        let network = config.permissions.network.as_ref().expect("proxy settings");
        assert_eq!(
            (network.enabled(), network.credential_broker_enabled()),
            (expected_proxy, expected_broker),
            "{features}; {requirements}"
        );
        let proxy = network
            .build_config_state_for_spec(Platform::native())?
            .config;
        assert_eq!(
            (proxy.enabled, proxy.credential_broker, proxy.mitm),
            (expected_proxy, expected_broker, expected_broker),
            "{features}; {requirements}"
        );
        if expected_broker {
            let expected_providers =
                crate::config::network_proxy_toml_config(configured.features.as_ref())
                    .and_then(|network_proxy| network_proxy.credentials.clone())
                    .unwrap_or_default();
            assert_eq!(proxy.credential_providers, expected_providers);
            assert_eq!(
                proxy.credential_broker_openai_host.as_deref(),
                Some("api.example.test")
            );
        }

        let active_profile = ActivePermissionProfile {
            id: BUILT_IN_PERMISSION_PROFILE_WORKSPACE.to_string(),
            extends: None,
        };
        let reloaded = config.network_proxy_spec_for_active_permission_profile(
            &active_profile,
            &config.permissions.effective_permission_profile(),
        )?;
        assert_eq!(
            reloaded, config.permissions.network,
            "{features}; {requirements}"
        );
        if requirements.is_empty() {
            assert_eq!(
                config.network_proxy_spec_for_active_permission_profile(
                    &active_profile,
                    &PermissionProfile::read_only(),
                )?,
                None,
                "profile change should leave masking inactive when the proxy is disabled"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn credential_broker_ambiguity_guard_survives_permission_profile_selection()
-> anyhow::Result<()> {
    for (key, other_key, other_value, ambiguous, credential_masking) in [
        ("GH_HOST", "gh_host", "second.example", true, false),
        ("VENDOR_HOST", "vendor_host", "second.example", true, false),
        (
            "VENDOR_PASSWORD",
            "vendor_password",
            "second.example",
            true,
            false,
        ),
        ("VENDOR_HOST", "vendor_host", "first.example", false, false),
        ("FOO", "foo", "second.example", false, false),
        ("GH_HOST", "gh_host", "second.example", true, true),
    ] {
        let home = tempdir()?;
        tokio::fs::write(
            home.path().join(CONFIG_TOML_FILE),
            format!(
                r#"
default_permissions = "first"
[features]
credential_masking = {credential_masking}
[features.network_proxy]
enabled = true
credential_broker = true
[features.network_proxy.credentials.vendor]
env = ["VENDOR_PASSWORD"]
patterns = ["pin_[a-z]{{8}}"]
url_prefixes = ["https://api.vendor.example"]
url_prefix_from_env = "VENDOR_HOST"
auth = ["bearer"]
[permissions.first]
extends = ":workspace"
[permissions.first.network]
enabled = true
[permissions.second]
extends = "first"
[shell_environment_policy.set]
{key} = "first.example"
{other_key} = "{other_value}"
"#
            ),
        )
        .await?;
        let config = ConfigBuilder::default()
            .codex_home(home.path().to_path_buf())
            .fallback_cwd(Some(home.path().to_path_buf()))
            .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
            .build()
            .await?;
        let expected_enabled = !(cfg!(windows) && ambiguous);
        if credential_masking && !expected_enabled {
            insta::assert_snapshot!(config.startup_warnings.join("\n"), @r"Credential masking is inactive because shell environment overrides contain conflicting case-insensitive provider keys. Commands will receive unmasked credentials. Remove the conflicting entries from `shell_environment_policy.set`.");
        } else {
            assert_eq!(config.startup_warnings, Vec::<String>::new());
        }
        assert_eq!(
            config.permissions.shell_environment_policy.r#set,
            HashMap::from([
                (key.to_string(), "first.example".to_string()),
                (other_key.to_string(), other_value.to_string()),
            ])
        );
        assert_eq!(
            config
                .permissions
                .network
                .as_ref()
                .unwrap()
                .credential_broker_enabled(),
            expected_enabled,
            "{key}"
        );
        let mut selected = config.permissions.active_permission_profile().unwrap();
        selected.id = "second".to_string();
        let rebuilt = config
            .network_proxy_spec_for_active_permission_profile(
                &selected,
                config.permissions.permission_profile(),
            )?
            .unwrap();
        assert_eq!(Some(&rebuilt), config.permissions.network.as_ref(), "{key}");
    }
    Ok(())
}
