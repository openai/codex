use super::*;
use crate::config_toml::ConfigToml;
use codex_utils_path_uri::LegacyAppPathString;
use pretty_assertions::assert_eq;
use std::collections::HashMap;
use std::path::Path;

#[test]
fn app_tool_approval_restrictions_never_weaken_either_policy() {
    use AppToolApproval::Approve;
    use AppToolApproval::Auto;
    use AppToolApproval::Prompt;
    use AppToolApproval::Writes;

    let modes = [Approve, Auto, Writes, Prompt];
    let expected = [
        [Approve, Auto, Writes, Prompt],
        [Auto, Auto, Prompt, Prompt],
        [Writes, Prompt, Writes, Prompt],
        [Prompt, Prompt, Prompt, Prompt],
    ];

    for (parent_index, parent) in modes.into_iter().enumerate() {
        for (requested_index, requested) in modes.into_iter().enumerate() {
            assert_eq!(
                parent.restrict_to(requested),
                expected[parent_index][requested_index],
                "parent: {parent:?}, requested: {requested:?}",
            );
        }
    }
}

#[test]
fn deserialize_stdio_command_server_config() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            command = "echo"
        "#,
    )
    .expect("should deserialize command config");

    assert_eq!(
        cfg.transport,
        McpServerTransportConfig::Stdio {
            command: "echo".to_string(),
            args: vec![],
            env: None,
            env_vars: Vec::new(),
            cwd: None,
        }
    );
    assert!(cfg.enabled);
    assert!(!cfg.required);
    assert_eq!(cfg.omit_tools_from, None);
    assert!(cfg.enabled_tools.is_none());
    assert!(cfg.disabled_tools.is_none());
}

#[test]
fn deserialize_stdio_command_server_config_with_args() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            command = "echo"
            args = ["hello", "world"]
        "#,
    )
    .expect("should deserialize command config");

    assert_eq!(
        cfg.transport,
        McpServerTransportConfig::Stdio {
            command: "echo".to_string(),
            args: vec!["hello".to_string(), "world".to_string()],
            env: None,
            env_vars: Vec::new(),
            cwd: None,
        }
    );
    assert!(cfg.enabled);
}

#[test]
fn deserialize_remote_stdio_server_accepts_foreign_absolute_cwd() {
    #[cfg(not(windows))]
    let cwd = r"C:\Users\openai\share";
    #[cfg(windows)]
    let cwd = "/home/openai/share";
    let expected_cwd = LegacyAppPathString::from_path(Path::new(cwd));
    let cfg: McpServerConfig = match toml::from_str(&format!(
        r#"
            command = "echo"
            environment_id = "remote"
            cwd = {cwd:?}
        "#
    )) {
        Ok(cfg) => cfg,
        Err(error) => panic!("remote stdio MCP should accept absolute cwd: {error}"),
    };

    assert_eq!(
        cfg.transport,
        McpServerTransportConfig::Stdio {
            command: "echo".to_string(),
            args: vec![],
            env: None,
            env_vars: Vec::new(),
            cwd: Some(expected_cwd),
        }
    );
}

#[test]
fn deserialize_stdio_command_server_config_with_arg_with_args_and_env() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            command = "echo"
            args = ["hello", "world"]
            env = { "FOO" = "BAR" }
        "#,
    )
    .expect("should deserialize command config");

    assert_eq!(
        cfg.transport,
        McpServerTransportConfig::Stdio {
            command: "echo".to_string(),
            args: vec!["hello".to_string(), "world".to_string()],
            env: Some(HashMap::from([("FOO".to_string(), "BAR".to_string())])),
            env_vars: Vec::new(),
            cwd: None,
        }
    );
    assert!(cfg.enabled);
}

#[test]
fn deserialize_stdio_command_server_config_with_env_vars() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            command = "echo"
            env_vars = ["FOO", "BAR"]
        "#,
    )
    .expect("should deserialize command config with env_vars");

    assert_eq!(
        cfg.transport,
        McpServerTransportConfig::Stdio {
            command: "echo".to_string(),
            args: vec![],
            env: None,
            env_vars: vec!["FOO".into(), "BAR".into()],
            cwd: None,
        }
    );
}

