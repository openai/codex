#![cfg(test)]

//! Writing MCP server tables, preserving surrounding TOML and loading the result.

use super::*;
use crate::config::config_fixture::http_mcp;
use crate::config::config_fixture::mcp_server;
use crate::config::config_fixture::stdio_mcp;
use crate::config::config_fixture::stdio_mcp_with_args;
use codex_config::CONFIG_TOML_FILE;
use codex_config::load_global_mcp_servers;
use codex_config::types::AppToolApproval;
use codex_config::types::McpServerEnvVar;
use codex_config::types::McpServerOAuthConfig;
use codex_config::types::McpServerToolConfig;
use codex_config::types::McpServerTransportConfig;
use codex_utils_path_uri::LegacyAppPathString;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use tempfile::tempdir;

/// Check the complete reloaded map and return the on-disk TOML for formatting assertions.
async fn round_trip_mcp_servers(
    codex_home: &Path,
    servers: BTreeMap<String, McpServerConfig>,
) -> anyhow::Result<String> {
    apply_blocking(
        codex_home,
        &[ConfigEdit::ReplaceMcpServers(servers.clone())],
    )?;
    let serialized = std::fs::read_to_string(codex_home.join(CONFIG_TOML_FILE))?;
    assert_eq!(load_global_mcp_servers(codex_home).await?, servers);
    Ok(serialized)
}

async fn round_trip_docs_server(server: McpServerConfig) -> anyhow::Result<String> {
    let home = tempdir()?;
    round_trip_mcp_servers(home.path(), BTreeMap::from([("docs".to_string(), server)])).await
}

#[tokio::test]
async fn replace_mcp_servers_round_trips_entries() -> anyhow::Result<()> {
    let codex_home = tempdir()?;
    let expected_cwd = LegacyAppPathString::from_path(codex_home.path());
    let server = McpServerConfig {
        enabled: true,
        environment_id: "remote".to_string(),
        tool_input_schema_max_bytes: std::num::NonZeroUsize::new(8_000),
        startup_timeout_sec: Some(Duration::from_secs(3)),
        tool_timeout_sec: Some(Duration::from_secs(5)),
        ..mcp_server(McpServerTransportConfig::Stdio {
            command: "echo".to_string(),
            args: vec!["hello".to_string()],
            env: None,
            env_vars: Vec::new(),
            cwd: Some(expected_cwd),
        })
    };
    let servers = BTreeMap::from([("docs".to_string(), server)]);
    round_trip_mcp_servers(codex_home.path(), servers).await?;
    apply_blocking(
        codex_home.path(),
        &[ConfigEdit::ReplaceMcpServers(BTreeMap::new())],
    )?;
    assert!(load_global_mcp_servers(codex_home.path()).await?.is_empty());

    Ok(())
}

#[tokio::test]
async fn replace_mcp_servers_serializes_env_sorted() -> anyhow::Result<()> {
    let server = mcp_server(McpServerTransportConfig::Stdio {
        command: "docs-server".to_string(),
        args: vec!["--verbose".to_string()],
        env: Some(HashMap::from([
            ("ZIG_VAR".to_string(), "3".to_string()),
            ("ALPHA_VAR".to_string(), "1".to_string()),
        ])),
        env_vars: Vec::new(),
        cwd: None,
    });
    let serialized = round_trip_docs_server(server).await?;
    assert_eq!(
        serialized,
        r#"[mcp_servers.docs]
command = "docs-server"
args = ["--verbose"]

[mcp_servers.docs.env]
ALPHA_VAR = "1"
ZIG_VAR = "3"
"#
    );

    Ok(())
}

