use std::time::Duration;

use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::create_mock_responses_server_repeating_assistant;
use codex_app_server_protocol::ConfigBatchWriteParams;
use codex_app_server_protocol::ConfigEdit;
use codex_app_server_protocol::ConfigReadParams;
use codex_app_server_protocol::ConfigReadResponse;
use codex_app_server_protocol::ConfigRequirementsReadResponse;
use codex_app_server_protocol::ConfigWriteResponse;
use codex_app_server_protocol::ExperimentalFeature;
use codex_app_server_protocol::ExperimentalFeatureEnablementSetParams;
use codex_app_server_protocol::ExperimentalFeatureEnablementSetResponse;
use codex_app_server_protocol::ExperimentalFeatureListParams;
use codex_app_server_protocol::ExperimentalFeatureListResponse;
use codex_app_server_protocol::ExperimentalFeatureStage;
use codex_app_server_protocol::JSONRPCError;
use codex_app_server_protocol::McpServerToolCallParams;
use codex_app_server_protocol::MergeStrategy;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::WriteStatus;
use codex_config::LoaderOverrides;
use codex_core::config::ConfigBuilder;
use codex_core::config::set_project_trust_level;
use codex_features::FEATURES;
use codex_features::Stage;
use codex_protocol::config_types::TrustLevel;
use pretty_assertions::assert_eq;
use rmcp::model::ProtocolVersion;
use serde::de::DeserializeOwned;
use serde_json::json;
use std::collections::BTreeMap;
use tempfile::TempDir;
use tokio::time::timeout;

use super::mcp_tool::PROTOCOL_ERROR_MESSAGE;
use super::mcp_tool::TEST_SERVER_NAME;
use super::mcp_tool::TEST_TOOL_NAME;
use super::mcp_tool::start_mcp_server;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