#[test]
fn deserialize_stdio_command_server_config_with_env_var_sources() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            command = "echo"
            env_vars = [
                "LEGACY_TOKEN",
                { name = "LOCAL_TOKEN", source = "local" },
                { name = "REMOTE_TOKEN", source = "remote" },
            ]
        "#,
    )
    .expect("should deserialize command config with sourced env_vars");

    assert_eq!(
        cfg.transport,
        McpServerTransportConfig::Stdio {
            command: "echo".to_string(),
            args: vec![],
            env: None,
            env_vars: vec![
                McpServerEnvVar::Name("LEGACY_TOKEN".to_string()),
                McpServerEnvVar::Config {
                    name: "LOCAL_TOKEN".to_string(),
                    source: Some("local".to_string()),
                },
                McpServerEnvVar::Config {
                    name: "REMOTE_TOKEN".to_string(),
                    source: Some("remote".to_string()),
                },
            ],
            cwd: None,
        }
    );
}

#[test]
fn deserialize_stdio_command_server_config_rejects_unknown_env_var_source() {
    let err = toml::from_str::<McpServerConfig>(
        r#"
            command = "echo"
            env_vars = [{ name = "TOKEN", source = "elsewhere" }]
        "#,
    )
    .expect_err("unsupported env var source should be rejected");

    assert!(
        err.to_string()
            .contains("unsupported env_vars source `elsewhere`"),
        "unexpected error: {err}"
    );
}

#[test]
fn deserialize_stdio_command_server_config_with_cwd() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            command = "echo"
            cwd = "/tmp"
        "#,
    )
    .expect("should deserialize command config with cwd");

    assert_eq!(
        cfg.transport,
        McpServerTransportConfig::Stdio {
            command: "echo".to_string(),
            args: vec![],
            env: None,
            env_vars: Vec::new(),
            cwd: Some(LegacyAppPathString::from_path(Path::new("/tmp"))),
        }
    );
}

#[test]
fn deserialize_disabled_server_config() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            command = "echo"
            enabled = false
        "#,
    )
    .expect("should deserialize disabled server config");

    assert!(!cfg.enabled);
    assert!(!cfg.required);
}

#[test]
fn deserialize_required_server_config() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            command = "echo"
            required = true
        "#,
    )
    .expect("should deserialize required server config");

    assert!(cfg.required);
}

#[test]
fn deserialize_streamable_http_server_config() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            url = "https://example.com/mcp"
        "#,
    )
    .expect("should deserialize http config");

    assert_eq!(
        cfg.transport,
        McpServerTransportConfig::StreamableHttp {
            url: "https://example.com/mcp".to_string(),
            bearer_token_env_var: None,
            http_headers: None,
            env_http_headers: None,
            http_headers_helper: None,
            http_headers_helper_env_vars: None,
        }
    );
    assert!(cfg.enabled);
}

#[test]
fn deserialize_streamable_http_server_config_with_env_var() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            url = "https://example.com/mcp"
            bearer_token_env_var = "GITHUB_TOKEN"
        "#,
    )
    .expect("should deserialize http config");

    assert_eq!(
        cfg.transport,
        McpServerTransportConfig::StreamableHttp {
            url: "https://example.com/mcp".to_string(),
            bearer_token_env_var: Some("GITHUB_TOKEN".to_string()),
            http_headers: None,
            env_http_headers: None,
            http_headers_helper: None,
            http_headers_helper_env_vars: None,
        }
    );
    assert!(cfg.enabled);
}

#[test]
fn deserialize_streamable_http_server_config_with_headers() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            url = "https://example.com/mcp"
            http_headers = { "X-Foo" = "bar" }
            env_http_headers = { "X-Token" = "TOKEN_ENV" }
            http_headers_helper = "auth-cli headers"
            http_headers_helper_env_vars = ["HTTPS_PROXY"]
        "#,
    )
    .expect("should deserialize http config with headers");

    let transport = serde_json::to_value(&cfg.transport).unwrap();
    assert_eq!(
        serde_json::from_value::<McpServerTransportConfig>(transport).unwrap(),
        cfg.transport
    );
    let serialized = toml::to_string(&cfg).expect("serialize HTTP config");
    assert_eq!(toml::from_str::<McpServerConfig>(&serialized).unwrap(), cfg);

    assert_eq!(
        cfg.transport,
        McpServerTransportConfig::StreamableHttp {
            url: "https://example.com/mcp".to_string(),
            bearer_token_env_var: None,
            http_headers: Some(HashMap::from([("X-Foo".to_string(), "bar".to_string())])),
            env_http_headers: Some(HashMap::from([(
                "X-Token".to_string(),
                "TOKEN_ENV".to_string()
            )])),
            http_headers_helper: Some(McpHttpHeadersHelper::new("auth-cli headers")),
            http_headers_helper_env_vars: Some(vec!["HTTPS_PROXY".into()]),
        }
    );
}