#[tokio::test]
async fn replace_mcp_servers_serializes_env_vars() -> anyhow::Result<()> {
    let server = mcp_server(McpServerTransportConfig::Stdio {
        command: "docs-server".to_string(),
        args: Vec::new(),
        env: None,
        env_vars: vec!["ALPHA".into(), "BETA".into()],
        cwd: None,
    });
    let serialized = round_trip_docs_server(server).await?;
    assert!(
        serialized.contains(r#"env_vars = ["ALPHA", "BETA"]"#),
        "serialized config missing env_vars field:\n{serialized}"
    );

    Ok(())
}

#[tokio::test]
async fn replace_mcp_servers_serializes_sourced_env_vars() -> anyhow::Result<()> {
    let server = mcp_server(McpServerTransportConfig::Stdio {
        command: "docs-server".to_string(),
        args: Vec::new(),
        env: None,
        env_vars: vec![
            "LEGACY".into(),
            McpServerEnvVar::Config {
                name: "REMOTE_TOKEN".to_string(),
                source: Some("remote".to_string()),
            },
        ],
        cwd: None,
    });
    let serialized = round_trip_docs_server(server).await?;
    assert!(
        serialized
            .contains(r#"env_vars = ["LEGACY", { name = "REMOTE_TOKEN", source = "remote" }]"#),
        "serialized config missing sourced env_vars field:\n{serialized}"
    );

    Ok(())
}

#[tokio::test]
async fn replace_mcp_servers_serializes_cwd() -> anyhow::Result<()> {
    let server = mcp_server(McpServerTransportConfig::Stdio {
        command: "docs-server".to_string(),
        args: Vec::new(),
        env: None,
        env_vars: Vec::new(),
        cwd: Some(LegacyAppPathString::from_path(Path::new("/tmp/codex-mcp"))),
    });
    let serialized = round_trip_docs_server(server).await?;
    assert!(
        serialized.contains(r#"cwd = "/tmp/codex-mcp""#),
        "serialized config missing cwd field:\n{serialized}"
    );

    Ok(())
}

#[tokio::test]
async fn replace_mcp_servers_streamable_http_serializes_bearer_token() -> anyhow::Result<()> {
    let serialized = round_trip_docs_server(McpServerConfig {
        startup_timeout_sec: Some(Duration::from_secs(2)),
        ..mcp_server(McpServerTransportConfig::StreamableHttp {
            url: "https://example.com/mcp".to_string(),
            bearer_token_env_var: Some("MCP_TOKEN".to_string()),
            http_headers: None,
            env_http_headers: None,
            http_headers_helper: None,
            http_headers_helper_env_vars: None,
        })
    })
    .await?;
    assert_eq!(
        serialized,
        r#"[mcp_servers.docs]
url = "https://example.com/mcp"
bearer_token_env_var = "MCP_TOKEN"
startup_timeout_sec = 2.0
"#
    );

    Ok(())
}

fn http_mcp_with_headers() -> McpServerConfig {
    McpServerConfig {
        startup_timeout_sec: Some(Duration::from_secs(2)),
        ..mcp_server(McpServerTransportConfig::StreamableHttp {
            url: "https://example.com/mcp".to_string(),
            bearer_token_env_var: Some("MCP_TOKEN".to_string()),
            http_headers: Some(HashMap::from([("X-Doc".to_string(), "42".to_string())])),
            env_http_headers: Some(HashMap::from([(
                "X-Auth".to_string(),
                "DOCS_AUTH".to_string(),
            )])),
            http_headers_helper: None,
            http_headers_helper_env_vars: None,
        })
    }
}

const DOCS_WITH_HEADERS: &str = r#"[mcp_servers.docs]
url = "https://example.com/mcp"
bearer_token_env_var = "MCP_TOKEN"
startup_timeout_sec = 2.0

[mcp_servers.docs.http_headers]
X-Doc = "42"

[mcp_servers.docs.env_http_headers]
X-Auth = "DOCS_AUTH"
"#;

#[tokio::test]
async fn replace_mcp_servers_streamable_http_writes_and_removes_optional_sections()
-> anyhow::Result<()> {
    let home = tempdir()?;
    let with_headers = BTreeMap::from([("docs".to_string(), http_mcp_with_headers())]);
    assert_eq!(
        round_trip_mcp_servers(home.path(), with_headers).await?,
        DOCS_WITH_HEADERS
    );

    let without_headers =
        BTreeMap::from([("docs".to_string(), http_mcp("https://example.com/mcp"))]);
    let serialized = round_trip_mcp_servers(home.path(), without_headers).await?;
    assert_eq!(
        serialized,
        r#"[mcp_servers.docs]
url = "https://example.com/mcp"
"#
    );

    Ok(())
}

#[tokio::test]
async fn replace_mcp_servers_streamable_http_isolates_headers_between_servers() -> anyhow::Result<()>
{
    let home = tempdir()?;
    let servers = BTreeMap::from([
        ("docs".to_string(), http_mcp_with_headers()),
        (
            "logs".to_string(),
            stdio_mcp_with_args("logs-server", &["--follow"]),
        ),
    ]);
    let serialized = round_trip_mcp_servers(home.path(), servers).await?;
    let expected = format!(
        r#"{DOCS_WITH_HEADERS}
[mcp_servers.logs]
command = "logs-server"
args = ["--follow"]
"#
    );
    assert_eq!(serialized, expected);

    Ok(())
}

#[tokio::test]
async fn replace_mcp_servers_serializes_disabled_flag() -> anyhow::Result<()> {
    let serialized = round_trip_docs_server(McpServerConfig {
        enabled: false,
        ..stdio_mcp("docs-server")
    })
    .await?;
    assert!(
        serialized.contains("enabled = false"),
        "serialized config missing disabled flag:\n{serialized}"
    );

    Ok(())
}

#[tokio::test]
async fn replace_mcp_servers_serializes_required_flag() -> anyhow::Result<()> {
    let serialized = round_trip_docs_server(McpServerConfig {
        required: true,
        ..stdio_mcp("docs-server")
    })
    .await?;
    assert!(
        serialized.contains("required = true"),
        "serialized config missing required flag:\n{serialized}"
    );

    Ok(())
}

#[tokio::test]
async fn replace_mcp_servers_serializes_tool_filters() -> anyhow::Result<()> {
    let serialized = round_trip_docs_server(McpServerConfig {
        enabled_tools: Some(vec!["allowed".to_string()]),
        disabled_tools: Some(vec!["blocked".to_string()]),
        ..stdio_mcp("docs-server")
    })
    .await?;
    assert!(serialized.contains(r#"enabled_tools = ["allowed"]"#));
    assert!(serialized.contains(r#"disabled_tools = ["blocked"]"#));

    Ok(())
}

#[tokio::test]
async fn replace_mcp_servers_streamable_http_serializes_oauth_resource() -> anyhow::Result<()> {
    let codex_home = tempdir()?;

    let servers = BTreeMap::from([(
        "docs".to_string(),
        McpServerConfig {
            oauth: Some(McpServerOAuthConfig {
                client_id: Some("eci-prd-pub-codex-123".to_string()),
                ..Default::default()
            }),
            oauth_resource: Some("https://resource.example.com".to_string()),
            ..http_mcp("https://example.com/mcp")
        },
    )]);

    apply_blocking(
        codex_home.path(),
        &[ConfigEdit::ReplaceMcpServers(servers.clone())],
    )?;

    let config_path = codex_home.path().join(CONFIG_TOML_FILE);
    let serialized = std::fs::read_to_string(&config_path)?;
    assert!(serialized.contains("[mcp_servers.docs.oauth]"));
    assert!(serialized.contains(r#"client_id = "eci-prd-pub-codex-123""#));
    assert!(serialized.contains(r#"oauth_resource = "https://resource.example.com""#));

    let loaded = load_global_mcp_servers(codex_home.path()).await?;
    assert_eq!(loaded, servers);
    assert_eq!(
        loaded["docs"].oauth_client_id(),
        Some("eci-prd-pub-codex-123")
    );

    Ok(())
}

#[tokio::test]
async fn blocking_replace_mcp_servers_round_trips() -> anyhow::Result<()> {
    let home = tempdir()?;

    let mut servers = BTreeMap::new();
    servers.insert(
        "ema".to_string(),
        serde_json::from_value(serde_json::json!({
            "url": "https://ema.example/mcp", "auth": "ema_auth", "scopes": ["tools"],
            "oauth_resource": "https://ema.example",
            "oauth": {
                "client_id": "resource-client",
                "client_secret": "test-ema-secret",
                "token_endpoint_auth_method": "client_secret_post",
                "authorization_server_issuer": "https://as.example"
            }
        }))
        .expect("EMA server"),
    );
    servers.insert(
        "stdio".to_string(),
        McpServerConfig {
            supports_parallel_tool_calls: true,
            enabled_tools: Some(vec!["one".to_string(), "two".to_string()]),
            ..mcp_server(McpServerTransportConfig::Stdio {
                command: "cmd".to_string(),
                args: vec!["--flag".to_string()],
                env: Some(HashMap::from([
                    ("B".to_string(), "2".to_string()),
                    ("A".to_string(), "1".to_string()),
                ])),
                env_vars: vec!["FOO".into()],
                cwd: None,
            })
        },
    );

    servers.insert(
        "http".to_string(),
        McpServerConfig {
            enabled: false,
            startup_timeout_sec: Some(Duration::from_secs(5)),
            disabled_tools: Some(vec!["forbidden".to_string()]),
            oauth: Some(McpServerOAuthConfig {
                client_id: Some("eci-prd-pub-codex-123".to_string()),
                client_secret: Some("test-client-secret".into()),
                callback_url: Some("http://127.0.0.1/callback/example".to_string()),
                callback_port: Some(9876),
                ..Default::default()
            }),
            oauth_resource: Some("https://resource.example.com".to_string()),
            ..mcp_server(McpServerTransportConfig::StreamableHttp {
                url: "https://example.com".to_string(),
                bearer_token_env_var: Some("TOKEN".to_string()),
                http_headers: Some(HashMap::from([("Z-Header".to_string(), "z".to_string())])),
                env_http_headers: None,
                http_headers_helper_env_vars: None,
                http_headers_helper: Some(codex_config::McpHttpHeadersHelper::new(
                    "auth-cli headers",
                )),
            })
        },
    );

    let raw = round_trip_mcp_servers(home.path(), servers).await?;
    let expected = r#"[mcp_servers.ema]
url = "https://ema.example/mcp"
auth = "ema_auth"
scopes = ["tools"]
oauth_resource = "https://ema.example"

[mcp_servers.ema.oauth]
client_id = "resource-client"
client_secret = "test-ema-secret"
token_endpoint_auth_method = "client_secret_post"
authorization_server_issuer = "https://as.example"

[mcp_servers.http]
url = "https://example.com"
bearer_token_env_var = "TOKEN"
http_headers_helper = "auth-cli headers"
enabled = false
startup_timeout_sec = 5.0
disabled_tools = ["forbidden"]
oauth_resource = "https://resource.example.com"

[mcp_servers.http.http_headers]
Z-Header = "z"

[mcp_servers.http.oauth]
client_id = "eci-prd-pub-codex-123"
client_secret = "test-client-secret"
callback_url = "http://127.0.0.1/callback/example"
callback_port = 9876

[mcp_servers.stdio]
command = "cmd"
args = ["--flag"]
env_vars = ["FOO"]
supports_parallel_tool_calls = true
enabled_tools = ["one", "two"]

[mcp_servers.stdio.env]
A = "1"
B = "2"
"#;
    assert_eq!(raw, expected);
    Ok(())
}

#[test_case::test_case(vec!["HTTPS_PROXY"]; "grant")]
#[test_case::test_case(vec![]; "revocation")]
#[tokio::test]
async fn replace_mcp_servers_preserves_user_helper_environment_grant(names: Vec<&str>) {
    let temp = tempdir().unwrap();
    let path = temp.path().join("header helper");
    let file = temp.path().join(CONFIG_TOML_FILE);
    let config = toml::toml! {
        [mcp_servers.gateway]
        url = "https://example.com/mcp"
        http_headers_helper = (path.to_str().unwrap())
        http_headers_helper_env_vars = (names)
    };
    std::fs::write(&file, toml::to_string(&config).unwrap()).unwrap();
    let servers = load_global_mcp_servers(temp.path()).await.unwrap();
    apply_blocking(temp.path(), &[ConfigEdit::ReplaceMcpServers(servers)]).unwrap();
    let written: toml::Table = toml::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    assert_eq!(written, config);
}

#[test_case::test_case(30_000; "positive limit")]
#[test_case::test_case(usize::MAX; "largest native limit")]
fn blocking_replace_mcp_servers_serializes_tool_approval_overrides(output_token_limit: usize) {
    let tmp = tempdir().expect("tmpdir");
    let codex_home = tmp.path();

    let servers = BTreeMap::from([(
        "docs".to_string(),
        McpServerConfig {
            default_tools_approval_mode: Some(AppToolApproval::Prompt),
            tools: HashMap::from([(
                "search".to_string(),
                McpServerToolConfig {
                    approval_mode: Some(AppToolApproval::Approve),
                    output_token_limit: std::num::NonZeroUsize::new(output_token_limit),
                },
            )]),
            ..stdio_mcp("docs-server")
        },
    )]);

    let result = apply_blocking(codex_home, &[ConfigEdit::ReplaceMcpServers(servers)]);
    if i64::try_from(output_token_limit).is_err() {
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("output_token_limit exceeds the TOML integer range")
        );
        return;
    }
    result.expect("persist");

    let raw = std::fs::read_to_string(codex_home.join(CONFIG_TOML_FILE)).expect("read config");
    let expected = format!(
        "\
[mcp_servers.docs]
command = \"docs-server\"
default_tools_approval_mode = \"prompt\"

[mcp_servers.docs.tools.search]
approval_mode = \"approve\"
output_token_limit = {output_token_limit}
"
    );
    assert_eq!(raw, expected);
}

#[track_caller]
fn assert_inline_edit(before: &str, server: McpServerConfig, expected: &str) {
    let home = tempdir().expect("tmpdir");
    let path = home.path().join(CONFIG_TOML_FILE);
    std::fs::write(&path, before).expect("seed");
    let servers = BTreeMap::from([("foo".to_string(), server)]);
    apply_blocking(home.path(), &[ConfigEdit::ReplaceMcpServers(servers)]).expect("persist");
    assert_eq!(
        std::fs::read_to_string(path).expect("read config"),
        expected
    );
}

#[test]
fn blocking_replace_mcp_servers_preserves_inline_comments() {
    let original = r#"[mcp_servers]
# keep me
foo = { command = "cmd" }
"#;
    assert_inline_edit(original, stdio_mcp("cmd"), original);
}

#[test]
fn blocking_replace_mcp_servers_preserves_inline_comment_suffix() {
    assert_inline_edit(
        r#"[mcp_servers]
foo = { command = "cmd" } # keep me
"#,
        McpServerConfig {
            enabled: false,
            ..stdio_mcp("cmd")
        },
        r#"[mcp_servers]
foo = { command = "cmd" , enabled = false } # keep me
"#,
    );
}

#[test]
fn blocking_replace_mcp_servers_preserves_inline_comment_after_removing_keys() {
    assert_inline_edit(
        r#"[mcp_servers]
foo = { command = "cmd", args = ["--flag"] } # keep me
"#,
        stdio_mcp("cmd"),
        r#"[mcp_servers]
foo = { command = "cmd"} # keep me
"#,
    );
}

#[test]
fn blocking_replace_mcp_servers_preserves_inline_comment_prefix_on_update() {
    assert_inline_edit(
        r#"[mcp_servers]
# keep me
foo = { command = "cmd" }
"#,
        McpServerConfig {
            enabled: false,
            ..stdio_mcp("cmd")
        },
        r#"[mcp_servers]
# keep me
foo = { command = "cmd" , enabled = false }
"#,
    );
}

#[test]
fn replace_mcp_servers_blocking_clears_table_when_empty() {
    let tmp = tempdir().expect("tmpdir");
    let codex_home = tmp.path();
    std::fs::write(
        codex_home.join(CONFIG_TOML_FILE),
        "[mcp_servers]\nfoo = { command = \"cmd\" }\n",
    )
    .expect("seed");

    apply_blocking(
        codex_home,
        &[ConfigEdit::ReplaceMcpServers(BTreeMap::new())],
    )
    .expect("persist");

    let contents = std::fs::read_to_string(codex_home.join(CONFIG_TOML_FILE)).expect("read config");
    assert!(!contents.contains("mcp_servers"));
}