#[tokio::test]
async fn experimental_feature_list_returns_feature_metadata_with_stage() -> Result<()> {
    let codex_home = TempDir::new()?;
    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .cli_overrides(vec![
            ("features.tool_suggest".to_string(), false.into()),
            ("features.recommended_plugins".to_string(), false.into()),
        ])
        .loader_overrides(LoaderOverrides::with_managed_config_path_for_tests(
            codex_home.path().join("managed_config.toml"),
        ))
        .build()
        .await?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_experimental_feature_list_request(ExperimentalFeatureListParams::default())
        .await?;

    let actual = read_response::<ExperimentalFeatureListResponse>(&mut mcp, request_id).await?;
    let expected_data = FEATURES
        .iter()
        .filter(|spec| spec.audience == codex_features::Audience::General)
        .map(|spec| {
            let (stage, display_name, description, announcement) = match spec.stage {
                Stage::Experimental {
                    name,
                    menu_description,
                    announcement,
                } => (
                    ExperimentalFeatureStage::Beta,
                    Some(name.to_string()),
                    Some(menu_description.to_string()),
                    Some(announcement.to_string()),
                ),
                Stage::UnderDevelopment => {
                    (ExperimentalFeatureStage::UnderDevelopment, None, None, None)
                }
                Stage::Stable => (ExperimentalFeatureStage::Stable, None, None, None),
                Stage::Deprecated => (ExperimentalFeatureStage::Deprecated, None, None, None),
                Stage::Removed => (ExperimentalFeatureStage::Removed, None, None, None),
            };

            ExperimentalFeature {
                name: spec.key.to_string(),
                stage,
                display_name,
                description,
                announcement,
                enabled: config.features.enabled(spec.id),
                default_enabled: spec.default_enabled,
            }
        })
        .collect::<Vec<_>>();
    let expected = ExperimentalFeatureListResponse {
        data: expected_data,
        states: Vec::new(),
        next_cursor: None,
    };

    assert_eq!(actual, expected);

    let request_id = mcp
        .send_experimental_feature_list_request(ExperimentalFeatureListParams {
            cursor: None,
            limit: None,
            thread_id: None,
            names: None,
            compact: Some(true),
        })
        .await?;
    let compact: serde_json::Value = read_response(&mut mcp, request_id).await?;
    let states = expected
        .data
        .iter()
        .map(|flag| {
            if flag.stage == ExperimentalFeatureStage::Beta {
                json!(flag)
            } else {
                json!([flag.name, flag.stage, flag.enabled, flag.default_enabled])
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(
        compact,
        json!({"data": [], "states": states, "nextCursor": null})
    );
    Ok(())
}

#[tokio::test]
async fn experimental_feature_list_reports_managed_in_app_voice() -> Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join("requirements.toml"),
        "[features]\nin_app_voice = false\n",
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;

    let request_id = mcp.send_config_requirements_read_request().await?;
    let requirements =
        read_response::<ConfigRequirementsReadResponse>(&mut mcp, request_id).await?;
    let request_id = mcp
        .send_experimental_feature_list_request(ExperimentalFeatureListParams {
            cursor: None,
            limit: Some(1),
            thread_id: None,
            names: Some(["in_app_voice".to_string(), "unknown".to_string()].into()),
            compact: None,
        })
        .await?;
    let features = read_response::<ExperimentalFeatureListResponse>(&mut mcp, request_id).await?;

    assert_eq!(
        (
            requirements
                .requirements
                .and_then(|requirements| requirements.feature_requirements),
            features.data,
            features.next_cursor,
        ),
        (
            Some(BTreeMap::from([("in_app_voice".to_string(), false)])),
            vec![ExperimentalFeature {
                name: "in_app_voice".to_string(),
                stage: ExperimentalFeatureStage::Stable,
                display_name: None,
                description: None,
                announcement: None,
                enabled: false,
                default_enabled: true,
            }],
            None,
        ),
    );
    Ok(())
}

#[tokio::test]
async fn experimental_feature_list_resolves_thread_project_config() -> Result<()> {
    let server = create_mock_responses_server_repeating_assistant("Done").await;
    let codex_home = TempDir::new()?;
    let workspace = TempDir::new()?;
    let codex_home_key = codex_home.path().to_string_lossy().replace('\\', "\\\\");
    let workspace_key = workspace.path().to_string_lossy().replace('\\', "\\\\");
    MockResponsesConfig::new(&server.uri())
        .with_extra_config(&format!(
            "[projects.\"{codex_home_key}\"]\ntrust_level = \"trusted\"\n\
             [projects.\"{workspace_key}\"]\ntrust_level = \"trusted\""
        ))
        .write(codex_home.path())?;
    #[cfg(unix)]
    let config_toml = std::fs::read(codex_home.path().join("config.toml"))?;
    let project_config_dir = workspace.path().join(".codex");
    std::fs::create_dir_all(&project_config_dir)?;
    std::fs::write(
        project_config_dir.join("config.toml"),
        r#"[features]
memories = true
"#,
    )?;
    let launch_project_config_dir = codex_home.path().join(".codex");
    std::fs::create_dir(&launch_project_config_dir)?;
    std::fs::copy(
        project_config_dir.join("config.toml"),
        launch_project_config_dir.join("config.toml"),
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_managed_config()
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;

    #[cfg(unix)]
    {
        let deleted_launch_dir = workspace.path().join("deleted-launch");
        std::fs::rename(codex_home.path(), &deleted_launch_dir)?;
        std::fs::create_dir(codex_home.path())?;
        std::fs::write(codex_home.path().join("config.toml"), config_toml)?;
        std::fs::create_dir(&launch_project_config_dir)?;
        std::fs::copy(
            project_config_dir.join("config.toml"),
            launch_project_config_dir.join("config.toml"),
        )?;
        std::fs::remove_dir_all(deleted_launch_dir)?;
    }
    let request_id = mcp
        .send_experimental_feature_list_request(ExperimentalFeatureListParams::default())
        .await?;
    let global = read_response::<ExperimentalFeatureListResponse>(&mut mcp, request_id).await?;
    let global_memories = global
        .data
        .iter()
        .find(|feature| feature.name == "memories")
        .expect("memories feature should be present");
    assert!(!global_memories.enabled);

    let thread_start_id = mcp
        .send_thread_start_request_with_auto_env(ThreadStartParams {
            cwd: Some(workspace.path().display().to_string()),
            ..Default::default()
        })
        .await?;
    let ThreadStartResponse { thread, .. } =
        read_response::<ThreadStartResponse>(&mut mcp, thread_start_id).await?;

    let request_id = mcp
        .send_experimental_feature_list_request(ExperimentalFeatureListParams {
            cursor: None,
            limit: None,
            thread_id: Some(thread.id),
            names: None,
            compact: None,
        })
        .await?;

    let actual = read_response::<ExperimentalFeatureListResponse>(&mut mcp, request_id).await?;
    let memories = actual
        .data
        .iter()
        .find(|feature| feature.name == "memories")
        .expect("memories feature should be present");
    assert!(memories.enabled);

    Ok(())
}

#[tokio::test]
async fn experimental_feature_list_rejects_unknown_thread_id() -> Result<()> {
    let codex_home = TempDir::new()?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_experimental_feature_list_request(ExperimentalFeatureListParams {
            cursor: None,
            limit: None,
            thread_id: Some("00000000-0000-4000-8000-000000000001".to_string()),
            names: None,
            compact: None,
        })
        .await?;
    let JSONRPCError { error, .. } = timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(request_id)),
    )
    .await??;

    assert_eq!(error.code, -32600);
    assert!(
        error
            .message
            .contains("thread not found: 00000000-0000-4000-8000-000000000001"),
        "{}",
        error.message
    );

    Ok(())
}

#[tokio::test]
async fn experimental_feature_enablement_set_applies_to_global_and_thread_config_reads()
-> Result<()> {
    let codex_home = TempDir::new()?;
    let project_cwd = codex_home.path().join("project");
    std::fs::create_dir_all(&project_cwd)?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;

    let enablement = BTreeMap::from([
        ("auth_elicitation".to_string(), true),
        ("mcp_lazy_stdio_startup".to_string(), true),
        ("daybreak_program_propagation".to_string(), true),
    ]);
    let actual = set_experimental_feature_enablement(&mut mcp, enablement.clone()).await?;
    assert_eq!(actual.enablement, enablement);

    for cwd in [None, Some(project_cwd.display().to_string())] {
        let ConfigReadResponse { config, .. } = read_config(&mut mcp, cwd).await?;
        for key in enablement.keys() {
            assert_eq!(
                config
                    .additional
                    .get("features")
                    .and_then(|features| features.get(key)),
                Some(&json!(true))
            );
        }
    }

    Ok(())
}

#[tokio::test]
async fn experimental_feature_enablement_set_does_not_override_user_config() -> Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join("config.toml"),
        "[features]\nmemories = false\n",
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;

    let actual = set_experimental_feature_enablement(
        &mut mcp,
        BTreeMap::from([("memories".to_string(), true)]),
    )
    .await?;
    assert_eq!(
        actual,
        ExperimentalFeatureEnablementSetResponse {
            enablement: BTreeMap::from([("memories".to_string(), true)]),
        }
    );

    let ConfigReadResponse { config, .. } = read_config(&mut mcp, /*cwd*/ None).await?;

    assert_eq!(
        config
            .additional
            .get("features")
            .and_then(|features| features.get("memories")),
        Some(&json!(false))
    );

    Ok(())
}