#[test]
fn rejects_http_headers_helper_outside_local_http_servers() {
    for contents in [
        "command = \"server\"\nhttp_headers_helper = \"auth-cli headers\"",
        "url = \"https://example.com/mcp\"\nhttp_headers_helper = \"  \"",
        "url = \"https://example.com/mcp\"\nenvironment_id = \"remote\"\nhttp_headers_helper = \"auth-cli headers\"",
    ] {
        toml::from_str::<McpServerConfig>(contents).expect_err("invalid helper placement");
    }
}

#[test]
fn deserialize_streamable_http_server_config_with_oauth_resource() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            url = "https://example.com/mcp"
            oauth_resource = "https://api.example.com"
        "#,
    )
    .expect("should deserialize http config with oauth_resource");

    assert_eq!(
        cfg.oauth_resource,
        Some("https://api.example.com".to_string())
    );
}

#[test]
fn deserialize_streamable_http_server_config_with_oauth_client_id() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            url = "https://example.com/mcp"

            [oauth]
            client_id = "eci-prd-pub-codex-123"
            callback_url = "http://127.0.0.1/callback/registered"
            callback_port = 9876
        "#,
    )
    .expect("should deserialize http config with oauth client id");

    assert_eq!(
        cfg.oauth,
        Some(McpServerOAuthConfig {
            client_id: Some("eci-prd-pub-codex-123".to_string()),
            callback_url: Some("http://127.0.0.1/callback/registered".to_string()),
            callback_port: Some(9876),
            ..Default::default()
        })
    );
}

#[test]
fn oauth_client_secret_round_trips_without_debug_disclosure() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            url = "https://example.com/mcp"

            [oauth]
            client_id = "confidential-client"
            client_secret = "test-client-secret"
        "#,
    )
    .expect("should deserialize an OAuth client secret");
    assert_eq!(
        cfg.oauth,
        Some(McpServerOAuthConfig {
            client_id: Some("confidential-client".to_string()),
            client_secret: Some("test-client-secret".into()),
            ..Default::default()
        })
    );
    assert_eq!(cfg.oauth_client_secret(), Some("test-client-secret"));

    let serialized = serde_json::to_value(&cfg).expect("serialize server as JSON");
    assert_eq!(
        serialized["oauth"],
        serde_json::json!({
            "client_id": "confidential-client",
            "client_secret": "test-client-secret"
        })
    );
    assert_eq!(
        serde_json::from_value::<McpServerConfig>(serialized).expect("deserialize JSON"),
        cfg
    );
    assert_eq!(
        toml::from_str::<McpServerConfig>(&toml::to_string(&cfg).expect("serialize TOML"))
            .expect("deserialize TOML"),
        cfg
    );

    let debug = format!("{cfg:?}");
    assert!(!debug.contains("test-client-secret"));
    assert!(debug.contains("client_secret: Some(<redacted>)"));
}

#[test]
fn oauth_client_secret_requires_nonempty_secret_and_client_id() {
    for (oauth, expected) in [
        (
            serde_json::json!({"client_id": "client", "client_secret": ""}),
            "oauth.client_secret must not be empty",
        ),
        (
            serde_json::json!({"client_id": "client", "client_secret": " \t"}),
            "oauth.client_secret must not be empty",
        ),
        (
            serde_json::json!({"client_secret": "test-client-secret"}),
            "oauth.client_secret requires oauth.client_id",
        ),
        (
            serde_json::json!({"client_id": "", "client_secret": "test-client-secret"}),
            "oauth.client_secret requires oauth.client_id",
        ),
        (
            serde_json::json!({"client_id": " \t", "client_secret": "test-client-secret"}),
            "oauth.client_secret requires oauth.client_id",
        ),
    ] {
        let err = serde_json::from_value::<McpServerConfig>(serde_json::json!({
            "url": "https://example.com/mcp",
            "oauth": oauth
        }))
        .expect_err("should reject invalid OAuth client credentials");
        assert_eq!(err.to_string(), expected);
    }
}

#[test]
fn oauth_callback_port_prefers_server_port_over_global_port() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            url = "https://example.com/mcp"

            [oauth]
            callback_port = 9876
        "#,
    )
    .expect("should deserialize http config with oauth callback port");

    assert_eq!(cfg.oauth_callback_port(Some(4321)), Some(9876));
}

#[test]
fn oauth_callback_port_falls_back_to_global_port() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            url = "https://example.com/mcp"
        "#,
    )
    .expect("should deserialize http config without oauth callback port");

    assert_eq!(cfg.oauth_callback_port(Some(4321)), Some(4321));
    assert_eq!(cfg.oauth_callback_port(/*global_callback_port*/ None), None);
}

