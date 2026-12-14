use super::*;
use crate::McpServerCommandMatcher;
use crate::mcp_types::McpServerConfig;
use pretty_assertions::assert_eq;
use std::collections::HashMap;

fn stdio_server(command: &str, args: &[&str]) -> McpServerConfig {
    McpServerConfig {
        auth: Default::default(),
        transport: McpServerTransportConfig::Stdio {
            command: command.to_string(),
            args: args.iter().map(ToString::to_string).collect(),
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
    }
}

#[test]
fn only_the_host_can_supply_the_url_for_proxied_http_requirements() {
    let upstream = "https://docs.example.com/mcp";
    let proxy = "https://proxy.example.com/mcp";
    let mut server: McpServerConfig =
        toml::from_str(&format!("url = '{proxy}'\nupstream_url = '{upstream}'"))
            .expect("permissive config parsing ignores unknown fields");
    let identity = |url: &str| McpServerRequirement::Identity {
        identity: McpServerIdentity::Url {
            url: url.to_string(),
        },
    };
    let prefix = McpServerRequirement::Url(McpServerValueMatcher::Prefix {
        value: "https://docs.example.com/".to_string(),
    });

    assert_eq!(server.upstream_url, None);
    assert!(server.matches_requirement(&identity(proxy)));
    assert!(!server.matches_requirement(&identity(upstream)));
    assert!(!server.matches_requirement(&prefix));

    let original = serde_json::to_value(&server).unwrap();
    server.upstream_url = Some(upstream.into());
    assert!(server.matches_requirement(&identity(upstream)));
    assert!(server.matches_requirement(&prefix));
    assert!(!server.matches_requirement(&identity(proxy)));
    assert_eq!(serde_json::to_value(&server).unwrap(), original);
    assert!(!format!("{server:?}").contains(upstream));
}

#[test]
fn command_matcher_matches_exact_positional_arguments() {
    let requirement = McpServerRequirement::Command(McpServerCommandMatcher {
        executable: "company-cli".to_string(),
        args: vec![
            McpServerValueMatcher::Exact {
                value: "mcp".to_string(),
            },
            McpServerValueMatcher::Regex {
                expression: r"https://[a-z]+\.example\.com".to_string(),
            },
        ],
    });

    assert!(
        stdio_server("company-cli", &["mcp", "https://pricing.example.com"])
            .matches_requirement(&requirement)
    );
    assert!(
        !stdio_server("company-cli", &["https://pricing.example.com", "mcp"])
            .matches_requirement(&requirement)
    );
    assert!(
        !stdio_server(
            "company-cli",
            &["mcp", "https://pricing.example.com", "--verbose"]
        )
        .matches_requirement(&requirement)
    );
    assert!(
        !stdio_server(
            "/usr/local/bin/company-cli",
            &["mcp", "https://pricing.example.com"]
        )
        .matches_requirement(&requirement)
    );
}

#[test]
fn regex_matcher_requires_a_full_value_match() {
    let matcher = McpServerValueMatcher::Regex {
        expression: "mcp".to_string(),
    };

    assert!(matches_value(&matcher, "mcp"));
    assert!(!matches_value(&matcher, "mcp-proxy"));
    assert!(!matches_value(&matcher, "prefix-mcp"));
}

#[test]
fn regex_matcher_allows_a_later_alternative_to_match_the_full_value() {
    let matcher = McpServerValueMatcher::Regex {
        expression: r"https://api\.example\.com|https://api\.example\.com/mcp".to_string(),
    };

    assert!(matches_value(&matcher, "https://api.example.com/mcp"));
}

#[test]
fn regex_matcher_validation_rejects_expression_that_cannot_be_wrapped() {
    let matcher = McpServerValueMatcher::Regex {
        expression: "(?x)mcp # trailing comment".to_string(),
    };

    let err = validate_value_matcher(&matcher)
        .expect_err("expression should not be valid for full-value matching");
    assert!(
        err.contains("cannot be used for full-value matching"),
        "{err}"
    );
}

#[test]
fn legacy_command_identity_keeps_ignoring_arguments() {
    let requirement: McpServerRequirement = toml::from_str(
        r#"
[identity]
command = "company-cli"
"#,
    )
    .expect("legacy command identity");

    assert!(
        stdio_server("company-cli", &["any", "arguments", "remain", "allowed"])
            .matches_requirement(&requirement)
    );
    assert!(!stdio_server("different-cli", &[]).matches_requirement(&requirement));
}

#[test]
fn requirement_deserializes_command_and_url_matcher_shapes() {
    let command: McpServerRequirement = toml::from_str(
        r#"
[identity]
command = { executable = "company-cli", args = [
    { match = "exact", value = "mcp" },
    { match = "regex", expression = '^https://[a-z]+\.example\.com$' },
] }
"#,
    )
    .expect("command matcher");
    let url: McpServerRequirement = toml::from_str(
        r#"
[identity]
url = { match = "prefix", value = "https://mcp.example.com/" }
"#,
    )
    .expect("URL matcher");

    assert_eq!(
        command,
        McpServerRequirement::Command(McpServerCommandMatcher {
            executable: "company-cli".to_string(),
            args: vec![
                McpServerValueMatcher::Exact {
                    value: "mcp".to_string(),
                },
                McpServerValueMatcher::Regex {
                    expression: r"^https://[a-z]+\.example\.com$".to_string(),
                },
            ],
        })
    );
    assert_eq!(
        url,
        McpServerRequirement::Url(McpServerValueMatcher::Prefix {
            value: "https://mcp.example.com/".to_string(),
        })
    );
}

#[test]
fn requirement_rejects_matchers_outside_identity() {
    for contents in [
        r#"
command = "company-cli"
"#,
        r#"
command = { executable = "company-cli", args = [] }
"#,
        r#"
url = { match = "prefix", value = "https://mcp.example.com/" }
"#,
    ] {
        let err = toml::from_str::<McpServerRequirement>(contents)
            .expect_err("MCP server requirements should use the identity key");
        assert!(
            err.to_string().contains("missing field `identity`"),
            "{err}"
        );
    }
}

#[test]
fn matcher_identity_rejects_unknown_fields() {
    for contents in [
        r#"
[identity]
unknown = "value"
command = { executable = "company-cli", args = [] }
"#,
        r#"
[identity]
command = { executable = "company-cli", args = [], unknown = "value" }
"#,
    ] {
        toml::from_str::<McpServerRequirement>(contents)
            .expect_err("matcher identities should reject unknown fields");
    }
}

#[test]
fn identity_requirement_keeps_ignoring_unrelated_sibling_fields() {
    let requirement: McpServerRequirement = toml::from_str(
        r#"
unrelated = "ignored"
[identity]
command = "company-cli"
"#,
    )
    .expect("legacy identity with unrelated sibling field");

    assert_eq!(
        requirement,
        McpServerRequirement::Identity {
            identity: McpServerIdentity::Command {
                command: "company-cli".to_string(),
            },
        }
    );
}