#[tokio::test]
async fn experimental_feature_enablement_set_only_updates_named_features() -> Result<()> {
    let codex_home = TempDir::new()?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;

    set_experimental_feature_enablement(
        &mut mcp,
        BTreeMap::from([("mentions_v2".to_string(), true)]),
    )
    .await?;
    let actual = set_experimental_feature_enablement(
        &mut mcp,
        BTreeMap::from([
            ("auth_elicitation".to_string(), true),
            ("memories".to_string(), true),
            ("remote_plugin".to_string(), true),
            ("tool_suggest".to_string(), false),
        ]),
    )
    .await?;

    assert_eq!(
        actual,
        ExperimentalFeatureEnablementSetResponse {
            enablement: BTreeMap::from([
                ("auth_elicitation".to_string(), true),
                ("memories".to_string(), true),
                ("remote_plugin".to_string(), true),
                ("tool_suggest".to_string(), false),
            ]),
        }
    );

    let ConfigReadResponse { config, .. } = read_config(&mut mcp, /*cwd*/ None).await?;

    assert_eq!(
        config
            .additional
            .get("features")
            .and_then(|features| features.get("mentions_v2")),
        Some(&json!(true))
    );
    assert_eq!(
        config
            .additional
            .get("features")
            .and_then(|features| features.get("auth_elicitation")),
        Some(&json!(true))
    );
    assert_eq!(
        config
            .additional
            .get("features")
            .and_then(|features| features.get("memories")),
        Some(&json!(true))
    );
    assert_eq!(
        config
            .additional
            .get("features")
            .and_then(|features| features.get("remote_plugin")),
        Some(&json!(true))
    );
    assert_eq!(
        config
            .additional
            .get("features")
            .and_then(|features| features.get("tool_suggest")),
        Some(&json!(false))
    );

    Ok(())
}