#[test]
fn deserialize_server_config_with_tool_filters() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            command = "echo"
            enabled_tools = ["allowed"]
            disabled_tools = ["blocked"]
        "#,
    )
    .expect("should deserialize tool filters");

    assert_eq!(cfg.enabled_tools, Some(vec!["allowed".to_string()]));
    assert_eq!(cfg.disabled_tools, Some(vec!["blocked".to_string()]));
}

#[test]
fn deserialize_server_config_with_parallel_tool_calls() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            command = "echo"
            supports_parallel_tool_calls = true
        "#,
    )
    .expect("should deserialize supports_parallel_tool_calls");

    assert!(cfg.supports_parallel_tool_calls);
}

#[test]
fn serialize_round_trips_server_config_with_omitted_tool_exposure_surfaces() {
    for omitted_surfaces in [
        vec![],
        vec![ToolExposureSurface::CodeMode],
        vec![ToolExposureSurface::Deferred],
        vec![ToolExposureSurface::Direct],
        vec![ToolExposureSurface::CodeMode, ToolExposureSurface::Deferred],
        vec![ToolExposureSurface::CodeMode, ToolExposureSurface::Direct],
        vec![ToolExposureSurface::Deferred, ToolExposureSurface::Direct],
        vec![
            ToolExposureSurface::CodeMode,
            ToolExposureSurface::Deferred,
            ToolExposureSurface::Direct,
        ],
    ] {
        let serialized_surfaces = omitted_surfaces
            .iter()
            .map(|surface| format!("\"{surface}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let config = format!("command = \"echo\"\nomit_tools_from = [{serialized_surfaces}]\n");
        let cfg: McpServerConfig =
            toml::from_str(&config).expect("should deserialize omitted MCP exposure surfaces");
        assert_eq!(cfg.omit_tools_from, Some(omitted_surfaces));

        let serialized = toml::to_string(&cfg).expect("should serialize MCP config");
        assert!(serialized.contains(&format!("omit_tools_from = [{serialized_surfaces}]")));

        let round_tripped: McpServerConfig =
            toml::from_str(&serialized).expect("should deserialize serialized MCP config");
        assert_eq!(round_tripped, cfg);
    }
}

#[test]
fn deserialize_server_config_with_default_tool_approval_mode() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            command = "echo"
            default_tools_approval_mode = "approve"

            [tools.search]
            approval_mode = "prompt"
            output_token_limit = 30000
        "#,
    )
    .expect("should deserialize default tool approval mode");

    assert_eq!(
        cfg.default_tools_approval_mode,
        Some(AppToolApproval::Approve)
    );
    assert_eq!(
        cfg.tools.get("search"),
        Some(&McpServerToolConfig {
            approval_mode: Some(AppToolApproval::Prompt),
            output_token_limit: std::num::NonZeroUsize::new(30_000),
        })
    );

    let serialized = toml::to_string(&cfg).expect("should serialize MCP config");
    assert!(serialized.contains("default_tools_approval_mode = \"approve\""));
    assert!(serialized.contains("output_token_limit = 30000"));

    let round_tripped: McpServerConfig =
        toml::from_str(&serialized).expect("should deserialize serialized MCP config");
    assert_eq!(round_tripped, cfg);
}

#[test]
fn deserialize_rejects_nonpositive_mcp_tool_output_limits() {
    for output_token_limit in [0, -1] {
        let config = format!(
            "command = \"echo\"\n[tools.search]\noutput_token_limit = {output_token_limit}\n"
        );
        let error = toml::from_str::<McpServerConfig>(&config)
            .expect_err("MCP tool output limit must be positive");
        assert!(error.to_string().contains("output_token_limit"));
    }
}

#[test]
fn serialize_round_trips_server_config_with_parallel_tool_calls() {
    let cfg: McpServerConfig = toml::from_str(
        r#"
            command = "echo"
            supports_parallel_tool_calls = true
            tool_timeout_sec = 2.0
        "#,
    )
    .expect("should deserialize supports_parallel_tool_calls");

    let serialized = toml::to_string(&cfg).expect("should serialize MCP config");
    assert!(serialized.contains("supports_parallel_tool_calls = true"));

    let round_tripped: McpServerConfig =
        toml::from_str(&serialized).expect("should deserialize serialized MCP config");
    assert_eq!(round_tripped, cfg);
}

#[test]
fn deserialize_rejects_command_and_url() {
    toml::from_str::<McpServerConfig>(
        r#"
            command = "echo"
            url = "https://example.com"
        "#,
    )
    .expect_err("should reject command+url");
}

