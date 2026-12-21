use anyhow::Result;
use app_test_support::TestAppServer;
use app_test_support::test_path_buf_with_windows;
use app_test_support::test_tmp_path_buf;
use codex_app_server_protocol::AllowDenyRequirement;
use codex_app_server_protocol::AppConfig;
use codex_app_server_protocol::AppLinkConfig;
use codex_app_server_protocol::AppLinksConfig;
use codex_app_server_protocol::AppToolApproval;
use codex_app_server_protocol::ApprovalsReviewer;
use codex_app_server_protocol::AppsConfig;
use codex_app_server_protocol::AppsDefaultConfig;
use codex_app_server_protocol::AskForApproval;
use codex_app_server_protocol::BrowserUseAccessApprovalLifetime;
use codex_app_server_protocol::BrowserUseConfig;
use codex_app_server_protocol::BrowserUseOriginPolicy;
use codex_app_server_protocol::BrowserUseOriginPolicyConfig;
use codex_app_server_protocol::BrowserUseRequirements;
use codex_app_server_protocol::CliAuthCredentialsStoreMode;
use codex_app_server_protocol::ComputerUseConfig;
use codex_app_server_protocol::ComputerUseMacosConfig;
use codex_app_server_protocol::ComputerUseMacosRequirements;
use codex_app_server_protocol::ComputerUseRequirements;
use codex_app_server_protocol::ComputerUseWindowsConfig;
use codex_app_server_protocol::ComputerUseWindowsExeConfig;
use codex_app_server_protocol::ComputerUseWindowsExeRequirement;
use codex_app_server_protocol::ComputerUseWindowsRequirements;
use codex_app_server_protocol::ConfigBatchWriteParams;
use codex_app_server_protocol::ConfigEdit;
use codex_app_server_protocol::ConfigLayerSource;
use codex_app_server_protocol::ConfigReadParams;
use codex_app_server_protocol::ConfigReadResponse;
use codex_app_server_protocol::ConfigRequirementsReadResponse;
use codex_app_server_protocol::ConfigValueWriteParams;
use codex_app_server_protocol::ConfigWriteResponse;
use codex_app_server_protocol::ConfiguredHookHandler;
use codex_app_server_protocol::ForcedChatgptWorkspaceIds;
use codex_app_server_protocol::JSONRPCError;
use codex_app_server_protocol::MergeStrategy;
use codex_app_server_protocol::NetworkDomainPermission;
use codex_app_server_protocol::NetworkRequirements;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::SandboxMode;
use codex_app_server_protocol::ToolsV2;
use codex_app_server_protocol::WriteStatus;
use codex_core::config::set_project_trust_level;
use codex_protocol::config_types::ToolExposureSurface;
use codex_protocol::config_types::TrustLevel;
use codex_protocol::config_types::WebSearchContextSize;
use codex_protocol::config_types::WebSearchLocation;
use codex_protocol::config_types::WebSearchToolConfig;
use codex_protocol::openai_models::ReasoningEffort;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::BTreeMap;
use tempfile::TempDir;
use tokio::time::timeout;

// Bazel CI can spend tens of seconds starting app-server subprocesses or
// processing config RPCs under load.
const DEFAULT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

