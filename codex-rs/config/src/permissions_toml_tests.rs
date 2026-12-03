//! Permission profiles, including validation and resolution of trusted network actions.

use super::*;
use crate::config_toml::ConfigToml;
use codex_network_proxy::ProxySecretSource;
use pretty_assertions::assert_eq;

const SIGNING: &str = r#"
version = 2
[actions.aws.aws_sigv4]
placeholder_access_key_id = "MASKEDACCESSKEY"
region = "us-east-1"
service = "s3"
access_key_id = { env_var = "PROXY_ACCESS_KEY" }
secret_access_key = { file = "/trusted/aws-secret" }
session_token = { env_var = "PROXY_SESSION_TOKEN" }

[[actions.substitute.inject_request_headers]]
name = "x-api-key"
secret_env_var = "PROXY_API_KEY"
placeholder = "dummy-key"

[actions.body.body_secret_substitution]
port = 443
max_body_bytes = 1024
replacements = [{ placeholder = "codex-secret-0123456789abcdef", secret = { env_var = "BODY_SECRET" } }]

[hooks.bucket]
host = "bucket.s3.amazonaws.com"
schemes = ["https"]
ports = [443]
methods = ["PUT"]
path_prefixes = ["/workspace/"]
action = ["substitute", "body", "aws"]
"#;

#[test]
fn resolves_native_signing_and_substitution_actions_from_toml() {
    let config: NetworkMitmToml = toml::from_str(SIGNING).unwrap();
    let hooks = config.to_runtime_hooks(config.actions.as_ref());
    assert_eq!(hooks[0].matcher.schemes, vec!["https"]);
    assert_eq!(hooks[0].matcher.ports, vec![443]);
    let signer = hooks[0].actions.aws_sigv4.as_ref().unwrap();
    assert_eq!(
        hooks[0]
            .actions
            .body_secret_substitution
            .as_ref()
            .unwrap()
            .replacements[0]
            .secret,
        ProxySecretSource::EnvVar("BODY_SECRET".into())
    );
    assert_eq!(
        signer.access_key_id,
        ProxySecretSource::EnvVar("PROXY_ACCESS_KEY".into())
    );
    assert_eq!(signer.port, 443);
    assert_eq!(
        hooks[0].actions.inject_request_headers[0]
            .placeholder
            .as_deref(),
        Some("dummy-key")
    );
    let wire = serde_json::to_value(&hooks).unwrap();
    let decoded: Vec<MitmHookConfig> = serde_json::from_value(wire).unwrap();
    assert_eq!(decoded, hooks);
}

#[test]
fn scoped_rules_reject_rollback_to_the_legacy_format() {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct LegacyMitm {
        #[serde(rename = "hooks")]
        _hooks: toml::Value,
        #[serde(rename = "actions")]
        _actions: toml::Value,
    }

    let unversioned = SIGNING.replacen("version = 2\n", "", 1);
    assert!(toml::from_str::<NetworkMitmToml>(&unversioned).is_err());
    assert!(toml::from_str::<LegacyMitm>(&unversioned).is_ok());
    assert!(toml::from_str::<LegacyMitm>(SIGNING).is_err());
}