#[test]
fn deserialize_rejects_env_for_http_transport() {
    toml::from_str::<McpServerConfig>(
        r#"
            url = "https://example.com"
            env = { "FOO" = "BAR" }
        "#,
    )
    .expect_err("should reject env for http transport");
}

#[test]
fn deserialize_rejects_headers_for_stdio() {
    toml::from_str::<McpServerConfig>(
        r#"
            command = "echo"
            http_headers = { "X-Foo" = "bar" }
        "#,
    )
    .expect_err("should reject http_headers for stdio transport");

    toml::from_str::<McpServerConfig>(
        r#"
            command = "echo"
            env_http_headers = { "X-Foo" = "BAR_ENV" }
        "#,
    )
    .expect_err("should reject env_http_headers for stdio transport");

    let err = toml::from_str::<McpServerConfig>(
        r#"
            command = "echo"
            oauth = { client_id = "eci-prd-pub-codex-123" }
        "#,
    )
    .expect_err("should reject oauth for stdio transport");

    assert!(
        err.to_string().contains("oauth is not supported for stdio"),
        "unexpected error: {err}"
    );

    let err = toml::from_str::<McpServerConfig>(
        r#"
            command = "echo"
            oauth_resource = "https://api.example.com"
        "#,
    )
    .expect_err("should reject oauth_resource for stdio transport");

    assert!(
        err.to_string()
            .contains("oauth_resource is not supported for stdio"),
        "unexpected error: {err}"
    );
}

#[test]
fn deserialize_rejects_inline_bearer_token_field() {
    let err = toml::from_str::<McpServerConfig>(
        r#"
            url = "https://example.com"
            bearer_token = "secret"
        "#,
    )
    .expect_err("should reject bearer_token field");

    assert!(
        err.to_string().contains("bearer_token is not supported"),
        "unexpected error: {err}"
    );
}

#[test]
fn mcp_servers_toml_parses_per_tool_approval_overrides() {
    let config = toml::from_str::<ConfigToml>(
        r#"
[mcp_servers.docs]
command = "docs-server"
name = "Docs"
default_tools_approval_mode = "prompt"

[mcp_servers.docs.tools.search]
approval_mode = "approve"
"#,
    )
    .expect("TOML deserialization should succeed");
    let server = config
        .mcp_servers
        .get("docs")
        .expect("docs server config exists");

    assert_eq!(
        server.default_tools_approval_mode,
        Some(AppToolApproval::Prompt)
    );

    assert_eq!(
        server.tools.get("search"),
        Some(&McpServerToolConfig {
            approval_mode: Some(AppToolApproval::Approve),
            ..Default::default()
        })
    );
}

#[test]
fn mcp_servers_toml_ignores_unknown_server_fields() {
    let config = toml::from_str::<ConfigToml>(
        r#"
[mcp_servers.docs]
command = "docs-server"
trust_level = "trusted"
"#,
    )
    .expect("unknown MCP server fields should be ignored");

    assert_eq!(
        config.mcp_servers.get("docs"),
        Some(&McpServerConfig {
            auth: Default::default(),
            transport: McpServerTransportConfig::Stdio {
                command: "docs-server".to_string(),
                args: vec![],
                env: None,
                env_vars: Vec::new(),
                cwd: None,
            },
            environment_id: crate::DEFAULT_MCP_SERVER_ENVIRONMENT_ID.to_string(),
            enabled: true,
            required: false,
            startup_readiness: Default::default(),
            supports_parallel_tool_calls: false,
            tool_input_schema_max_bytes: None,
            omit_tools_from: None,
            disabled_reason: None,
            upstream_url: None,
            startup_timeout_sec: None,
            tool_timeout_sec: None,
            default_tools_approval_mode: None,
            enabled_tools: None,
            disabled_tools: None,
            scopes: None,
            oauth: None,
            oauth_resource: None,
            tools: HashMap::new(),
        })
    );
}

#[test]
fn mcp_servers_toml_parses_tool_approval_override_for_reserved_name() {
    let config = toml::from_str::<ConfigToml>(
        r#"
[mcp_servers.docs]
command = "docs-server"

[mcp_servers.docs.tools.command]
approval_mode = "approve"
"#,
    )
    .expect("TOML deserialization should succeed");
    let tool = config
        .mcp_servers
        .get("docs")
        .and_then(|server| server.tools.get("command"))
        .expect("docs/command tool config exists");

    assert_eq!(
        tool,
        &McpServerToolConfig {
            approval_mode: Some(AppToolApproval::Approve),
            ..Default::default()
        }
    );
}