#[tokio::test]
async fn experimental_feature_enablement_set_allows_remote_control() -> Result<()> {
    let codex_home = TempDir::new()?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;
    let remote_control_enabled = false;
    let enablement = BTreeMap::from([("remote_control".to_string(), remote_control_enabled)]);

    let actual = set_experimental_feature_enablement(&mut mcp, enablement.clone()).await?;

    assert_eq!(
        actual,
        ExperimentalFeatureEnablementSetResponse { enablement }
    );

    Ok(())
}

#[tokio::test]
async fn experimental_feature_enablement_set_rejected_write_can_be_retried() -> Result<()> {
    let home = TempDir::new()?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .without_auto_env()
        .build_initialized()
        .await?;
    let mentions = |enabled| BTreeMap::from([("mentions_v2".to_string(), enabled)]);
    set_experimental_feature_enablement(&mut app, mentions(false)).await?;
    let path = home.path().join("config.toml");
    std::fs::write(&path, "[")?;
    let id = app
        .send_experimental_feature_enablement_set_request(ExperimentalFeatureEnablementSetParams {
            enablement: mentions(true),
        })
        .await?;
    let error = timeout(
        DEFAULT_TIMEOUT,
        app.read_stream_until_error_message(RequestId::Integer(id)),
    )
    .await??;
    assert_eq!(error.error.code, -32603);

    std::fs::write(&path, "")?;
    let config = read_config(&mut app, /*cwd*/ None).await?.config;
    assert_eq!(config.additional["features"]["mentions_v2"], json!(false));
    set_experimental_feature_enablement(&mut app, mentions(true)).await?;
    let config = read_config(&mut app, /*cwd*/ None).await?.config;
    assert_eq!(config.additional["features"]["mentions_v2"], json!(true));
    Ok(())
}

#[test_case::test_case(false; "feature retry")]
#[test_case::test_case(true; "intervening batch reload")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn experimental_feature_enablement_set_retries_only_failed_threads(
    repair_via_batch: bool,
) -> Result<()> {
    let home = TempDir::new()?;
    let affected = TempDir::new()?;
    let healthy = TempDir::new()?;
    let server = create_mock_responses_server_repeating_assistant("ok").await;
    let (url, handle) = start_mcp_server(/*sensitive_action*/ None).await?;
    MockResponsesConfig::new(&server.uri())
        .with_extra_config(&format!(
            "[mcp_servers.{TEST_SERVER_NAME}]\nurl = '{url}/mcp'"
        ))
        .write(home.path())?;
    for project in [&affected, &healthy] {
        std::fs::create_dir(project.path().join(".git"))?;
        std::fs::create_dir(project.path().join(".codex"))?;
        set_project_trust_level(home.path(), project.path(), TrustLevel::Trusted)?;
    }
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    let protocol = |enabled| BTreeMap::from([("mcp_2026_07_28".to_string(), enabled)]);
    set_experimental_feature_enablement(&mut app, protocol(false)).await?;
    let start = |project: &TempDir| ThreadStartParams {
        cwd: Some(project.path().display().to_string()),
        ..Default::default()
    };
    let affected_id = app.start_thread(start(&affected)).await?.thread.id;
    let healthy_id = app.start_thread(start(&healthy)).await?.thread.id;
    let affected_path = affected.path().join(".codex/config.toml");
    std::fs::write(&affected_path, "[")?;
    let legacy = ProtocolVersion::V_2025_06_18;
    let modern = ProtocolVersion::V_2026_07_28;
    let partial = set_experimental_feature_enablement(&mut app, protocol(true)).await?;
    assert_eq!(partial.enablement, protocol(true));
    assert_eq!(thread_protocol(&mut app, &affected_id).await?, legacy);
    assert_eq!(thread_protocol(&mut app, &healthy_id).await?, modern);

    let disable = "[features]\nmcp_2026_07_28 = false\n";
    std::fs::write(&affected_path, "")?;
    if repair_via_batch {
        let id = app
            .send_config_batch_write_request(ConfigBatchWriteParams {
                edits: vec![ConfigEdit {
                    key_path: "features.mentions_v2".to_string(),
                    value: json!(false),
                    merge_strategy: MergeStrategy::Upsert,
                }],
                file_path: None,
                expected_version: None,
                reload_user_config: true,
            })
            .await?;
        let written: ConfigWriteResponse = read_response(&mut app, id).await?;
        assert_eq!(written.status, WriteStatus::Ok);
    } else {
        // A redundant reload would pick up the explicit opt-out in the healthy project.
        std::fs::write(healthy.path().join(".codex/config.toml"), disable)?;
        set_experimental_feature_enablement(&mut app, protocol(true)).await?;
    }
    assert_eq!(thread_protocol(&mut app, &affected_id).await?, modern);
    assert_eq!(thread_protocol(&mut app, &healthy_id).await?, modern);

    // Once repaired, the thread should also skip the next duplicate.
    std::fs::write(&affected_path, disable)?;
    let duplicate = set_experimental_feature_enablement(&mut app, protocol(true)).await?;
    assert_eq!(duplicate.enablement, protocol(true));
    assert_eq!(thread_protocol(&mut app, &affected_id).await?, modern);
    handle.abort();
    Ok(())
}