#[test]
fn profile_and_managed_requirements_reject_misspelled_mitm_matchers() {
    let profile = SIGNING
        .replace("[actions.", "[permissions.test.network.mitm.actions.")
        .replace("[hooks.", "[permissions.test.network.mitm.hooks.");
    let profile = format!("[permissions.test.network.mitm]\n{profile}");
    toml::from_str::<crate::config_toml::ConfigToml>(&profile).unwrap();
    toml::from_str::<crate::ConfigRequirementsToml>(&profile).unwrap();
    for (key, value) in [
        ("header", r#"{ x-tenant = ["allowed"] }"#),
        ("port", "[443]"),
        ("scheme", r#"["https"]"#),
    ] {
        let input = format!("{profile}\n{key} = {value}");
        for error in [
            toml::from_str::<crate::config_toml::ConfigToml>(&input)
                .unwrap_err()
                .to_string(),
            toml::from_str::<crate::ConfigRequirementsToml>(&input)
                .unwrap_err()
                .to_string(),
        ] {
            assert!(error.contains(&format!("unknown field `{key}`")), "{error}");
        }
    }
}

#[test]
fn rejects_misspelled_header_placeholder() {
    let input = SIGNING.replacen("placeholder =", "unknown_placeholder =", 1);
    let error = toml::from_str::<NetworkMitmToml>(&input).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unknown field `unknown_placeholder`")
    );
}

#[test]
fn rejects_multiple_signing_actions_and_unknown_signing_parameters() {
    assert!(
        toml::from_str::<NetworkMitmToml>(&SIGNING.replace(
            "action = [\"substitute\", \"body\", \"aws\"]",
            "action = [\"aws\", \"aws\"]"
        ))
        .is_err()
    );
    assert!(
        toml::from_str::<NetworkMitmToml>(&SIGNING.replace(
            "region = \"us-east-1\"",
            "region = \"us-east-1\"\nallow_unsigned_payload = true"
        ))
        .is_err()
    );
}

#[test]
fn config_toml_deserializes_permission_profiles() {
    let toml = r#"
default_permissions = "dev"

[permissions.dev]
description = "Day-to-day workspace access."

[permissions.dev.workspace_roots]
"~/code/openai" = true
"~/code/ignored" = false

[permissions.dev.filesystem]
":minimal" = "read"
"/tmp/secret.env" = "deny"

[permissions.dev.filesystem.":workspace_roots"]
"." = "write"
"docs" = "read"

[permissions.dev.network]
enabled = true
proxy_url = "http://127.0.0.1:43128"
enable_socks5 = false
transparent_tcp = false
allow_upstream_proxy = false
mode = "full"

[permissions.dev.network.domains]
"openai.com" = "allow"

[permissions.dev.network.mitm.hooks.github_write]
host = "api.github.com"
methods = ["POST", "PUT"]
path_prefixes = ["/repos/openai/"]
action = ["strip_auth"]

[permissions.dev.network.mitm.actions.strip_auth]
strip_request_headers = ["authorization"]
"#;
    let cfg: ConfigToml =
        toml::from_str(toml).expect("TOML deserialization should succeed for permissions profiles");

    assert_eq!(cfg.default_permissions.as_deref(), Some("dev"));
    assert_eq!(
        cfg.permissions.expect("[permissions] should deserialize"),
        PermissionsToml {
            entries: BTreeMap::from([(
                "dev".to_string(),
                PermissionProfileToml {
                    credentials: None,
                    description: Some("Day-to-day workspace access.".to_string()),
                    extends: None,
                    workspace_roots: Some(WorkspaceRootsToml {
                        entries: BTreeMap::from([
                            ("~/code/ignored".to_string(), false),
                            ("~/code/openai".to_string(), true),
                        ]),
                    }),
                    filesystem: Some(FilesystemPermissionsToml {
                        glob_scan_max_depth: None,
                        entries: BTreeMap::from([
                            (
                                ":minimal".to_string(),
                                FilesystemPermissionToml::Access(FileSystemAccessMode::Read),
                            ),
                            (
                                "/tmp/secret.env".to_string(),
                                FilesystemPermissionToml::Access(FileSystemAccessMode::Deny),
                            ),
                            (
                                ":workspace_roots".to_string(),
                                FilesystemPermissionToml::Scoped(BTreeMap::from([
                                    (".".to_string(), FileSystemAccessMode::Write),
                                    ("docs".to_string(), FileSystemAccessMode::Read),
                                ])),
                            ),
                        ]),
                    }),
                    network: Some(NetworkToml {
                        transparent_tcp: Some(false),
                        enabled: Some(true),
                        proxy_url: Some("http://127.0.0.1:43128".to_string()),
                        enable_socks5: Some(false),
                        socks_url: None,
                        enable_socks5_udp: None,
                        allow_upstream_proxy: Some(false),
                        dangerously_allow_non_loopback_proxy: None,
                        dangerously_allow_all_unix_sockets: None,
                        mode: Some(NetworkMode::Full),
                        domains: Some(NetworkDomainPermissionsToml {
                            entries: BTreeMap::from([(
                                "openai.com".to_string(),
                                NetworkDomainPermissionToml::Allow,
                            )]),
                        }),
                        unix_sockets: None,
                        allow_local_binding: None,
                        mitm: Some(NetworkMitmToml {
                            version: None,
                            hooks: Some(IndexMap::from([(
                                "github_write".to_string(),
                                NetworkMitmHookToml {
                                    schemes: Vec::new(),
                                    ports: Vec::new(),
                                    host: "api.github.com".to_string(),
                                    methods: vec!["POST".to_string(), "PUT".to_string()],
                                    path_prefixes: vec!["/repos/openai/".to_string()],
                                    query: BTreeMap::new(),
                                    headers: BTreeMap::new(),
                                    body: None,
                                    action: vec!["strip_auth".to_string()],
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
                    }),
                },
            )]),
        }
    );
}

#[test]
fn config_toml_rejects_empty_mitm_action_reference_list() {
    let toml = r#"
default_permissions = "workspace"

[permissions.workspace.network.mitm.hooks.github_write]
host = "api.github.com"
methods = ["POST"]
path_prefixes = ["/repos/openai/"]
action = []

[permissions.workspace.network.mitm.actions.strip_auth]
strip_request_headers = ["authorization"]
"#;

    let err =
        toml::from_str::<ConfigToml>(toml).expect_err("empty MITM action refs should fail closed");

    assert!(
        err.to_string()
            .contains("network.mitm.hooks.github_write.action must not be empty"),
        "{err}"
    );
}

#[test]
fn config_toml_rejects_empty_mitm_action_definition() {
    let toml = r#"
default_permissions = "workspace"

[permissions.workspace.network.mitm.hooks.github_write]
host = "api.github.com"
methods = ["POST"]
path_prefixes = ["/repos/openai/"]
action = ["strip_auth"]

[permissions.workspace.network.mitm.actions.strip_auth]
"#;

    let err = toml::from_str::<ConfigToml>(toml)
        .expect_err("empty MITM action definitions should fail closed");

    assert!(
        err.to_string()
            .contains("network.mitm.actions.strip_auth must define at least one operation"),
        "{err}"
    );
}