fn write_config(codex_home: &TempDir, contents: &str) -> Result<()> {
    Ok(std::fs::write(
        codex_home.path().join("config.toml"),
        contents,
    )?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_requirements_read_preserves_workspace_announcement_order_and_labels() -> Result<()>
{
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join("requirements.toml"),
        r#"
[[workspace_announcements]]
id = "maintenance"
message = "Scheduled maintenance on Friday."
title = "Upcoming downtime"
button_label = "Dismiss"

[[workspace_announcements]]
id = "access"
message = "Review the access policy."
"#,
    )?;
    let mut app_server = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let request_id = app_server.send_config_requirements_read_request().await?;
    let response: serde_json::Value =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(request_id)).await??;

    assert_eq!(
        response["requirements"]["workspaceAnnouncements"],
        json!([
            {
                "id": "maintenance",
                "message": "Scheduled maintenance on Friday.",
                "title": "Upcoming downtime",
                "buttonLabel": "Dismiss"
            },
            {
                "id": "access",
                "message": "Review the access policy.",
                "title": null,
                "buttonLabel": null
            },
        ])
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_requirements_read_exposes_independent_speed_policy() -> Result<()> {
    for (fast_enabled, ultrafast_enabled) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let codex_home = TempDir::new()?;
        std::fs::write(
            codex_home.path().join("requirements.toml"),
            format!(
                "[features]\nfast_mode = {fast_enabled}\nultrafast_mode = {ultrafast_enabled}\n"
            ),
        )?;
        let mut app_server = TestAppServer::builder()
            .with_codex_home(codex_home.path())
            .without_auto_env()
            .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
            .await?;
        let request_id = app_server.send_config_requirements_read_request().await?;
        let response: ConfigRequirementsReadResponse =
            timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(request_id)).await??;
        assert_eq!(
            (
                response.supports_independent_speed_modes,
                response
                    .requirements
                    .expect("speed requirements")
                    .feature_requirements
            ),
            (
                Some(true),
                Some(std::collections::BTreeMap::from([
                    ("fast_mode".to_string(), fast_enabled),
                    ("ultrafast_mode".to_string(), ultrafast_enabled),
                ]))
            ),
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_requirements_read_includes_network_review_domains() -> Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join("requirements.toml"),
        r#"[experimental_network]
enabled = true
allowed_domains = ["**.example.com"]
review_domains = ["review.example.com"]
"#,
    )?;
    let mut app_server = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;

    let request_id = app_server.send_config_requirements_read_request().await?;
    let response: ConfigRequirementsReadResponse = app_server.read_response(request_id).await?;
    assert_eq!(
        response
            .requirements
            .expect("managed requirements should be returned")
            .network,
        Some(NetworkRequirements {
            enabled: Some(true),
            http_port: None,
            socks_port: None,
            allow_upstream_proxy: None,
            dangerously_allow_non_loopback_proxy: None,
            dangerously_allow_all_unix_sockets: None,
            domains: Some(BTreeMap::from([(
                "**.example.com".to_string(),
                NetworkDomainPermission::Allow,
            )])),
            review_domains: Some(vec!["review.example.com".to_string()]),
            managed_allowed_domains_only: None,
            allowed_domains: Some(vec!["**.example.com".to_string()]),
            denied_domains: None,
            unix_sockets: None,
            allow_unix_sockets: None,
            allow_local_binding: None,
        }),
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_auth_settings_are_exposed_enforced_and_read_only() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(
        &codex_home,
        r#"cli_auth_credentials_store = "file"
chatgpt_base_url = "https://user.example/backend-api/"
"#,
    )?;
    std::fs::write(
        codex_home.path().join("requirements.toml"),
        r#"cli_auth_credentials_store = "ephemeral"
chatgpt_base_url = "https://managed.example/backend-api/"
"#,
    )?;
    let mut app_server = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let requirements_id = app_server.send_config_requirements_read_request().await?;
    let requirements: ConfigRequirementsReadResponse = timeout(
        DEFAULT_READ_TIMEOUT,
        app_server.read_response(requirements_id),
    )
    .await??;
    let requirements = requirements.requirements.expect("managed requirements");
    assert_eq!(
        (
            requirements.cli_auth_credentials_store,
            requirements.chatgpt_base_url.as_deref(),
        ),
        (
            Some(CliAuthCredentialsStoreMode::Ephemeral),
            Some("https://managed.example/backend-api/"),
        ),
    );

    let config_id = app_server
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let config: ConfigReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(config_id)).await??;
    assert_eq!(
        (
            config.config.additional.get("cli_auth_credentials_store"),
            config.config.additional.get("chatgpt_base_url"),
        ),
        (
            Some(&json!("ephemeral")),
            Some(&json!("https://managed.example/backend-api/")),
        ),
    );

    for (field, value) in [
        ("cli_auth_credentials_store", json!("file")),
        (
            "chatgpt_base_url",
            json!("https://user.example/backend-api/"),
        ),
    ] {
        let write_id = app_server
            .send_config_value_write_request(ConfigValueWriteParams {
                file_path: None,
                key_path: field.to_string(),
                value,
                merge_strategy: MergeStrategy::Replace,
                expected_version: None,
            })
            .await?;
        let error: JSONRPCError = timeout(
            DEFAULT_READ_TIMEOUT,
            app_server.read_stream_until_error_message(RequestId::Integer(write_id)),
        )
        .await??;
        assert_eq!(
            error
                .error
                .data
                .as_ref()
                .and_then(|data| data.get("config_write_error_code"))
                .and_then(serde_json::Value::as_str),
            Some("configRequirementReadonly"),
        );
    }

    assert_eq!(
        std::fs::read_to_string(codex_home.path().join("config.toml"))?,
        "cli_auth_credentials_store = \"file\"\nchatgpt_base_url = \"https://user.example/backend-api/\"\n",
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_requirements_read_reports_effective_allow_local() -> Result<()> {
    for (toml, expected) in [
        ("allow_local = false", false),
        ("allow_local = true", true),
        ("allow_remote_control = false", true),
    ] {
        let codex_home = TempDir::new()?;
        std::fs::write(codex_home.path().join("requirements.toml"), toml)?;
        let mut server = TestAppServer::builder()
            .with_codex_home(codex_home.path())
            .without_auto_env()
            .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
            .await?;
        let id = server.send_config_requirements_read_request().await?;
        let response: serde_json::Value =
            timeout(DEFAULT_READ_TIMEOUT, server.read_response(id)).await??;
        assert_eq!(response["requirements"]["allowLocal"], json!(expected));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_requirements_read_includes_remote_control_and_managed_hooks() -> Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join("requirements.toml"),
        r#"allow_remote_control = false

[hooks]

[[hooks.PreToolUse]]
matcher = "config-read-fixture"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "echo managed"
includeWorkspaceRoots = true
additionalContextLimit = 4096
onFailure = "block"

[[hooks.PreToolUse.hooks]]
type = "mcp_tool"
server = "security"
tool = "scan"
input = { path = "${tool_input.file_path}", metadata = { enabled = true, retries = 2 } }
timeout = 30
statusMessage = "Scanning file"
includeWorkspaceRoots = true
additionalContextLimit = 8000
onFailure = "continue"
"#,
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp.send_config_requirements_read_request().await?;
    let response: ConfigRequirementsReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;
    let requirements = response
        .requirements
        .expect("managed requirements should be returned");
    assert_eq!(requirements.allow_remote_control, Some(false));
    assert_eq!(
        requirements
            .hooks
            .expect("managed hooks should be returned")
            .pre_tool_use
            .into_iter()
            .find(|group| group.matcher.as_deref() == Some("config-read-fixture"))
            .expect("fixture hook group should be returned")
            .hooks,
        vec![
            ConfiguredHookHandler::Command {
                command: "echo managed".to_string(),
                command_windows: None,
                timeout_sec: None,
                r#async: false,
                status_message: None,
                on_failure: Some(codex_app_server_protocol::ConfiguredHookFailurePolicy::Block),
                include_workspace_roots: true,
                additional_context_limit: Some(4_096),
            },
            ConfiguredHookHandler::McpTool {
                server: "security".to_string(),
                tool: "scan".to_string(),
                input: serde_json::from_value(json!({
                    "path": "${tool_input.file_path}",
                    "metadata": { "enabled": true, "retries": 2 },
                }))?,
                timeout_sec: Some(30),
                status_message: Some("Scanning file".to_string()),
                on_failure: Some(codex_app_server_protocol::ConfiguredHookFailurePolicy::Continue),
                include_workspace_roots: true,
                additional_context_limit: Some(8_000),
            },
        ]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_requirements_read_includes_browser_and_computer_use_schema() -> Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join("requirements.toml"),
        r#"
allow_browser_and_computer_use = false

[browser_use]
allow_history_access = false
disable_auto_review = true
allow_global_persistent_approval = false

[browser_use.extension]
request_headers = [{ name = "x-browser-agent", value = "ChatGPT/{{session_id}}" }]

[browser_use.default_origin_policy]
access = "deny"
downloads = "allow"
uploads = "deny"
full_cdp_access = "allow"
auto_review = "deny"
persistent_approval = false
access_approval_lifetime = "turn"

[browser_use.origins."https://example.com"]
access = "allow"
downloads = "deny"
uploads = "allow"
full_cdp_access = "deny"
auto_review = "deny"
persistent_approval = true
access_approval_lifetime = "thread"

[computer_use]
allow_locked_computer_use = false
allow_persistent_approval = false
default_app_access = "deny"

[computer_use.macos.bundle_ids]
"com.apple.Safari" = "allow"

[computer_use.windows.aumids]
"Microsoft.Paint_8wekyb3d8bbwe!App" = "allow"

[[computer_use.windows.exes]]
publisher_name = "CN=Google LLC"
product_name = "Google Chrome"
binary_name = "chrome.exe"
access = "deny"
"#,
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build()
        .await?;
    timeout(DEFAULT_READ_TIMEOUT, mcp.initialize()).await??;

    let request_id = mcp.send_config_requirements_read_request().await?;
    let response: ConfigRequirementsReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;
    let requirements = response
        .requirements
        .expect("managed requirements should be returned");
    assert_eq!(requirements.allow_browser_and_computer_use, Some(false));
    assert_eq!(
        requirements.browser_use,
        Some(BrowserUseRequirements {
            extension: Some(codex_app_server_protocol::BrowserUseExtensionRequirements {
                request_headers: Some(vec![codex_app_server_protocol::RequestHeader {
                    name: "x-browser-agent".to_string(),
                    value: "ChatGPT/{{session_id}}".to_string(),
                }]),
            }),
            allow_webmcp: None,
            bypass_network_sandbox_policy: None,
            allow_history_access: Some(false),
            disable_auto_review: Some(true),
            allow_global_persistent_approval: Some(false),
            default_origin_policy: Some(BrowserUseOriginPolicy {
                access: Some(AllowDenyRequirement::Deny),
                downloads: Some(AllowDenyRequirement::Allow),
                uploads: Some(AllowDenyRequirement::Deny),
                full_cdp_access: Some(AllowDenyRequirement::Allow),
                auto_review: Some(AllowDenyRequirement::Deny),
                persistent_approval: Some(false),
                access_approval_lifetime: Some(BrowserUseAccessApprovalLifetime::Turn),
            }),
            origins: Some(BTreeMap::from([(
                "https://example.com".to_string(),
                BrowserUseOriginPolicy {
                    access: Some(AllowDenyRequirement::Allow),
                    downloads: Some(AllowDenyRequirement::Deny),
                    uploads: Some(AllowDenyRequirement::Allow),
                    full_cdp_access: Some(AllowDenyRequirement::Deny),
                    auto_review: Some(AllowDenyRequirement::Deny),
                    persistent_approval: Some(true),
                    access_approval_lifetime: Some(BrowserUseAccessApprovalLifetime::Thread),
                },
            )])),
        })
    );
    assert_eq!(
        requirements.computer_use,
        Some(ComputerUseRequirements {
            allow_locked_computer_use: Some(false),
            allow_persistent_approval: Some(false),
            default_app_access: Some(AllowDenyRequirement::Deny),
            macos: Some(ComputerUseMacosRequirements {
                bundle_ids: Some(BTreeMap::from([(
                    "com.apple.Safari".to_string(),
                    AllowDenyRequirement::Allow,
                )])),
            }),
            windows: Some(ComputerUseWindowsRequirements {
                aumids: Some(BTreeMap::from([(
                    "Microsoft.Paint_8wekyb3d8bbwe!App".to_string(),
                    AllowDenyRequirement::Allow,
                )])),
                exes: Some(vec![ComputerUseWindowsExeRequirement {
                    publisher_name: "CN=Google LLC".to_string(),
                    product_name: "Google Chrome".to_string(),
                    binary_name: Some("chrome.exe".to_string()),
                    access: AllowDenyRequirement::Deny,
                }]),
            }),
        })
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_requirements_read_includes_in_app_updates_policy() -> Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join("requirements.toml"),
        r#"
[features]
in_app_updates = false
"#,
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build()
        .await?;
    timeout(DEFAULT_READ_TIMEOUT, mcp.initialize()).await??;

    let request_id = mcp.send_config_requirements_read_request().await?;
    let response: ConfigRequirementsReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    assert_eq!(
        response
            .requirements
            .and_then(|requirements| requirements.feature_requirements),
        Some(std::collections::BTreeMap::from([(
            "in_app_updates".to_string(),
            false,
        )]))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_requirements_read_includes_managed_model_policy_and_instructions() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(
        &codex_home,
        "developer_instructions = \"ordinary instructions\"\n",
    )?;
    std::fs::write(
        codex_home.path().join("requirements.toml"),
        r#"
additional_developer_instructions = "Follow the managed policy.\nPreserve its formatting."

[auto_review]
required_on_models = ["gpt-protected", "gpt-sensitive"]
ignore_rules = ["gpt-protected"]

[models.new_thread]
model = "gpt-managed"
model_reasoning_effort = "medium"
service_tier = "fast"
"#,
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp.send_config_requirements_read_request().await?;
    let response: ConfigRequirementsReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    let requirements = response.requirements.expect("managed requirements");
    assert_eq!(
        requirements.additional_developer_instructions.as_deref(),
        Some("Follow the managed policy.\nPreserve its formatting.")
    );
    let auto_review = requirements
        .auto_review
        .expect("managed automatic-review requirements");
    assert_eq!(
        auto_review.required_on_models,
        Some(vec![
            "gpt-protected".to_string(),
            "gpt-sensitive".to_string()
        ])
    );
    assert_eq!(
        auto_review.ignore_rules,
        Some(vec!["gpt-protected".to_string()])
    );
    let models = requirements.models.expect("managed model requirements");
    let defaults = models.new_thread.expect("managed new-thread defaults");
    assert_eq!(defaults.model.as_deref(), Some("gpt-managed"));
    assert_eq!(
        defaults.model_reasoning_effort,
        Some(ReasoningEffort::Medium)
    );
    assert_eq!(defaults.service_tier.as_deref(), Some("fast"));

    let config_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let config: ConfigReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(config_id)).await??;
    assert_eq!(
        (
            config.config.developer_instructions.as_deref(),
            config
                .config
                .additional
                .get("additional_developer_instructions"),
        ),
        (Some("ordinary instructions"), None),
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_read_disables_guardian_v2_when_managed_config_requires_guardian_v1() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(&codex_home, "[features]\nguardianv2 = true\n")?;
    std::fs::write(
        codex_home.path().join("requirements.toml"),
        "allowed_approvals_reviewers = [\"auto_review\"]\n",
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let ConfigReadResponse { config, .. } =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    assert_eq!(
        config
            .additional
            .get("features")
            .and_then(|features| features.get("guardianv2")),
        Some(&json!(false))
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_otel_tracestate_merges_fields_and_protects_only_required_fields() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(
        &codex_home,
        r#"[otel.tracestate.vendor]
tenant = "user"
region = "us"
"#,
    )?;
    std::fs::write(
        codex_home.path().join("requirements.toml"),
        "[otel.tracestate.vendor]\ntenant = \"enterprise\"\n",
    )?;
    let mut app_server = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let read_id = app_server
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let response: ConfigReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(read_id)).await??;
    assert_eq!(
        response.config.additional["otel"]["tracestate"],
        json!({ "vendor": { "tenant": "enterprise", "region": "us" } }),
    );
    assert!(
        !response
            .origins
            .contains_key("otel.tracestate.vendor.tenant")
    );
    assert!(
        response
            .origins
            .contains_key("otel.tracestate.vendor.region")
    );

    let write_id = app_server
        .send_config_value_write_request(ConfigValueWriteParams {
            file_path: None,
            key_path: "otel.tracestate.vendor.region".to_string(),
            value: json!("eu"),
            merge_strategy: MergeStrategy::Replace,
            expected_version: None,
        })
        .await?;
    let _: ConfigWriteResponse =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(write_id)).await??;

    for key_path in [
        "otel.tracestate.vendor.tenant",
        "otel.tracestate.vendor",
        "otel.tracestate",
    ] {
        let write_id = app_server
            .send_config_value_write_request(ConfigValueWriteParams {
                file_path: None,
                key_path: key_path.to_string(),
                value: json!("user"),
                merge_strategy: MergeStrategy::Replace,
                expected_version: None,
            })
            .await?;
        let error: JSONRPCError = timeout(
            DEFAULT_READ_TIMEOUT,
            app_server.read_stream_until_error_message(RequestId::Integer(write_id)),
        )
        .await??;
        assert_eq!(
            error
                .error
                .data
                .as_ref()
                .and_then(|data| data.get("config_write_error_code")),
            Some(&json!("configRequirementReadonly")),
            "{key_path}",
        );
    }
    let read_id = app_server
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let response: ConfigReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(read_id)).await??;
    assert_eq!(
        response.config.additional["otel"]["tracestate"],
        json!({ "vendor": { "tenant": "enterprise", "region": "eu" } }),
    );
    Ok(())
}

#[test_case::test_case("json", "none"; "json_and_disabled_metrics")]
#[test_case::test_case("binary", "statsig"; "binary_and_statsig_metrics")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_requirements_read_redacts_otel_exporter_headers(
    protocol: &str,
    metrics_exporter: &str,
) -> Result<()> {
    let codex_home = TempDir::new()?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let helper = if cfg!(windows) {
        "C:/company/otel-headers.exe"
    } else {
        "/opt/company/otel-headers"
    };
    // Read policy without starting exporters or opening the example TLS files.
    std::fs::write(
        codex_home.path().join("requirements.toml"),
        r#"[otel]
headers_helper = "$HELPER"
headers_helper_refresh_interval_ms = 60000
tool_result = { max_bytes = 1024 }
log_user_prompt = false
log_sse_deltas = false
log_agent_responses = true
log_guardian_assessments = false
environment = "managed"
exporter = { otlp-http = { endpoint = "http://127.0.0.1:1/v1/logs", protocol = "$PROTOCOL", headers = { Authorization = "Bearer managed-token" }, tls = { ca-certificate = "ca.pem", client-certificate = "client.pem", client-private-key = "client-key.pem" } } }
trace_exporter = { otlp-grpc = { endpoint = "http://127.0.0.1:4317", headers = { "x-api-key" = "managed-grpc-secret" }, tls = { ca-certificate = "ca.pem" } } }
metrics_exporter = "$METRICS_EXPORTER"
span_attributes = { "service.name" = "managed-service" }
resource_attributes = { "deployment.team.name" = "platform" }
tracestate = { managed = { tenant = "enterprise" } }"#
            .replace("$HELPER", helper)
            .replace("$PROTOCOL", protocol)
            .replace("$METRICS_EXPORTER", metrics_exporter),
    )?;
    let request_id = mcp.send_config_requirements_read_request().await?;
    let response: serde_json::Value =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;
    assert_eq!(
        response["requirements"]["otel"],
        json!({
            "headers_helper": helper,
            "headers_helper_refresh_interval_ms": 60000,
            "tool_result": { "max_bytes": 1024 },
            "log_user_prompt": false,
            "log_sse_deltas": false,
            "log_agent_responses": true,
            "log_guardian_assessments": false,
            "environment": "managed",
            "exporter": {
                "otlp-http": {
                    "endpoint": "http://127.0.0.1:1/v1/logs",
                    "headers": { "Authorization": "[redacted]" },
                    "protocol": protocol,
                    "tls": {
                        "ca-certificate": codex_home.path().join("ca.pem"),
                        "client-certificate": codex_home.path().join("client.pem"),
                        "client-private-key": codex_home.path().join("client-key.pem"),
                    },
                },
            },
            "trace_exporter": {
                "otlp-grpc": {
                    "endpoint": "http://127.0.0.1:4317",
                    "headers": { "x-api-key": "[redacted]" },
                    "tls": {
                        "ca-certificate": codex_home.path().join("ca.pem"),
                        "client-certificate": null,
                        "client-private-key": null,
                    },
                },
            },
            "metrics_exporter": metrics_exporter,
            "span_attributes": { "service.name": "managed-service" },
            "resource_attributes": { "deployment.team.name": "platform" },
            "tracestate": { "managed": { "tenant": "enterprise" } },
        })
    );
    // API clients must preserve certificate paths from servers on either OS.
    let mut response = response;
    response["requirements"]["otel"]["exporter"]["otlp-http"]["tls"]["ca-certificate"] =
        json!(r"C:\certs\ca.pem");
    response["requirements"]["otel"]["trace_exporter"]["otlp-grpc"]["tls"]["ca-certificate"] =
        json!("/etc/certs/ca.pem");
    let typed: ConfigRequirementsReadResponse = serde_json::from_value(response.clone())?;
    assert_eq!(
        serde_json::to_value(
            typed
                .requirements
                .and_then(|requirements| requirements.otel)
        )?,
        response["requirements"]["otel"]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_read_redacts_otel_exporter_headers_from_effective_config_and_layers() -> Result<()>
{
    let codex_home = TempDir::new()?;
    write_config(
        &codex_home,
        r#"[otel]
exporter = { otlp-http = { endpoint = "http://127.0.0.1:1/v1/logs", protocol = "json", headers = { Authorization = "logs-secret" } } }
trace_exporter = { otlp-grpc = { endpoint = "http://127.0.0.1:1", headers = { Authorization = "traces-secret" } } }
metrics_exporter = { otlp-http = { endpoint = "http://127.0.0.1:1/v1/metrics", protocol = "binary", headers = { Authorization = "metrics-secret" } } }"#,
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .with_args(&[
            "-c",
            "otel.exporter.otlp-http.headers.Authorization='session-secret'",
        ])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let request_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: true,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let response: ConfigReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;
    let serialized = serde_json::to_string(&response)?;
    let effective_otel = response
        .config
        .additional
        .get("otel")
        .expect("effective OTEL config");
    let layers = response.layers.as_ref().expect("included config layers");
    let user_otel = layers
        .iter()
        .find(|layer| matches!(&layer.name, ConfigLayerSource::User { .. }))
        .and_then(|layer| layer.config.get("otel"))
        .expect("user OTEL config layer");

    let flags = layers
        .iter()
        .find(|layer| matches!(layer.name, ConfigLayerSource::SessionFlags))
        .expect("session flags");
    assert_eq!(
        flags.config["otel"],
        json!({
            "exporter": { "otlp-http": { "headers": { "Authorization": "[redacted]" } } }
        })
    );
    assert!(!serialized.contains("session-secret"));

    for (field, transport, secret) in [
        ("exporter", "otlp-http", "logs-secret"),
        ("trace_exporter", "otlp-grpc", "traces-secret"),
        ("metrics_exporter", "otlp-http", "metrics-secret"),
    ] {
        let expected = json!({ "Authorization": "[redacted]" });
        assert_eq!(effective_otel[field][transport]["headers"], expected);
        assert_eq!(user_otel[field][transport]["headers"], expected);
        assert!(!serialized.contains(secret), "response leaked {field}");
    }

    Ok(())
}

#[tokio::test]
async fn config_read_with_relative_cwd_picks_up_external_edits() -> Result<()> {
    let home = TempDir::new()?;
    write_config(&home, r#"model = "before""#)?;
    let mut server = TestAppServer::builder()
        .with_codex_home(home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let mut models = Vec::new();
    for model in ["before", "after"] {
        write_config(&home, &format!(r#"model = "{model}""#))?;
        let id = server
            .send_config_read_request(ConfigReadParams {
                include_layers: false,
                exclude_origins: None,
                cwd: Some(".".into()),
            })
            .await?;
        let response: ConfigReadResponse =
            timeout(DEFAULT_READ_TIMEOUT, server.read_response(id)).await??;
        models.push(response.config.model);
    }
    assert_eq!(models, [Some("before".into()), Some("after".into())]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_read_returns_effective_and_layers() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(
        &codex_home,
        r#"
model = "gpt-user"
sandbox_mode = "workspace-write"
"#,
    )?;
    let codex_home_path = codex_home.path().canonicalize()?;
    let user_file = AbsolutePathBuf::try_from(codex_home_path.join("config.toml"))?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: true,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let ConfigReadResponse {
        config,
        origins,
        layers,
    } = timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    assert_eq!(config.model.as_deref(), Some("gpt-user"));
    assert_eq!(
        origins.get("model").expect("origin").name,
        ConfigLayerSource::User {
            file: user_file.clone(),
            profile: None,
        }
    );
    assert!(
        origins
            .values()
            .all(|origin| !matches!(&origin.name, ConfigLayerSource::PackagedDefaults { .. }))
    );
    let layers = layers.expect("layers present");
    assert_config_layers(&layers, user_file, /*managed_file*/ None);

    let request_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: true,
            exclude_origins: Some(true),
            cwd: None,
        })
        .await?;
    let compact: ConfigReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;
    assert_eq!(
        compact,
        ConfigReadResponse {
            config,
            origins: std::collections::HashMap::new(),
            layers: Some(layers),
        }
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_read_includes_tools() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(
        &codex_home,
        r#"
model = "gpt-user"

[tools.web_search]
context_size = "low"
allowed_domains = ["example.com"]
"#,
    )?;
    let codex_home_path = codex_home.path().canonicalize()?;
    let user_file = AbsolutePathBuf::try_from(codex_home_path.join("config.toml"))?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: true,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let ConfigReadResponse {
        config,
        origins,
        layers,
    } = timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    let tools = config.tools.expect("tools present");
    assert_eq!(
        tools,
        ToolsV2 {
            web_search: Some(WebSearchToolConfig {
                context_size: Some(WebSearchContextSize::Low),
                allowed_domains: Some(vec!["example.com".to_string()]),
                location: None,
            }),
        }
    );
    assert_eq!(
        origins
            .get("tools.web_search.context_size")
            .expect("origin")
            .name,
        ConfigLayerSource::User {
            file: user_file.clone(),
            profile: None,
        }
    );
    assert_eq!(
        origins
            .get("tools.web_search.allowed_domains.0")
            .expect("origin")
            .name,
        ConfigLayerSource::User {
            file: user_file.clone(),
            profile: None,
        }
    );
    let layers = layers.expect("layers present");
    assert_config_layers(&layers, user_file, /*managed_file*/ None);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_read_includes_browser_and_computer_use_config() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(
        &codex_home,
        r#"
[browser_use]
allow_history_access = true

[browser_use.default_origin_policy]
access = "deny"
downloads = "allow"

[browser_use.origins."https://example.com"]
downloads = "deny"
uploads = "allow"

[computer_use]
default_app_access = "deny"

[computer_use.macos.bundle_ids]
"com.apple.Safari" = "allow"

[computer_use.windows.aumids]
"Microsoft.Paint_8wekyb3d8bbwe!App" = "deny"

[[computer_use.windows.exes]]
publisher_name = "CN=Google LLC"
product_name = "Google Chrome"
binary_name = "chrome.exe"
access = "allow"
"#,
    )?;
    std::fs::write(
        codex_home.path().join("requirements.toml"),
        r#"
allow_browser_and_computer_use = false

[browser_use]
allow_history_access = false
allow_global_persistent_approval = false

[browser_use.default_origin_policy]
access = "allow"

[computer_use]
default_app_access = "allow"
"#,
    )?;

    let workspace = TempDir::new()?;
    let project_config_dir = workspace.path().join(".codex");
    std::fs::create_dir_all(&project_config_dir)?;
    std::fs::write(
        project_config_dir.join("config.toml"),
        r#"
[browser_use.default_origin_policy]
uploads = "deny"
full_cdp_access = "allow"

[browser_use.origins."https://example.com"]
access = "allow"
full_cdp_access = "deny"

[computer_use.macos.bundle_ids]
"com.apple.TextEdit" = "allow"
"com.apple.Safari" = "deny"

[computer_use.windows.aumids]
"Microsoft.WindowsCalculator_8wekyb3d8bbwe!App" = "allow"

[[computer_use.windows.exes]]
publisher_name = "CN=Microsoft Corporation"
product_name = "Microsoft Visual Studio Code"
access = "deny"
"#,
    )?;
    set_project_trust_level(codex_home.path(), workspace.path(), TrustLevel::Trusted)?;
    let codex_home_path = codex_home.path().canonicalize()?;
    let user_file = AbsolutePathBuf::try_from(codex_home_path.join("config.toml"))?;
    let project_config = AbsolutePathBuf::try_from(project_config_dir)?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: Some(workspace.path().to_string_lossy().into_owned()),
        })
        .await?;
    let ConfigReadResponse {
        config, origins, ..
    } = timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    assert_eq!(
        config.browser_use,
        Some(BrowserUseConfig {
            allow_history_access: Some(true),
            default_origin_policy: Some(BrowserUseOriginPolicyConfig {
                access: Some(AllowDenyRequirement::Deny),
                downloads: Some(AllowDenyRequirement::Allow),
                uploads: Some(AllowDenyRequirement::Deny),
                full_cdp_access: Some(AllowDenyRequirement::Allow),
            }),
            origins: Some(BTreeMap::from([(
                "https://example.com".to_string(),
                BrowserUseOriginPolicyConfig {
                    access: Some(AllowDenyRequirement::Allow),
                    downloads: Some(AllowDenyRequirement::Deny),
                    uploads: Some(AllowDenyRequirement::Allow),
                    full_cdp_access: Some(AllowDenyRequirement::Deny),
                },
            )])),
        })
    );
    assert_eq!(
        config.computer_use,
        Some(ComputerUseConfig {
            default_app_access: Some(AllowDenyRequirement::Deny),
            macos: Some(ComputerUseMacosConfig {
                bundle_ids: Some(BTreeMap::from([
                    ("com.apple.Safari".to_string(), AllowDenyRequirement::Deny,),
                    (
                        "com.apple.TextEdit".to_string(),
                        AllowDenyRequirement::Allow,
                    ),
                ])),
            }),
            windows: Some(ComputerUseWindowsConfig {
                aumids: Some(BTreeMap::from([
                    (
                        "Microsoft.Paint_8wekyb3d8bbwe!App".to_string(),
                        AllowDenyRequirement::Deny,
                    ),
                    (
                        "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".to_string(),
                        AllowDenyRequirement::Allow,
                    ),
                ])),
                exes: Some(vec![ComputerUseWindowsExeConfig {
                    publisher_name: "CN=Microsoft Corporation".to_string(),
                    product_name: "Microsoft Visual Studio Code".to_string(),
                    binary_name: None,
                    access: AllowDenyRequirement::Deny,
                }]),
            }),
        })
    );
    assert_eq!(
        origins
            .get("browser_use.default_origin_policy.access")
            .expect("user policy origin")
            .name,
        ConfigLayerSource::User {
            file: user_file.clone(),
            profile: None,
        }
    );
    assert_eq!(
        origins
            .get("browser_use.default_origin_policy.full_cdp_access")
            .expect("project policy origin")
            .name,
        ConfigLayerSource::Project {
            dot_codex_folder: project_config.clone(),
        }
    );
    assert_eq!(
        origins
            .get("browser_use.allow_history_access")
            .expect("user browser use origin")
            .name,
        ConfigLayerSource::User {
            file: user_file,
            profile: None,
        }
    );
    assert_eq!(
        origins
            .get("computer_use.windows.exes.0.access")
            .expect("project computer use origin")
            .name,
        ConfigLayerSource::Project {
            dot_codex_folder: project_config,
        }
    );

    let request_id = mcp.send_config_requirements_read_request().await?;
    let response: ConfigRequirementsReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;
    let requirements = response
        .requirements
        .expect("managed requirements should be returned");
    assert_eq!(requirements.allow_browser_and_computer_use, Some(false));
    assert_eq!(
        requirements.browser_use,
        Some(BrowserUseRequirements {
            extension: None,
            allow_webmcp: None,
            bypass_network_sandbox_policy: None,
            allow_history_access: Some(false),
            disable_auto_review: None,
            allow_global_persistent_approval: Some(false),
            default_origin_policy: Some(BrowserUseOriginPolicy {
                access: Some(AllowDenyRequirement::Allow),
                downloads: None,
                uploads: None,
                full_cdp_access: None,
                auto_review: None,
                persistent_approval: None,
                access_approval_lifetime: None,
            }),
            origins: None,
        })
    );
    assert_eq!(
        requirements.computer_use,
        Some(ComputerUseRequirements {
            allow_locked_computer_use: None,
            allow_persistent_approval: None,
            default_app_access: Some(AllowDenyRequirement::Allow),
            macos: None,
            windows: None,
        })
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_read_accepts_legacy_forced_chatgpt_workspace_id() -> Result<()> {
    const WORKSPACE_ID: &str = "123e4567-e89b-42d3-a456-426614174000";

    let codex_home = TempDir::new()?;
    write_config(
        &codex_home,
        &format!(
            r#"
forced_chatgpt_workspace_id = "{WORKSPACE_ID}"
"#
        ),
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let ConfigReadResponse { config, .. } =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    assert_eq!(
        config.forced_chatgpt_workspace_id,
        Some(ForcedChatgptWorkspaceIds::Single(WORKSPACE_ID.to_string()))
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_read_accepts_forced_chatgpt_workspace_id_list() -> Result<()> {
    const WORKSPACE_ID_A: &str = "123e4567-e89b-42d3-a456-426614174000";
    const WORKSPACE_ID_B: &str = "123e4567-e89b-42d3-a456-426614174001";

    let codex_home = TempDir::new()?;
    write_config(
        &codex_home,
        &format!(
            r#"
forced_chatgpt_workspace_id = ["{WORKSPACE_ID_A}", "{WORKSPACE_ID_B}"]
"#
        ),
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let ConfigReadResponse { config, .. } =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    assert_eq!(
        config.forced_chatgpt_workspace_id,
        Some(ForcedChatgptWorkspaceIds::Multiple(vec![
            WORKSPACE_ID_A.to_string(),
            WORKSPACE_ID_B.to_string(),
        ]))
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_read_includes_nested_web_search_tool_config() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(
        &codex_home,
        r#"
web_search = "live"

[tools.web_search]
context_size = "high"
allowed_domains = ["example.com"]
location = { country = "US", city = "New York", timezone = "America/New_York" }
"#,
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let ConfigReadResponse { config, .. } =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    assert_eq!(
        config.tools.expect("tools present").web_search,
        Some(WebSearchToolConfig {
            context_size: Some(WebSearchContextSize::High),
            allowed_domains: Some(vec!["example.com".to_string()]),
            location: Some(WebSearchLocation {
                country: Some("US".to_string()),
                region: None,
                city: Some("New York".to_string()),
                timezone: Some("America/New_York".to_string()),
            }),
        }),
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_read_ignores_bool_web_search_tool_config() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(
        &codex_home,
        r#"
[tools]
web_search = true
"#,
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let ConfigReadResponse { config, .. } =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    assert_eq!(config.tools.expect("tools present").web_search, None,);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_read_includes_apps() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(
        &codex_home,
        r#"
[apps._default]
approvals_reviewer = "auto_review"
default_tools_approval_mode = "writes"

[apps.app1]
enabled = false
omit_tools_from = ["deferred"]
approvals_reviewer = "user"
destructive_enabled = false
default_tools_approval_mode = "prompt"
tools.list.approvals_reviewer = "auto_review"

[apps.app1.links.link_work]
approvals_reviewer = "auto_review"
default_tools_approval_mode = "approve"

[apps.app1.links.link_personal]
default_tools_approval_mode = "writes"

[apps.app_without_links]
enabled = true

[apps.app_with_empty_links]
omit_tools_from = []

[apps.app_with_empty_links.links]

[plugins."sample@test".apps.app1]
enabled = true
[plugins."sample@test".apps.app1.tools.list]
enabled = false
"#,
    )?;
    let codex_home_path = codex_home.path().canonicalize()?;
    let user_file = AbsolutePathBuf::try_from(codex_home_path.join("config.toml"))?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: true,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let response: serde_json::Value =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;
    assert_eq!(
        response["config"]["apps"]["app_without_links"].get("links"),
        Some(&json!(null)),
    );
    assert_eq!(
        response["config"]["apps"]["app_with_empty_links"].get("links"),
        Some(&json!({})),
    );
    assert_eq!(
        response["config"]["apps"]["app1"]["tools"]["list"].get("approvals_reviewer"),
        Some(&json!("auto_review")),
    );
    let ConfigReadResponse {
        config,
        origins,
        layers,
    } = serde_json::from_value(response)?;

    assert_eq!(
        config.apps,
        Some(AppsConfig {
            default: Some(AppsDefaultConfig {
                enabled: true,
                approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
                destructive_enabled: true,
                open_world_enabled: true,
                default_tools_approval_mode: Some(AppToolApproval::Writes),
            }),
            apps: std::collections::HashMap::from([
                (
                    "app1".to_string(),
                    AppConfig {
                        enabled: false,
                        omit_tools_from: Some(vec![ToolExposureSurface::Deferred]),
                        approvals_reviewer: Some(ApprovalsReviewer::User),
                        destructive_enabled: Some(false),
                        open_world_enabled: None,
                        default_tools_approval_mode: Some(AppToolApproval::Prompt),
                        default_tools_enabled: None,
                        tools: Some(serde_json::from_value(json!({
                            "list": {"enabled": false, "approvals_reviewer": "auto_review"}
                        }))?),
                        links: Some(AppLinksConfig {
                            links: std::collections::HashMap::from([
                                (
                                    "link_work".to_string(),
                                    AppLinkConfig {
                                        approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
                                        default_tools_approval_mode: Some(AppToolApproval::Approve),
                                    },
                                ),
                                (
                                    "link_personal".to_string(),
                                    AppLinkConfig {
                                        approvals_reviewer: None,
                                        default_tools_approval_mode: Some(AppToolApproval::Writes),
                                    },
                                ),
                            ]),
                        }),
                    },
                ),
                (
                    "app_without_links".to_string(),
                    AppConfig {
                        enabled: true,
                        omit_tools_from: None,
                        approvals_reviewer: None,
                        destructive_enabled: None,
                        open_world_enabled: None,
                        default_tools_approval_mode: None,
                        default_tools_enabled: None,
                        tools: None,
                        links: None,
                    },
                ),
                (
                    "app_with_empty_links".to_string(),
                    AppConfig {
                        enabled: true,
                        omit_tools_from: Some(vec![]),
                        approvals_reviewer: None,
                        destructive_enabled: None,
                        open_world_enabled: None,
                        default_tools_approval_mode: None,
                        default_tools_enabled: None,
                        tools: None,
                        links: Some(AppLinksConfig {
                            links: std::collections::HashMap::new(),
                        }),
                    },
                ),
            ]),
        })
    );
    assert_eq!(
        origins
            .get("apps._default.approvals_reviewer")
            .expect("origin")
            .name,
        ConfigLayerSource::User {
            file: user_file.clone(),
            profile: None,
        }
    );
    assert_eq!(
        origins
            .get("apps._default.default_tools_approval_mode")
            .expect("origin")
            .name,
        ConfigLayerSource::User {
            file: user_file.clone(),
            profile: None,
        }
    );
    assert_eq!(
        origins.get("apps.app1.enabled").expect("origin").name,
        ConfigLayerSource::User {
            file: user_file.clone(),
            profile: None,
        }
    );
    assert_eq!(
        origins
            .get("apps.app1.approvals_reviewer")
            .expect("origin")
            .name,
        ConfigLayerSource::User {
            file: user_file.clone(),
            profile: None,
        }
    );
    assert_eq!(
        origins
            .get("apps.app1.destructive_enabled")
            .expect("origin")
            .name,
        ConfigLayerSource::User {
            file: user_file.clone(),
            profile: None,
        }
    );
    assert_eq!(
        origins
            .get("apps.app1.default_tools_approval_mode")
            .expect("origin")
            .name,
        ConfigLayerSource::User {
            file: user_file.clone(),
            profile: None,
        }
    );

    let layers = layers.expect("layers present");
    assert_eq!(
        origins["apps.app1.tools.list.enabled"],
        origins["plugins.sample@test.apps.app1.tools.list.enabled"],
    );
    assert_config_layers(&layers, user_file, /*managed_file*/ None);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_read_includes_desktop_settings() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(
        &codex_home,
        r#"
[desktop]
appearanceTheme = "dark"
selected-avatar-id = "codex"

[desktop.workspace]
collapsed = true
width = 320
"#,
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let ConfigReadResponse { config, .. } =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    let desktop = config.desktop.expect("desktop settings present");
    assert_eq!(desktop.get("appearanceTheme"), Some(&json!("dark")));
    assert_eq!(desktop.get("selected-avatar-id"), Some(&json!("codex")));
    assert_eq!(
        desktop.get("workspace"),
        Some(&json!({
            "collapsed": true,
            "width": 320,
        }))
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_read_includes_project_layers_for_cwd() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(&codex_home, r#"model = "gpt-user""#)?;

    let workspace = TempDir::new()?;
    let project_config_dir = workspace.path().join(".codex");
    std::fs::create_dir_all(&project_config_dir)?;
    std::fs::write(
        project_config_dir.join("config.toml"),
        r#"
model_reasoning_effort = "high"
"#,
    )?;
    set_project_trust_level(codex_home.path(), workspace.path(), TrustLevel::Trusted)?;
    let project_config = AbsolutePathBuf::try_from(project_config_dir)?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: true,
            exclude_origins: None,
            cwd: Some(workspace.path().to_string_lossy().into_owned()),
        })
        .await?;
    let ConfigReadResponse {
        config, origins, ..
    } = timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    assert_eq!(config.model_reasoning_effort, Some(ReasoningEffort::High));
    assert_eq!(
        origins.get("model_reasoning_effort").expect("origin").name,
        ConfigLayerSource::Project {
            dot_codex_folder: project_config
        }
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_read_respects_managed_project_root_markers() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(&codex_home, "model_context_window = 16384\n")?;
    let workspace = TempDir::new()?;
    let ancestor_config = workspace.path().join(".codex");
    let child = workspace.path().join("child");
    let child_config = child.join(".codex");
    for dir in [
        workspace.path().join(".git"),
        ancestor_config.clone(),
        child_config.clone(),
    ] {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(workspace.path().join(".git/HEAD"), "ref: refs/heads/main\n")?;
    std::fs::write(
        ancestor_config.join("config.toml"),
        "model_context_window = 32768\n",
    )?;
    std::fs::write(
        child_config.join("config.toml"),
        "model_reasoning_effort = \"high\"\n",
    )?;
    set_project_trust_level(codex_home.path(), workspace.path(), TrustLevel::Trusted)?;
    let managed_path = codex_home.path().join("managed_config.toml");
    std::fs::write(&managed_path, "project_root_markers = []\n")?;
    let managed_path = managed_path.to_string_lossy().into_owned();

    let mut app_server = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .with_env_overrides(&[("CODEX_APP_SERVER_MANAGED_CONFIG_PATH", Some(&managed_path))])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let request_id = app_server
        .send_config_read_request(ConfigReadParams {
            include_layers: true,
            exclude_origins: None,
            cwd: Some(child.to_string_lossy().into_owned()),
        })
        .await?;
    let ConfigReadResponse { config, layers, .. } =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(request_id)).await??;

    assert_eq!(
        (
            config.additional.get("project_root_markers"),
            config.model_context_window,
            config.model_reasoning_effort,
        ),
        (Some(&json!([])), Some(16384), Some(ReasoningEffort::High))
    );
    let project_layers = layers
        .expect("layers present")
        .into_iter()
        .filter_map(|layer| {
            if let ConfigLayerSource::Project { dot_codex_folder } = layer.name {
                Some((dot_codex_folder, layer.config, layer.disabled_reason))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(
        project_layers,
        vec![(
            AbsolutePathBuf::try_from(child_config)?,
            json!({"model_reasoning_effort": "high"}),
            None,
        )]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_read_includes_system_layer_and_overrides() -> Result<()> {
    let codex_home = TempDir::new()?;
    let user_dir = test_path_buf_with_windows("/user", Some(r"C:\Users\user"));
    let system_dir = test_path_buf_with_windows("/system", Some(r"C:\System"));
    write_config(
        &codex_home,
        &format!(
            r#"
model = "gpt-user"
approval_policy = "on-request"
sandbox_mode = "workspace-write"

[sandbox_workspace_write]
writable_roots = [{}]
network_access = true
"#,
            serde_json::json!(user_dir)
        ),
    )?;
    let codex_home_path = codex_home.path().canonicalize()?;
    let user_file = AbsolutePathBuf::try_from(codex_home_path.join("config.toml"))?;

    let managed_path = codex_home.path().join("managed_config.toml");
    let managed_file = AbsolutePathBuf::try_from(managed_path.clone())?;
    std::fs::write(
        &managed_path,
        format!(
            r#"
model = "gpt-system"
approval_policy = "never"

[sandbox_workspace_write]
writable_roots = [{}]
"#,
            serde_json::json!(system_dir.clone())
        ),
    )?;

    let managed_path_str = managed_path.display().to_string();

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .with_env_overrides(&[(
            "CODEX_APP_SERVER_MANAGED_CONFIG_PATH",
            Some(&managed_path_str),
        )])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: true,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let ConfigReadResponse {
        config,
        origins,
        layers,
    } = timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    assert_eq!(config.model.as_deref(), Some("gpt-system"));
    assert_eq!(
        origins.get("model").expect("origin").name,
        ConfigLayerSource::LegacyManagedConfigTomlFromFile {
            file: managed_file.clone(),
        }
    );

    assert_eq!(config.approval_policy, Some(AskForApproval::Never));
    assert_eq!(
        origins.get("approval_policy").expect("origin").name,
        ConfigLayerSource::LegacyManagedConfigTomlFromFile {
            file: managed_file.clone(),
        }
    );

    assert_eq!(config.sandbox_mode, Some(SandboxMode::WorkspaceWrite));
    assert_eq!(
        origins.get("sandbox_mode").expect("origin").name,
        ConfigLayerSource::User {
            file: user_file.clone(),
            profile: None,
        }
    );

    let sandbox = config
        .sandbox_workspace_write
        .as_ref()
        .expect("sandbox workspace write");
    assert_eq!(sandbox.writable_roots, vec![system_dir]);
    assert_eq!(
        origins
            .get("sandbox_workspace_write.writable_roots.0")
            .expect("origin")
            .name,
        ConfigLayerSource::LegacyManagedConfigTomlFromFile {
            file: managed_file.clone(),
        }
    );

    assert!(sandbox.network_access);
    assert_eq!(
        origins
            .get("sandbox_workspace_write.network_access")
            .expect("origin")
            .name,
        ConfigLayerSource::User {
            file: user_file.clone(),
            profile: None,
        }
    );

    let layers = layers.expect("layers present");
    assert_config_layers(&layers, user_file, Some(managed_file));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_value_write_replaces_value_despite_stale_daemon_update_setting() -> Result<()> {
    let temp_dir = TempDir::new()?;
    let codex_home = temp_dir.path().canonicalize()?;
    write_config(
        &temp_dir,
        r#"
model = "gpt-old"
[features]
daemon_updates = true
"#,
    )?;
    std::fs::write(
        codex_home.join("requirements.toml"),
        "[features]\ndaemon_updates = false\n",
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(&codex_home)
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let read_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let read: ConfigReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(read_id)).await??;
    let expected_version = read.origins.get("model").map(|m| m.version.clone());

    let write_id = mcp
        .send_config_value_write_request(ConfigValueWriteParams {
            file_path: None,
            key_path: "model".to_string(),
            value: json!("gpt-new"),
            merge_strategy: MergeStrategy::Replace,
            expected_version,
        })
        .await?;
    let write: ConfigWriteResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(write_id)).await??;
    let expected_file_path = AbsolutePathBuf::resolve_path_against_base("config.toml", codex_home);

    assert_eq!(write.status, WriteStatus::Ok);
    assert_eq!(write.file_path, expected_file_path);
    assert!(write.overridden_metadata.is_none());

    let verify_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let verify: ConfigReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(verify_id)).await??;
    assert_eq!(verify.config.model.as_deref(), Some("gpt-new"));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_provider_write_reports_source_displacement() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(&codex_home, "")?;
    let mut app_server = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .with_args(&[
            "-c",
            "features.network_proxy.credentials.enforced.env=['VENDOR_PASSWORD']",
            "-c",
            "features.network_proxy.credentials.enforced.patterns=['^pin_[a-z]{8}$']",
            "-c",
            "features.network_proxy.credentials.enforced.url_prefixes=['https://fixed.example']",
        ])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let mut provider = json!({
        "env": ["VENDOR_PASSWORD"],
        "patterns": ["^pin_[a-z]{8}$"],
        "url_prefixes": ["https://user.example"],
        "auth": ["bearer"],
    });
    for (suffix, value, overridden) in [
        ("", provider.clone(), true),
        (".url_prefixes", json!(["https://updated.example"]), true),
        (".env", json!(["OTHER_PASSWORD"]), false),
    ] {
        let write_id = app_server
            .send_config_value_write_request(ConfigValueWriteParams {
                file_path: None,
                key_path: format!("features.network_proxy.credentials.user_provider{suffix}"),
                value: value.clone(),
                merge_strategy: MergeStrategy::Upsert,
                expected_version: None,
            })
            .await?;
        let write: ConfigWriteResponse =
            timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(write_id)).await??;
        let expected = overridden.then_some((ConfigLayerSource::SessionFlags, json!(null)));
        assert_eq!(
            (
                write.status,
                write
                    .overridden_metadata
                    .map(|meta| { (meta.overriding_layer.name, meta.effective_value) })
            ),
            (
                if overridden {
                    WriteStatus::OkOverridden
                } else {
                    WriteStatus::Ok
                },
                expected,
            ),
        );

        if let Some(field) = suffix.strip_prefix('.') {
            provider[field] = value;
        }
        let saved: toml::Value = toml::from_str(&std::fs::read_to_string(
            codex_home.path().join("config.toml"),
        )?)?;
        assert_eq!(
            serde_json::to_value(
                &saved["features"]["network_proxy"]["credentials"]["user_provider"]
            )?,
            provider,
        );
        let read_id = app_server
            .send_config_read_request(ConfigReadParams {
                include_layers: false,
                exclude_origins: None,
                cwd: None,
            })
            .await?;
        let read: ConfigReadResponse =
            timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(read_id)).await??;
        assert_eq!(
            read.config.additional["features"]["network_proxy"]["credentials"].get("user_provider"),
            (!overridden).then_some(&provider),
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_provider_field_removal_uses_higher_same_id_definition() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(
        &codex_home,
        r#"[features.network_proxy.credentials.vendor]
env = ["VENDOR_PASSWORD"]
patterns = ["^pin_[a-z]{8}$"]
url_prefixes = ["https://fixed.example"]
"#,
    )?;
    let mut app_server = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_args(&[
            "-c",
            "features.network_proxy.credentials.vendor.url_prefixes=['https://fixed.example']",
        ])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let id = app_server
        .send_config_value_write_request(ConfigValueWriteParams {
            file_path: None,
            key_path: "features.network_proxy.credentials.vendor.url_prefixes".to_string(),
            value: json!(null),
            merge_strategy: MergeStrategy::Replace,
            expected_version: None,
        })
        .await?;
    let write: ConfigWriteResponse =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(id)).await??;
    assert_eq!(write.status, WriteStatus::OkOverridden);

    let saved: toml::Value = toml::from_str(&std::fs::read_to_string(
        codex_home.path().join("config.toml"),
    )?)?;
    assert_eq!(
        serde_json::to_value(&saved["features"]["network_proxy"]["credentials"]["vendor"])?,
        json!({ "env": ["VENDOR_PASSWORD"], "patterns": ["^pin_[a-z]{8}$"] }),
    );
    let id = app_server
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let read: ConfigReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(id)).await??;
    assert_eq!(
        read.config.additional["features"]["network_proxy"]["credentials"]["vendor"],
        json!({
            "env": ["VENDOR_PASSWORD"], "patterns": ["^pin_[a-z]{8}$"],
            "url_prefixes": ["https://fixed.example"], "auth": [],
        }),
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_provider_remapping_rejects_invalid_replacements_atomically() -> Result<()> {
    let codex_home = TempDir::new()?;
    let initial = r#"[features.network_proxy]
enabled = true
credential_broker = true
[features.network_proxy.credentials.a_working]
env = ["VENDOR_PASSWORD"]
patterns = ["^pin_[a-z]{8}$"]
url_prefixes = ["https://api.vendor.example"]
"#;
    write_config(&codex_home, initial)?;
    let mut app_server = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    for (key_path, merge_strategy, replacement) in [
        json!({ "env": ["VENDOR_PASSWORD"] }),
        json!({ "env": ["VENDOR_PASSWORD"], "patterns": ["["], "url_prefixes": ["https://api.vendor.example"] }),
        json!({ "env": ["VENDOR_PASSWORD"], "patterns": ["^pin_[a-z]{8}$"], "url_prefixes": ["http://api.vendor.example"] }),
        json!({ "env": ["VENDOR_PASSWORD"], "patterns": ["^pin_[a-z]{8}$"], "url_prefixes": ["https://api.vendor.example"], "auth": ["header"] }),
    ]
    .into_iter()
    .flat_map(|replacement| [
        ("features.network_proxy.credentials.z_new", MergeStrategy::Upsert, replacement.clone()),
        ("features.network_proxy.credentials.a_working", MergeStrategy::Replace, replacement.clone()),
        ("features.network_proxy.credentials", MergeStrategy::Replace, json!({ "a_working": replacement })),
    ])
    .chain([
        ("features.network_proxy.credentials.a_working.patterns", MergeStrategy::Upsert, json!(["["])),
        ("features.network_proxy.credentials.a_working.patterns", MergeStrategy::Replace, json!(["["])),
        ("features.network_proxy.credentials.a_working.patterns", MergeStrategy::Replace, json!(null)),
        ("features.network_proxy.credentials.a_working.url_prefixes", MergeStrategy::Upsert, json!(["http://api.vendor.example"])),
    ]) {
        let id = app_server
            .send_config_value_write_request(ConfigValueWriteParams {
                file_path: None,
                key_path: key_path.to_string(),
                value: replacement,
                merge_strategy,
                expected_version: None,
            })
            .await?;
        let error: JSONRPCError = timeout(
            DEFAULT_READ_TIMEOUT,
            app_server.read_stream_until_error_message(RequestId::Integer(id)),
        )
        .await??;
        assert_eq!(
            error
                .error
                .data
                .as_ref()
                .and_then(|data| data.get("config_write_error_code")),
            Some(&json!("configValidationError"))
        );
        assert_eq!(
            std::fs::read_to_string(codex_home.path().join("config.toml"))?,
            initial
        );
    }
    let id = app_server
        .send_config_batch_write_request(ConfigBatchWriteParams {
            file_path: None,
            edits: [
                ("a_working", "OTHER_PASSWORD"),
                ("b_incomplete", "VENDOR_PASSWORD"),
            ]
            .into_iter()
            .map(|(provider, source)| ConfigEdit {
                key_path: format!("features.network_proxy.credentials.{provider}.env"),
                value: json!([source]),
                merge_strategy: MergeStrategy::Upsert,
            })
            .collect(),
            expected_version: None,
            reload_user_config: false,
        })
        .await?;
    let error: JSONRPCError = timeout(
        DEFAULT_READ_TIMEOUT,
        app_server.read_stream_until_error_message(RequestId::Integer(id)),
    )
    .await??;
    assert_eq!(
        error
            .error
            .data
            .as_ref()
            .and_then(|data| data.get("config_write_error_code")),
        Some(&json!("configValidationError"))
    );
    assert_eq!(
        std::fs::read_to_string(codex_home.path().join("config.toml"))?,
        initial
    );
    let id = app_server
        .send_config_batch_write_request(ConfigBatchWriteParams {
            file_path: None,
            edits: [
                ("env", json!(["VENDOR_PASSWORD"])),
                ("patterns", json!(["^pin_[a-z]{8}$"])),
                ("url_prefix_from_env", json!("VENDOR_ENDPOINT")),
            ]
            .into_iter()
            .map(|(field, value)| ConfigEdit {
                key_path: format!("features.network_proxy.credentials.z_new.{field}"),
                value,
                merge_strategy: MergeStrategy::Upsert,
            })
            .collect(),
            expected_version: None,
            reload_user_config: false,
        })
        .await?;
    let written: ConfigWriteResponse =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(id)).await??;
    assert_eq!(written.status, WriteStatus::Ok);
    let id = app_server
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let read: ConfigReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(id)).await??;
    assert_eq!(
        read.config.additional["features"]["network_proxy"]["credentials"],
        json!({
            "z_new": { "env": ["VENDOR_PASSWORD"], "patterns": ["^pin_[a-z]{8}$"], "url_prefix_from_env": "VENDOR_ENDPOINT", "url_prefixes": [], "auth": [] },
        })
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_provider_upsert_persists_displaced_siblings() -> Result<()> {
    let upsert = |path: &str, value| ConfigEdit {
        key_path: format!("features.network_proxy.credentials{path}"),
        value,
        merge_strategy: MergeStrategy::Upsert,
    };
    for (mut edits, remapped_source) in [
        (
            vec![upsert(".z_new", json!({ "env": ["VENDOR_PASSWORD"] }))],
            None,
        ),
        (vec![upsert(".z_new.env", json!(["VENDOR_PASSWORD"]))], None),
        (
            vec![upsert(
                "",
                json!({ "z_new": { "env": ["VENDOR_PASSWORD"] } }),
            )],
            None,
        ),
        (
            vec![upsert(
                "",
                json!({
                    "a_old": { "env": ["NEW_PASSWORD"] },
                    "z_new": { "env": ["VENDOR_PASSWORD"] },
                }),
            )],
            Some("NEW_PASSWORD"),
        ),
        (
            vec![
                upsert(".z_new.env", json!(["VENDOR_PASSWORD"])),
                upsert(".a_old.env", json!(["OTHER_PASSWORD"])),
            ],
            Some("OTHER_PASSWORD"),
        ),
        (
            vec![
                upsert(".z_new", json!({ "env": ["VENDOR_PASSWORD"] })),
                ConfigEdit {
                    key_path: "model".to_string(),
                    value: json!("gpt-test"),
                    merge_strategy: MergeStrategy::Replace,
                },
                upsert("", json!({ "a_old": { "env": ["OTHER_PASSWORD"] } })),
            ],
            Some("OTHER_PASSWORD"),
        ),
    ] {
        let codex_home = TempDir::new()?;
        write_config(
            &codex_home,
            r#"[features.network_proxy]
enabled = true
credential_broker = true

[features.network_proxy.credentials.a_old]
env = ["VENDOR_PASSWORD"]
patterns = ["^old_[a-z]{8}$"]
url_prefixes = ["https://old.example"]
auth = ["token"]

[features.network_proxy.credentials.z_new]
env = ["OTHER_PASSWORD"]
patterns = ["^new_[a-z]{8}$"]
url_prefixes = ["https://new.example"]
auth = ["bearer"]
"#,
        )?;
        let mut app_server = TestAppServer::builder()
            .with_codex_home(codex_home.path())
            .without_auto_env()
            .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
            .await?;

        let mut expected = json!({
            "z_new": {
                "auth": ["bearer"],
                "env": ["VENDOR_PASSWORD"],
                "patterns": ["^new_[a-z]{8}$"],
                "url_prefixes": ["https://new.example"],
            }
        });
        if let Some(source) = remapped_source {
            expected["a_old"] = json!({
                "auth": ["token"],
                "env": [source],
                "patterns": ["^old_[a-z]{8}$"],
                "url_prefixes": ["https://old.example"],
            });
        }

        let write_id = if edits.len() == 1 {
            let edit = edits.pop().unwrap();
            app_server
                .send_config_value_write_request(ConfigValueWriteParams {
                    file_path: None,
                    key_path: edit.key_path,
                    value: edit.value,
                    merge_strategy: edit.merge_strategy,
                    expected_version: None,
                })
                .await?
        } else {
            app_server
                .send_config_batch_write_request(ConfigBatchWriteParams {
                    file_path: None,
                    edits,
                    expected_version: None,
                    reload_user_config: false,
                })
                .await?
        };
        let write: ConfigWriteResponse =
            timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(write_id)).await??;
        assert_eq!(write.status, WriteStatus::Ok);

        let read_id = app_server
            .send_config_read_request(ConfigReadParams {
                include_layers: false,
                exclude_origins: None,
                cwd: None,
            })
            .await?;
        let read: ConfigReadResponse =
            timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(read_id)).await??;
        assert_eq!(
            read.config.additional["features"]["network_proxy"]["credentials"],
            expected
        );
        assert_eq!(
            read.origins["features.network_proxy.credentials.z_new.env.0"].version,
            write.version
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_value_write_updates_desktop_settings() -> Result<()> {
    let temp_dir = TempDir::new()?;
    let codex_home = temp_dir.path().canonicalize()?;
    write_config(&temp_dir, "")?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(&codex_home)
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let write_id = mcp
        .send_config_value_write_request(ConfigValueWriteParams {
            file_path: None,
            key_path: "desktop.appearanceTheme".to_string(),
            value: json!("dark"),
            merge_strategy: MergeStrategy::Replace,
            expected_version: None,
        })
        .await?;
    let write: ConfigWriteResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(write_id)).await??;
    assert_eq!(write.status, WriteStatus::Ok);

    let read_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let read: ConfigReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(read_id)).await??;
    let desktop = read.config.desktop.expect("desktop settings present");
    assert_eq!(desktop.get("appearanceTheme"), Some(&json!("dark")));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_read_after_pipelined_write_sees_written_value() -> Result<()> {
    let temp_dir = TempDir::new()?;
    let codex_home = temp_dir.path().canonicalize()?;
    write_config(
        &temp_dir,
        r#"
model = "gpt-old"
"#,
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(&codex_home)
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let write_id = mcp
        .send_config_value_write_request(ConfigValueWriteParams {
            file_path: None,
            key_path: "model".to_string(),
            value: json!("gpt-new"),
            merge_strategy: MergeStrategy::Replace,
            expected_version: None,
        })
        .await?;
    let read_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;

    let write: ConfigWriteResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(write_id)).await??;
    assert_eq!(write.status, WriteStatus::Ok);

    let read: ConfigReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(read_id)).await??;
    assert_eq!(read.config.model.as_deref(), Some("gpt-new"));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_value_write_rejects_version_conflict() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_config(
        &codex_home,
        r#"
model = "gpt-old"
"#,
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let write_id = mcp
        .send_config_value_write_request(ConfigValueWriteParams {
            file_path: Some(codex_home.path().join("config.toml").display().to_string()),
            key_path: "model".to_string(),
            value: json!("gpt-new"),
            merge_strategy: MergeStrategy::Replace,
            expected_version: Some("sha256:stale".to_string()),
        })
        .await?;

    let err: JSONRPCError = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(write_id)),
    )
    .await??;
    let code = err
        .error
        .data
        .as_ref()
        .and_then(|d| d.get("config_write_error_code"))
        .and_then(|v| v.as_str());
    assert_eq!(code, Some("configVersionConflict"));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_batch_write_applies_multiple_edits() -> Result<()> {
    let tmp_dir = TempDir::new()?;
    let codex_home = tmp_dir.path().canonicalize()?;
    write_config(&tmp_dir, "")?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(&codex_home)
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let writable_root = test_tmp_path_buf();
    let batch_id = mcp
        .send_config_batch_write_request(ConfigBatchWriteParams {
            file_path: Some(codex_home.join("config.toml").display().to_string()),
            edits: vec![
                ConfigEdit {
                    key_path: "sandbox_mode".to_string(),
                    value: json!("workspace-write"),
                    merge_strategy: MergeStrategy::Replace,
                },
                ConfigEdit {
                    key_path: "sandbox_workspace_write".to_string(),
                    value: json!({
                        "writable_roots": [writable_root.clone()],
                        "network_access": false
                    }),
                    merge_strategy: MergeStrategy::Replace,
                },
            ],
            expected_version: None,
            reload_user_config: false,
        })
        .await?;
    let batch_write: ConfigWriteResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(batch_id)).await??;
    assert_eq!(batch_write.status, WriteStatus::Ok);
    let expected_file_path = AbsolutePathBuf::resolve_path_against_base("config.toml", codex_home);
    assert_eq!(batch_write.file_path, expected_file_path);

    let read_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let read: ConfigReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(read_id)).await??;
    assert_eq!(read.config.sandbox_mode, Some(SandboxMode::WorkspaceWrite));
    let sandbox = read
        .config
        .sandbox_workspace_write
        .as_ref()
        .expect("sandbox workspace write");
    assert_eq!(sandbox.writable_roots, vec![writable_root]);
    assert!(!sandbox.network_access);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_batch_write_round_trips_browser_and_computer_use_config() -> Result<()> {
    let tmp_dir = TempDir::new()?;
    let codex_home = tmp_dir.path().canonicalize()?;
    write_config(
        &tmp_dir,
        r#"
model = "gpt-existing"

[browser_use.origins."https://stale.example"]
access = "deny"

[computer_use.macos.bundle_ids]
"com.example.Stale" = "deny"

[computer_use.windows.aumids]
"Stale.App_123!App" = "allow"

[[computer_use.windows.exes]]
publisher_name = "CN=Stale"
product_name = "Stale App"
binary_name = "stale.exe"
access = "deny"
"#,
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(&codex_home)
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let batch_id = mcp
        .send_config_batch_write_request(ConfigBatchWriteParams {
            file_path: None,
            edits: vec![
                ConfigEdit {
                    key_path: "browser_use.allow_history_access".to_string(),
                    value: json!(true),
                    merge_strategy: MergeStrategy::Replace,
                },
                ConfigEdit {
                    key_path: "browser_use.default_origin_policy".to_string(),
                    value: json!({
                        "access": "allow",
                        "downloads": "deny",
                        "uploads": "allow",
                        "full_cdp_access": "deny",
                    }),
                    merge_strategy: MergeStrategy::Replace,
                },
                ConfigEdit {
                    key_path: "browser_use.origins.\"https://example.com\"".to_string(),
                    value: json!({
                        "access": "deny",
                        "downloads": "allow",
                        "uploads": "deny",
                        "full_cdp_access": "allow",
                    }),
                    merge_strategy: MergeStrategy::Replace,
                },
                ConfigEdit {
                    key_path: "browser_use.origins.\"https://stale.example\"".to_string(),
                    value: json!(null),
                    merge_strategy: MergeStrategy::Replace,
                },
                ConfigEdit {
                    key_path: "computer_use.default_app_access".to_string(),
                    value: json!("deny"),
                    merge_strategy: MergeStrategy::Replace,
                },
                ConfigEdit {
                    key_path: "computer_use.macos.bundle_ids.\"com.apple.Safari\"".to_string(),
                    value: json!("allow"),
                    merge_strategy: MergeStrategy::Replace,
                },
                ConfigEdit {
                    key_path: "computer_use.macos.bundle_ids.\"com.example.Stale\"".to_string(),
                    value: json!(null),
                    merge_strategy: MergeStrategy::Replace,
                },
                ConfigEdit {
                    key_path: "computer_use.windows.aumids.\"Microsoft.Paint_8wekyb3d8bbwe!App\""
                        .to_string(),
                    value: json!("deny"),
                    merge_strategy: MergeStrategy::Replace,
                },
                ConfigEdit {
                    key_path: "computer_use.windows.aumids.\"Stale.App_123!App\"".to_string(),
                    value: json!(null),
                    merge_strategy: MergeStrategy::Replace,
                },
                ConfigEdit {
                    key_path: "computer_use.windows.exes".to_string(),
                    value: json!([
                        {
                            "publisher_name": "CN=Google LLC",
                            "product_name": "Google Chrome",
                            "binary_name": "chrome.exe",
                            "access": "allow",
                        },
                        {
                            "publisher_name": "CN=Microsoft Corporation",
                            "product_name": "Microsoft Visual Studio Code",
                            "access": "deny",
                        },
                    ]),
                    merge_strategy: MergeStrategy::Replace,
                },
            ],
            expected_version: None,
            reload_user_config: false,
        })
        .await?;
    let batch_write: ConfigWriteResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(batch_id)).await??;
    assert_eq!(batch_write.status, WriteStatus::Ok);
    assert_eq!(
        batch_write.file_path,
        AbsolutePathBuf::resolve_path_against_base("config.toml", &codex_home)
    );
    assert_eq!(batch_write.overridden_metadata, None);

    let persisted: toml::Value =
        toml::from_str(&std::fs::read_to_string(codex_home.join("config.toml"))?)?;
    let expected_persisted: toml::Value = toml::from_str(
        r#"
model = "gpt-existing"

[browser_use]
allow_history_access = true

[browser_use.default_origin_policy]
access = "allow"
downloads = "deny"
uploads = "allow"
full_cdp_access = "deny"

[browser_use.origins."https://example.com"]
access = "deny"
downloads = "allow"
uploads = "deny"
full_cdp_access = "allow"

[computer_use]
default_app_access = "deny"

[computer_use.macos.bundle_ids]
"com.apple.Safari" = "allow"

[computer_use.windows.aumids]
"Microsoft.Paint_8wekyb3d8bbwe!App" = "deny"

[[computer_use.windows.exes]]
publisher_name = "CN=Google LLC"
product_name = "Google Chrome"
binary_name = "chrome.exe"
access = "allow"

[[computer_use.windows.exes]]
publisher_name = "CN=Microsoft Corporation"
product_name = "Microsoft Visual Studio Code"
access = "deny"
"#,
    )?;
    assert_eq!(persisted, expected_persisted);

    let read_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let read: ConfigReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(read_id)).await??;
    assert_eq!(
        read.config.browser_use,
        Some(BrowserUseConfig {
            allow_history_access: Some(true),
            default_origin_policy: Some(BrowserUseOriginPolicyConfig {
                access: Some(AllowDenyRequirement::Allow),
                downloads: Some(AllowDenyRequirement::Deny),
                uploads: Some(AllowDenyRequirement::Allow),
                full_cdp_access: Some(AllowDenyRequirement::Deny),
            }),
            origins: Some(BTreeMap::from([(
                "https://example.com".to_string(),
                BrowserUseOriginPolicyConfig {
                    access: Some(AllowDenyRequirement::Deny),
                    downloads: Some(AllowDenyRequirement::Allow),
                    uploads: Some(AllowDenyRequirement::Deny),
                    full_cdp_access: Some(AllowDenyRequirement::Allow),
                },
            )])),
        })
    );
    assert_eq!(
        read.config.computer_use,
        Some(ComputerUseConfig {
            default_app_access: Some(AllowDenyRequirement::Deny),
            macos: Some(ComputerUseMacosConfig {
                bundle_ids: Some(BTreeMap::from([(
                    "com.apple.Safari".to_string(),
                    AllowDenyRequirement::Allow,
                )])),
            }),
            windows: Some(ComputerUseWindowsConfig {
                aumids: Some(BTreeMap::from([(
                    "Microsoft.Paint_8wekyb3d8bbwe!App".to_string(),
                    AllowDenyRequirement::Deny,
                )])),
                exes: Some(vec![
                    ComputerUseWindowsExeConfig {
                        publisher_name: "CN=Google LLC".to_string(),
                        product_name: "Google Chrome".to_string(),
                        binary_name: Some("chrome.exe".to_string()),
                        access: AllowDenyRequirement::Allow,
                    },
                    ComputerUseWindowsExeConfig {
                        publisher_name: "CN=Microsoft Corporation".to_string(),
                        product_name: "Microsoft Visual Studio Code".to_string(),
                        binary_name: None,
                        access: AllowDenyRequirement::Deny,
                    },
                ]),
            }),
        })
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_batch_write_rejects_legacy_profile_tables() -> Result<()> {
    let tmp_dir = TempDir::new()?;
    let codex_home = tmp_dir.path().canonicalize()?;
    write_config(
        &tmp_dir,
        r#"
[profiles."team.prod"]
model = "gpt-5.3-spark"
"#,
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(&codex_home)
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let batch_id = mcp
        .send_config_batch_write_request(ConfigBatchWriteParams {
            file_path: Some(codex_home.join("config.toml").display().to_string()),
            edits: vec![
                ConfigEdit {
                    key_path: "profiles.\"team.prod\".model".to_string(),
                    value: json!("gpt-5.5"),
                    merge_strategy: MergeStrategy::Replace,
                },
                ConfigEdit {
                    key_path: "items.sample@catalog.enabled".to_string(),
                    value: json!(true),
                    merge_strategy: MergeStrategy::Replace,
                },
            ],
            expected_version: None,
            reload_user_config: false,
        })
        .await?;
    let err: JSONRPCError = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(batch_id)),
    )
    .await??;
    let code = err
        .error
        .data
        .as_ref()
        .and_then(|data| data.get("config_write_error_code"))
        .and_then(|value| value.as_str());
    assert_eq!(code, Some("configValidationError"));
    assert!(
        err.error.message.contains("`profiles`"),
        "unexpected error: {err:?}"
    );

    let config: toml::Value =
        toml::from_str(&std::fs::read_to_string(codex_home.join("config.toml"))?)?;
    assert_eq!(
        config["profiles"]["team.prod"]["model"].as_str(),
        Some("gpt-5.3-spark")
    );
    assert_eq!(config.get("items"), None);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_batch_write_updates_multiple_desktop_settings() -> Result<()> {
    let tmp_dir = TempDir::new()?;
    let codex_home = tmp_dir.path().canonicalize()?;
    write_config(&tmp_dir, "")?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(&codex_home)
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let batch_id = mcp
        .send_config_batch_write_request(ConfigBatchWriteParams {
            file_path: Some(codex_home.join("config.toml").display().to_string()),
            edits: vec![
                ConfigEdit {
                    key_path: "desktop.selected-avatar-id".to_string(),
                    value: json!("codex"),
                    merge_strategy: MergeStrategy::Replace,
                },
                ConfigEdit {
                    key_path: "desktop.workspace".to_string(),
                    value: json!({
                        "collapsed": true,
                        "width": 320,
                    }),
                    merge_strategy: MergeStrategy::Replace,
                },
            ],
            expected_version: None,
            reload_user_config: false,
        })
        .await?;
    let batch_write: ConfigWriteResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(batch_id)).await??;
    assert_eq!(batch_write.status, WriteStatus::Ok);

    let read_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd: None,
        })
        .await?;
    let read: ConfigReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(read_id)).await??;
    let desktop = read.config.desktop.expect("desktop settings present");
    assert_eq!(desktop.get("selected-avatar-id"), Some(&json!("codex")));
    assert_eq!(
        desktop.get("workspace"),
        Some(&json!({
            "collapsed": true,
            "width": 320,
        }))
    );

    Ok(())
}

fn assert_config_layers(
    layers: &[codex_app_server_protocol::ConfigLayer],
    user_file: AbsolutePathBuf,
    managed_file: Option<AbsolutePathBuf>,
) {
    let layers = if matches!(
        layers.first().map(|layer| &layer.name),
        Some(ConfigLayerSource::LegacyManagedConfigTomlFromMdm)
    ) {
        &layers[1..]
    } else {
        layers
    };
    let layers = if let Some(file) = managed_file {
        let (managed, remaining) = layers.split_first().expect("managed config layer");
        assert_eq!(
            managed.name,
            ConfigLayerSource::LegacyManagedConfigTomlFromFile { file }
        );
        remaining
    } else {
        layers
    };
    let [flags, user, system] = layers else {
        panic!("expected session flags, user, and system layers, got {layers:?}");
    };
    assert_eq!(flags.name, ConfigLayerSource::SessionFlags);
    assert_eq!(
        flags.config,
        json!({
            "features": {
                "tool_suggest": false,
                "recommended_plugins": false,
            },
        })
    );
    assert_eq!(
        user.name,
        ConfigLayerSource::User {
            file: user_file,
            profile: None
        }
    );
    assert!(matches!(system.name, ConfigLayerSource::System { .. }));
}

#[test_case::test_case(false, true; "stale local false")]
#[test_case::test_case(true, true; "matching required true")]
#[test_case::test_case(false, false; "matching required false")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_update_policy_model_write(local: bool, required: bool) -> Result<()> {
    let home = TempDir::new()?;
    write_config(&home, &format!("[features]\nin_app_updates = {local}\n"))?;
    std::fs::write(
        home.path().join("requirements.toml"),
        format!("[features]\nin_app_updates = {required}\n"),
    )?;
    let mut server = TestAppServer::builder()
        .with_codex_home(home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    // Matches getModelConfigWriteParams without a legacy profile selector.
    let id = server
        .send_config_batch_write_request(ConfigBatchWriteParams {
            edits: vec![
                ConfigEdit {
                    key_path: "model".to_string(),
                    value: json!("gpt-new"),
                    merge_strategy: MergeStrategy::Upsert,
                },
                ConfigEdit {
                    key_path: "model_reasoning_effort".to_string(),
                    value: json!("medium"),
                    merge_strategy: MergeStrategy::Upsert,
                },
            ],
            file_path: None,
            expected_version: None,
            reload_user_config: true,
        })
        .await?;
    let written: ConfigWriteResponse =
        timeout(DEFAULT_READ_TIMEOUT, server.read_response(id)).await??;
    assert_eq!(written.status, WriteStatus::Ok);

    let config_path = home.path().join("config.toml");
    let persisted_before_control = std::fs::read(&config_path)?;
    let persisted: toml::Value = toml::from_str(std::str::from_utf8(&persisted_before_control)?)?;
    assert_eq!(persisted["model"].as_str(), Some("gpt-new"));
    assert_eq!(persisted["model_reasoning_effort"].as_str(), Some("medium"));

    // Explicitly requesting the conflicting value must still fail, including
    // when that same value was already present in the stale fixture.
    let id = server
        .send_config_value_write_request(ConfigValueWriteParams {
            key_path: "features.in_app_updates".to_string(),
            value: json!(!required),
            merge_strategy: MergeStrategy::Replace,
            file_path: None,
            expected_version: None,
        })
        .await?;
    let denied: JSONRPCError = timeout(
        DEFAULT_READ_TIMEOUT,
        server.read_stream_until_error_message(RequestId::Integer(id)),
    )
    .await??;
    let code = denied
        .error
        .data
        .as_ref()
        .and_then(|data| data.get("config_write_error_code"))
        .and_then(|value| value.as_str());
    assert!(matches!(
        code,
        Some("configRequirementReadonly" | "configValidationError")
    ));
    assert_eq!(std::fs::read(&config_path)?, persisted_before_control);

    let id = server.send_config_requirements_read_request().await?;
    let policy: ConfigRequirementsReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, server.read_response(id)).await??;
    assert_eq!(
        policy
            .requirements
            .and_then(|requirements| requirements.feature_requirements)
            .and_then(|features| features.get("in_app_updates").copied()),
        Some(required),
    );
    Ok(())
}