// Feature listing re-reads files. Probe the negotiated protocol of the live thread instead.
async fn thread_protocol(app: &mut TestAppServer, thread_id: &str) -> Result<ProtocolVersion> {
    let id = app
        .send_mcp_server_tool_call_request(McpServerToolCallParams {
            thread_id: thread_id.to_string(),
            environment_id: None,
            server: TEST_SERVER_NAME.to_string(),
            tool: TEST_TOOL_NAME.to_string(),
            arguments: Some(json!({"message": PROTOCOL_ERROR_MESSAGE})),
            meta: None,
        })
        .await?;
    let error = timeout(
        DEFAULT_TIMEOUT,
        app.read_stream_until_error_message(RequestId::Integer(id)),
    )
    .await??;
    let data = error
        .error
        .data
        .expect("the fixture reports the negotiated protocol");
    Ok(serde_json::from_value(data["protocolVersion"].clone())?)
}

#[tokio::test]
async fn experimental_feature_enablement_set_empty_map_is_no_op() -> Result<()> {
    let codex_home = TempDir::new()?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;

    set_experimental_feature_enablement(
        &mut mcp,
        BTreeMap::from([("mentions_v2".to_string(), true)]),
    )
    .await?;
    let actual = set_experimental_feature_enablement(&mut mcp, BTreeMap::new()).await?;

    assert_eq!(
        actual,
        ExperimentalFeatureEnablementSetResponse {
            enablement: BTreeMap::new(),
        }
    );

    let ConfigReadResponse { config, .. } = read_config(&mut mcp, /*cwd*/ None).await?;

    assert_eq!(
        config
            .additional
            .get("features")
            .and_then(|features| features.get("mentions_v2")),
        Some(&json!(true))
    );

    Ok(())
}

#[tokio::test]
async fn experimental_feature_enablement_set_ignores_invalid_features() -> Result<()> {
    let codex_home = TempDir::new()?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;

    let actual = set_experimental_feature_enablement(
        &mut mcp,
        BTreeMap::from([
            ("apps".to_string(), false),
            ("auth_elicitation".to_string(), true),
            ("connectors".to_string(), false),
            ("personality".to_string(), false),
            ("plugins".to_string(), false),
            ("tool_call_mcp_elicitation".to_string(), false),
            ("unknown_feature".to_string(), true),
        ]),
    )
    .await?;

    assert_eq!(
        actual,
        ExperimentalFeatureEnablementSetResponse {
            enablement: BTreeMap::from([("auth_elicitation".to_string(), true)]),
        }
    );

    Ok(())
}

async fn set_experimental_feature_enablement(
    mcp: &mut TestAppServer,
    enablement: BTreeMap<String, bool>,
) -> Result<ExperimentalFeatureEnablementSetResponse> {
    let request_id = mcp
        .send_experimental_feature_enablement_set_request(ExperimentalFeatureEnablementSetParams {
            enablement,
        })
        .await?;
    read_response(mcp, request_id).await
}

async fn read_config(mcp: &mut TestAppServer, cwd: Option<String>) -> Result<ConfigReadResponse> {
    let request_id = mcp
        .send_config_read_request(ConfigReadParams {
            include_layers: false,
            exclude_origins: None,
            cwd,
        })
        .await?;
    read_response(mcp, request_id).await
}

async fn read_response<T: DeserializeOwned>(mcp: &mut TestAppServer, request_id: i64) -> Result<T> {
    timeout(DEFAULT_TIMEOUT, mcp.read_response(request_id)).await?
}
