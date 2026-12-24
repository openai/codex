use std::time::Duration;

use super::https_mock::https_mock_server;
use anyhow::Error;
use anyhow::Result;
use app_test_support::ChatGptAuthFixture;
use app_test_support::TestAppServer;
use app_test_support::TestAppServerBuilder;
use app_test_support::create_final_assistant_message_sse_response;
use app_test_support::write_chatgpt_auth;
use app_test_support::write_models_cache;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ExperimentalFeatureEnablementSetParams;
use codex_app_server_protocol::ExperimentalFeatureEnablementSetResponse;
use codex_app_server_protocol::JSONRPCError;
use codex_app_server_protocol::Model;
use codex_app_server_protocol::ModelListChangedNotification;
use codex_app_server_protocol::ModelListParams;
use codex_app_server_protocol::ModelListResponse;
use codex_app_server_protocol::ModelServiceTier;
use codex_app_server_protocol::ModelUpgradeInfo;
use codex_app_server_protocol::ReasoningEffortOption;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserInput;
use codex_config::types::AuthCredentialsStoreMode;
use codex_login::AuthKeyringBackendKind;
use codex_login::login_with_api_key;
use codex_models_manager::cache::ModelsCacheEntry;
use codex_models_manager::model_info::model_info_from_slug;
use codex_protocol::openai_models::MODEL_SPECIALTY_CYBER;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::openai_models::ModelVisibility;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;
use wiremock::matchers::query_param;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const INVALID_REQUEST_ERROR_CODE: i64 = -32600;

#[test_case(None, None, true; "default on")]
#[test_case(None, Some(false), true; "app rollback")]
#[test_case(None, Some(true), true; "app rollout")]
#[test_case(Some(false), Some(true), true; "user opt out")]
#[test_case(Some(true), Some(false), true; "user opt in")]
#[test_case(Some(true), Some(false), false; "base URL without catalog opt in")]
#[tokio::test]
async fn api_key_model_discovery_startup_enablement_respects_user_config(
    user_enablement: Option<bool>,
    app_enablement: Option<bool>,
    catalog_opt_in: bool,
) -> Result<()> {
    let server = MockServer::start().await;
    let mut remote_model = codex_models_manager::bundled_models_response()?
        .models
        .remove(0);
    remote_model.slug = "rollout-model".into();
    remote_model.visibility = codex_protocol::openai_models::ModelVisibility::List;
    remote_model.supported_in_api = true;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(/*s*/ 200).set_body_json(ModelsResponse {
                models: vec![remote_model.clone()],
            }),
        )
        .mount(&server)
        .await;
    let codex_home = TempDir::new()?;
    let server_uri = server.uri();
    let feature_config = user_enablement
        .map(|enabled| format!("[features]\napi_key_model_discovery = {enabled}\n"))
        .unwrap_or_default();
    let catalog_config = if catalog_opt_in {
        format!("model_catalog_url = \"{server_uri}/v1/models\"\n")
    } else {
        String::new()
    };
    std::fs::write(
        codex_home.path().join("config.toml"),
        format!(
            r#"
model_provider = "catalog-test"
{feature_config}
[model_providers.catalog-test]
name = "OpenAI"
base_url = "{server_uri}/v1"
requires_openai_auth = true
{catalog_config}
"#
        ),
    )?;
    login_with_api_key(
        codex_home.path(),
        "test-key",
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None), ("CODEX_API_KEY", None)])
        .build_initialized()
        .await?;
    // Exercise runtime toggles after login has replaced the startup catalog manager.
    if let Some(enabled) = app_enablement {
        let _: ExperimentalFeatureEnablementSetResponse = mcp
            .request(
                |request_id| ClientRequest::ExperimentalFeatureEnablementSet {
                    request_id,
                    params: ExperimentalFeatureEnablementSetParams {
                        enablement: [("api_key_model_discovery".to_string(), !enabled)].into(),
                    },
                },
            )
            .await?;
    }
    let config_path = codex_home.path().join("config.toml");
    let config = std::fs::read_to_string(&config_path)?
        .replace("name = \"OpenAI\"", "name = \"After login\"");
    std::fs::write(config_path, config)?;
    let login = mcp.send_login_account_api_key_request("test-key").await?;
    let _: codex_app_server_protocol::LoginAccountResponse = mcp.read_response(login).await?;
    let list = |request_id| ClientRequest::ModelList {
        request_id,
        params: ModelListParams {
            limit: Some(100),
            include_hidden: Some(true),
            ..Default::default()
        },
    };
    let before: ModelListResponse = mcp.request(list).await?;
    let mut bundled = codex_models_manager::bundled_models_response()?.models;
    bundled.sort_by_key(|model| model.priority);
    let mut bundled = ModelPreset::filter_by_auth(
        bundled.into_iter().map(Into::into).collect(),
        /*chatgpt_mode*/ false,
    );
    ModelPreset::mark_default_by_picker_visibility(&mut bundled);
    let mut remote = vec![ModelPreset::from(remote_model)];
    ModelPreset::mark_default_by_picker_visibility(&mut remote);
    let _: ExperimentalFeatureEnablementSetResponse = mcp
        .request(
            |request_id| ClientRequest::ExperimentalFeatureEnablementSet {
                request_id,
                params: ExperimentalFeatureEnablementSetParams {
                    enablement: app_enablement
                        .into_iter()
                        .map(|enabled| ("api_key_model_discovery".to_string(), enabled))
                        .collect(),
                },
            },
        )
        .await?;
    let response: ModelListResponse = mcp.request(list).await?;
    // The app can toggle discovery only when the user hasn't pinned the setting.
    if user_enablement.is_none() && app_enablement.is_some() && catalog_opt_in {
        assert_ne!(before, response);
        assert_eq!(read_changed_provider(&mut mcp).await?, "catalog-test");
    }
    let enabled = user_enablement.or(app_enablement).unwrap_or(true) && catalog_opt_in;
    let expected: &[ModelPreset] = if enabled {
        &remote
    } else if catalog_opt_in {
        // The rollout gate suppresses discovery, but an explicit catalog still
        // prevents bundled models from being advertised for this provider.
        &[]
    } else {
        &bundled
    };
    assert_eq!(
        response,
        ModelListResponse {
            data: expected.iter().map(model_from_preset).collect(),
            next_cursor: None,
        }
    );
    // Only startup opt-outs prevent fetches before the app sends its enablement.
    if user_enablement == Some(false) || !catalog_opt_in {
        assert!(
            server
                .received_requests()
                .await
                .expect("request recording is enabled")
                .iter()
                .all(|request| request.url.path() != "/v1/models")
        );
    }
    Ok(())
}

fn model_from_preset(preset: &ModelPreset) -> Model {
    Model {
        id: preset.id.clone(),
        model: preset.model.clone(),
        upgrade: preset.upgrade.as_ref().map(|upgrade| upgrade.id.clone()),
        upgrade_info: preset.upgrade.as_ref().map(|upgrade| ModelUpgradeInfo {
            model: upgrade.id.clone(),
            upgrade_copy: upgrade.upgrade_copy.clone(),
            model_link: upgrade.model_link.clone(),
            migration_markdown: upgrade.migration_markdown.clone(),
            retirement_at: upgrade
                .retirement_at
                .as_ref()
                .map(chrono::DateTime::timestamp),
        }),
        availability_nux: preset.availability_nux.clone().map(Into::into),
        display_name: preset.display_name.clone(),
        description: preset.description.clone(),
        model_specialty: preset.model_specialty.clone(),
        hidden: !preset.show_in_picker,
        supported_reasoning_efforts: preset
            .supported_reasoning_efforts
            .iter()
            .map(|preset| ReasoningEffortOption {
                reasoning_effort: preset.effort.clone(),
                description: preset.description.clone(),
            })
            .collect(),
        default_reasoning_effort: preset.default_reasoning_effort.clone(),
        input_modalities: preset.input_modalities.clone(),
        supports_personality: false,
        multi_agent_version: preset.multi_agent_version.map(Into::into),
        additional_speed_tiers: preset.additional_speed_tiers.clone(),
        service_tiers: preset
            .service_tiers
            .iter()
            .map(|service_tier| ModelServiceTier {
                id: service_tier.id.clone(),
                name: service_tier.name.clone(),
                description: service_tier.description.clone(),
            })
            .collect(),
        default_service_tier: preset.default_service_tier.clone(),
        available_access_programs: preset.available_access_programs.clone().map(Into::into),
        is_default: preset.is_default,
    }
}

fn expected_visible_models() -> Vec<Model> {
    // Filter by supported_in_api to support testing with both ChatGPT and non-ChatGPT auth modes.
    let mut presets = ModelPreset::filter_by_auth(
        codex_core::test_support::all_model_presets().clone(),
        /*chatgpt_mode*/ false,
    );

    // Mirror `ModelsManager::build_available_models()` default selection after auth filtering.
    ModelPreset::mark_default_by_picker_visibility(&mut presets);

    presets
        .iter()
        .filter(|preset| preset.show_in_picker)
        .map(model_from_preset)
        .collect()
}

#[tokio::test]
async fn model_list_discovers_https_gateway_preserves_picker_without_catalog() -> Result<()> {
    let bundled: Vec<_> = expected_visible_models()
        .into_iter()
        .map(|model| model.id)
        .collect();
    for response in [
        ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "data": [
                {"id": "gateway-coder", "object": "model", "created": 1, "owned_by": "gateway"},
                {"id": "gateway-image-only", "object": "model", "created": 1, "owned_by": "gateway"}
            ]
        })),
        ResponseTemplate::new(403),
    ] {
        assert_eq!(https_gateway_picker_ids(response).await?, bundled);
    }
    Ok(())
}

#[tokio::test]
async fn model_list_discovers_https_gateway_uses_codex_catalog() -> Result<()> {
    let model = ModelInfo {
        visibility: codex_protocol::openai_models::ModelVisibility::List,
        ..codex_models_manager::model_info::model_info_from_slug("gateway-coder")
    };
    let picker =
        https_gateway_picker_ids(ResponseTemplate::new(200).set_body_json(ModelsResponse {
            models: vec![model],
        }))
        .await?;
    assert_eq!(picker, ["gateway-coder"]);
    Ok(())
}

pub(super) async fn read_changed_provider(app: &mut TestAppServer) -> Result<String> {
    let update: ModelListChangedNotification =
        timeout(DEFAULT_TIMEOUT, app.read_notification("model/list/changed")).await??;
    Ok(update.model_provider)
}

fn gateway_models(response: ResponseTemplate) -> Mock {
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(query_param(
            "client_version",
            codex_models_manager::client_version_to_whole(),
        ))
        .and(header("authorization", "Bearer gateway-test-key"))
        .respond_with(response)
}

struct GatewayPicker {
    app: TestAppServer,
    gateway: MockServer,
    _tls: AbortOnDropHandle<()>,
    home: TempDir,
}

async fn start_gateway_picker(
    builder: TestAppServerBuilder,
    initial_catalog: Mock,
) -> Result<GatewayPicker> {
    let home = TempDir::new()?;
    let gateway = MockServer::start().await;
    initial_catalog.mount(&gateway).await;
    let (origin, ca, tls) = https_mock_server(home.path(), &gateway).await?;
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"model_provider = "gateway"
[model_providers.gateway]
name = "Test Gateway"
base_url = "{origin}/v1"
env_key = "GATEWAY_TEST_KEY"
"#
        ),
    )?;
    let app = builder
        .with_codex_home(home.path())
        .with_env_overrides(&[
            ("CODEX_CA_CERTIFICATE", ca.to_str()),
            ("GATEWAY_TEST_KEY", Some("gateway-test-key")),
            ("NO_PROXY", Some("127.0.0.1")),
        ])
        .build_initialized()
        .await?;
    Ok(GatewayPicker {
        app,
        gateway,
        _tls: tls,
        home,
    })
}

async fn https_gateway_picker_ids(response: ResponseTemplate) -> Result<Vec<String>> {
    let mut picker = start_gateway_picker(
        TestAppServer::builder().without_auto_env(),
        gateway_models(response).expect(1..),
    )
    .await?;
    let models = picker.read_list().await?;
    Ok(models.into_iter().map(|model| model.id).collect())
}

fn gateway_model() -> ModelInfo {
    ModelInfo {
        visibility: ModelVisibility::List,
        default_reasoning_level: Some(ReasoningEffort::Medium),
        supported_reasoning_levels: [
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ]
        .into_iter()
        .map(|effort| ReasoningEffortPreset {
            description: effort.to_string(),
            effort,
        })
        .collect(),
        service_tiers: vec![codex_protocol::openai_models::ModelServiceTier {
            id: "priority".into(),
            name: "Fast".into(),
            description: "Fast".into(),
        }],
        ..model_info_from_slug("gateway-coder")
    }
}

fn gateway_catalog(etag: &'static str, model: ModelInfo) -> Mock {
    gateway_models(
        ResponseTemplate::new(/*s*/ 200)
            .insert_header("etag", etag)
            .set_body_json(ModelsResponse {
                models: vec![model],
            }),
    )
    .expect(1)
}

fn gateway_picker_row(model: ModelInfo) -> Model {
    model_from_preset(&ModelPreset {
        is_default: true,
        ..model.into()
    })
}

impl GatewayPicker {
    async fn open() -> Result<Self> {
        let initial = gateway_catalog("initial", gateway_model());
        let mut picker = start_gateway_picker(TestAppServer::builder(), initial).await?;
        // Startup creates the file before it finishes writing. Opening the
        // picker too early can turn a partial read into a second fetch.
        timeout(DEFAULT_TIMEOUT, async {
            while picker.read_shared_cache().is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert_eq!(
            picker.read_list().await?,
            [gateway_picker_row(gateway_model())]
        );
        Ok(picker)
    }

    fn read_shared_cache(&self) -> Result<ModelsCacheEntry> {
        let bytes = std::fs::read(self.home.path().join("models_cache.json"))?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn update_shared_cache(&self, model: ModelInfo) -> Result<()> {
        let mut entry = self.read_shared_cache()?;
        entry.fetched_at = std::time::SystemTime::now().into();
        entry.models = vec![model];
        std::fs::write(
            self.home.path().join("models_cache.json"),
            serde_json::to_vec(&entry)?,
        )?;
        Ok(())
    }

    async fn read_list(&mut self) -> Result<Vec<Model>> {
        let response: ModelListResponse = self
            .app
            .request(|request_id| ClientRequest::ModelList {
                request_id,
                params: ModelListParams::default(),
            })
            .await?;
        Ok(response.data)
    }

    async fn start_thread(&mut self) -> Result<String> {
        let thread = self
            .app
            .start_thread(ThreadStartParams {
                model: Some("gateway-coder".into()),
                ..Default::default()
            })
            .await?;
        Ok(thread.thread.id)
    }

    async fn after_reply_with_new_etag(next_catalog: Mock) -> Result<Self> {
        let mut picker = Self::open().await?;
        let thread_id = picker.start_thread().await?;

        // Switch responses after thread startup while keeping the initial request count checked.
        next_catalog
            .with_priority(/*p*/ 1)
            .mount(&picker.gateway)
            .await;
        let reply = create_final_assistant_message_sse_response("OK")?;
        responses::mount_response_once(
            &picker.gateway,
            responses::sse_response(reply).insert_header("x-models-etag", "updated"),
        )
        .await;
        let completed = picker
            .app
            .start_turn_and_wait_for_completion(TurnStartParams {
                thread_id,
                input: vec![UserInput::Text {
                    text: "hello".into(),
                    text_elements: vec![],
                }],
                effort: Some(ReasoningEffort::Medium),
                ..Default::default()
            })
            .await?;
        assert_eq!(completed.turn.status, TurnStatus::Completed);
        Ok(picker)
    }

    async fn read_changed_list(&mut self) -> Result<Vec<Model>> {
        assert_eq!(read_changed_provider(&mut self.app).await?, "gateway");
        let models = self.read_list().await?;
        self.assert_no_change().await?;
        Ok(models)
    }

    async fn assert_no_change(&mut self) -> Result<()> {
        self.app
            .assert_no_notification("model/list/changed", Duration::from_millis(200))
            .await
    }
}

#[tokio::test]
async fn model_list_notifies_when_inference_reveals_a_reasoning_cap() -> Result<()> {
    let mut model = gateway_model();
    model
        .supported_reasoning_levels
        .retain(|level| level.effort != ReasoningEffort::High);
    let updated = gateway_catalog("updated", model.clone());
    let mut picker = GatewayPicker::after_reply_with_new_etag(updated).await?;
    assert_eq!(
        picker.read_changed_list().await?,
        [gateway_picker_row(model)]
    );
    Ok(())
}

#[tokio::test]
async fn model_list_skips_notification_when_the_picker_choices_are_unchanged() -> Result<()> {
    let mut model = gateway_model();
    model
        .model_messages
        .get_or_insert_default()
        .instructions_template = Some("Use concise answers.".into());
    let unchanged = gateway_catalog("updated", model);
    let mut picker = GatewayPicker::after_reply_with_new_etag(unchanged).await?;
    picker.assert_no_change().await
}

#[tokio::test]
async fn model_list_notifies_when_a_thread_loads_new_speeds_from_the_shared_cache() -> Result<()> {
    let mut picker = GatewayPicker::open().await?;
    // Another Codex process can save new choices without changing the ETag.
    let mut model = gateway_model();
    model.service_tiers.clear();
    picker.update_shared_cache(model.clone())?;
    picker.start_thread().await?;

    assert_eq!(
        picker.read_changed_list().await?,
        [gateway_picker_row(model)]
    );
    Ok(())
}

#[tokio::test]
async fn model_list_notifies_when_gateway_access_falls_back_to_bundled_models() -> Result<()> {
    let denied = gateway_models(ResponseTemplate::new(/*s*/ 403)).expect(1..);
    let mut picker = GatewayPicker::after_reply_with_new_etag(denied).await?;
    assert_eq!(picker.read_changed_list().await?, expected_visible_models());
    Ok(())
}

#[tokio::test]
async fn list_models_returns_all_models_with_large_limit() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_models_cache(codex_home.path()).await?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized()
        .await?;
    let ModelListResponse {
        data: items,
        next_cursor,
    } = mcp
        .request(|request_id| ClientRequest::ModelList {
            request_id,
            params: ModelListParams {
                limit: Some(100),
                cursor: None,
                include_hidden: None,
                ..Default::default()
            },
        })
        .await?;

    let expected_models = expected_visible_models();

    assert_eq!(items, expected_models);
    assert!(next_cursor.is_none());
    Ok(())
}

#[tokio::test]
async fn list_models_includes_hidden_models() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_models_cache(codex_home.path()).await?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized()
        .await?;
    let ModelListResponse {
        data: items,
        next_cursor,
    } = mcp
        .request(|request_id| ClientRequest::ModelList {
            request_id,
            params: ModelListParams {
                limit: Some(100),
                cursor: None,
                include_hidden: Some(true),
                ..Default::default()
            },
        })
        .await?;

    assert!(items.iter().any(|item| item.hidden));
    assert!(next_cursor.is_none());
    Ok(())
}

#[test_case("chatgpt-access-token", None; "chatgpt")]
#[test_case("test-api-key", Some("test-api-key"); "api key")]
#[tokio::test]
async fn list_models_uses_remote_catalog_as_source_of_truth(
    bearer_token: &str,
    api_key: Option<&str>,
) -> Result<()> {
    let server = MockServer::start().await;
    let remote_models = [
        (
            json!("2030-01-01T00:00:00Z"),
            json!({
                "cyber": ["standard", "daybreak_blue"],
                "daybreak_availability": "available",
            }),
        ),
        (
            json!(null),
            json!({
                "cyber": ["daybreak_red"],
                "daybreak_availability": "available",
            }),
        ),
        (
            json!(null),
            json!({ "cyber": [], "daybreak_availability": "unavailable_for_model" }),
        ),
        (
            json!(null),
            json!({ "cyber": ["standard"], "daybreak_availability": "future_status" }),
        ),
        (
            json!(null),
            json!({ "cyber": ["standard"], "daybreak_availability": "enrollment_required" }),
        ),
        (json!(null), json!({ "cyber": [] })),
        (json!(null), json!(null)),
    ]
    .into_iter()
    .enumerate()
    .map(|(priority, (retirement_at, access_programs))| {
        serde_json::from_value::<ModelInfo>(json!({
            "slug": format!("remote-only-{priority}"),
            "display_name": "Remote Only",
            "description": "Remote-only model for app-server model/list coverage",
            "model_specialty": MODEL_SPECIALTY_CYBER,
            "available_access_programs": access_programs,
            "default_reasoning_level": "max",
            "supported_reasoning_levels": [
                {"effort": "max", "description": "Maximum"},
                {"effort": "low", "description": "Low"},
                {"effort": "focused", "description": "Focused"}
            ],
            "shell_type": "shell_command",
            "visibility": "list",
            "minimal_client_version": [0, 1, 0],
            "supported_in_api": true,
            "priority": priority,
            "upgrade": {
                "model": "replacement-model",
                "migration_markdown": "Use the replacement model.",
                "retirement_at": retirement_at,
            },
            "support_verbosity": false,
            "default_verbosity": null,
            "apply_patch_tool_type": null,
            "truncation_policy": {"mode": "bytes", "limit": 10_000},
            "supports_image_detail_original": false,
            "multi_agent_version": "v2",
            "context_window": 272_000,
            "max_context_window": 272_000,
            "experimental_supported_tools": [],
        }))
    })
    .collect::<Result<Vec<_>, _>>()?;
    // The startup refresh worker and model/list can both fetch before the cache is populated.
    let _models_mock = Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("authorization", format!("Bearer {bearer_token}")))
        .respond_with(
            ResponseTemplate::new(/*s*/ 200).set_body_json(ModelsResponse {
                // This custom provider expects priority ordering even if the array is unsorted.
                models: remote_models.iter().rev().cloned().collect(),
            }),
        )
        .expect(1..)
        .mount_as_scoped(&server)
        .await;

    let codex_home = TempDir::new()?;
    let server_uri = server.uri();
    std::fs::write(
        codex_home.path().join("config.toml"),
        format!(
            r#"
model = "mock-model"
approval_policy = "never"
sandbox_mode = "read-only"
model_provider = "catalog-test"
[features]
api_key_model_discovery = true
[model_providers.catalog-test]
name = "OpenAI"
base_url = "{server_uri}/v1"
requires_openai_auth = true
model_catalog_url = "{server_uri}/v1/models"
"#
        ),
    )?;
    if let Some(api_key) = api_key {
        login_with_api_key(
            codex_home.path(),
            api_key,
            AuthCredentialsStoreMode::File,
            AuthKeyringBackendKind::default(),
        )?;
    } else {
        write_chatgpt_auth(
            codex_home.path(),
            ChatGptAuthFixture::new(bearer_token).plan_type("pro"),
            AuthCredentialsStoreMode::File,
        )?;
    }

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .with_env_overrides(&[("OPENAI_API_KEY", None), ("CODEX_API_KEY", None)])
        .build_initialized()
        .await?;
    let request_id = mcp
        .send_list_models_request(ModelListParams {
            limit: Some(100),
            cursor: None,
            include_hidden: None,
            ..Default::default()
        })
        .await?;
    let response = mcp
        .read_stream_until_response_message(RequestId::Integer(request_id))
        .await?;
    assert_eq!(
        response.result["data"][0]["upgradeInfo"]["retirementAt"],
        json!(1_893_456_000)
    );
    assert_eq!(
        response.result["data"][1]["upgradeInfo"]["retirementAt"],
        serde_json::Value::Null
    );
    assert_eq!(
        response.result["data"]
            .as_array()
            .expect("model/list data should be an array")
            .iter()
            .map(|model| model["availableAccessPrograms"].clone())
            .collect::<Vec<_>>(),
        vec![
            json!({
                "cyber": ["standard", "daybreakBlue"],
                "daybreakAvailability": "available",
            }),
            json!({
                "cyber": ["daybreakRed"],
                "daybreakAvailability": "available",
            }),
            json!({ "cyber": [], "daybreakAvailability": "unavailableForModel" }),
            json!({ "cyber": ["standard"], "daybreakAvailability": "default" }),
            json!({ "cyber": ["standard"], "daybreakAvailability": "enrollmentRequired" }),
            json!({ "cyber": [], "daybreakAvailability": "default" }),
            json!(null),
        ]
    );
    let ModelListResponse {
        data: items,
        next_cursor,
    } = serde_json::from_value(response.result)?;
    let mut expected_presets: Vec<ModelPreset> =
        remote_models.into_iter().map(Into::into).collect();
    ModelPreset::mark_default_by_picker_visibility(&mut expected_presets);
    let mut expected_items = expected_presets
        .iter()
        .map(model_from_preset)
        .collect::<Vec<_>>();
    expected_items[0].supported_reasoning_efforts = vec![
        ReasoningEffortOption {
            reasoning_effort: "max".parse().map_err(Error::msg)?,
            description: "Maximum".to_string(),
        },
        ReasoningEffortOption {
            reasoning_effort: "low".parse().map_err(Error::msg)?,
            description: "Low".to_string(),
        },
        ReasoningEffortOption {
            reasoning_effort: "focused".parse().map_err(Error::msg)?,
            description: "Focused".to_string(),
        },
    ];

    assert_eq!(items, expected_items);
    assert!(next_cursor.is_none());
    Ok(())
}

#[tokio::test]
async fn list_models_uses_display_order_and_marks_the_selection_default() -> Result<()> {
    let home = TempDir::new()?;
    let backend = MockServer::start().await;
    let models = [("z-model", 3), ("a-model", 2), ("recommended", 1)]
        .into_iter()
        .map(|(slug, priority)| ModelInfo {
            priority,
            visibility: ModelVisibility::List,
            ..model_info_from_slug(slug)
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/backend-api/codex/models"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(ModelsResponse { models }))
        .mount(&backend)
        .await;
    write_chatgpt_auth(
        home.path(),
        ChatGptAuthFixture::new("chatgpt-access-token").plan_type("team"),
        AuthCredentialsStoreMode::File,
    )?;
    std::fs::write(
        home.path().join("config.toml"),
        format!("openai_base_url = \"{}/backend-api/codex\"", backend.uri()),
    )?;
    let mut server = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    let response: ModelListResponse = server
        .request(|request_id| ClientRequest::ModelList {
            request_id,
            params: ModelListParams::default(),
        })
        .await?;
    assert_eq!(
        response
            .data
            .iter()
            .map(|row| (row.model.as_str(), row.is_default))
            .collect::<Vec<_>>(),
        [
            ("z-model", false),
            ("a-model", false),
            ("recommended", true)
        ]
    );
    Ok(())
}

#[tokio::test]
async fn list_models_pagination_works() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_models_cache(codex_home.path()).await?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized()
        .await?;

    let expected_models = expected_visible_models();
    let mut cursor = None;
    let mut items = Vec::new();

    for _ in 0..expected_models.len() {
        let ModelListResponse {
            data: page_items,
            next_cursor,
        } = mcp
            .request(|request_id| ClientRequest::ModelList {
                request_id,
                params: ModelListParams {
                    limit: Some(1),
                    cursor: cursor.clone(),
                    include_hidden: None,
                    ..Default::default()
                },
            })
            .await?;

        assert_eq!(page_items.len(), 1);
        items.extend(page_items);

        if let Some(next_cursor) = next_cursor {
            cursor = Some(next_cursor);
        } else {
            assert_eq!(items, expected_models);
            return Ok(());
        }
    }

    panic!(
        "model pagination did not terminate after {} pages",
        expected_models.len()
    );
}

#[tokio::test]
async fn list_models_rejects_invalid_cursor() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_models_cache(codex_home.path()).await?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized()
        .await?;

    let request_id = mcp
        .send_list_models_request(ModelListParams {
            limit: None,
            cursor: Some("invalid".to_string()),
            include_hidden: None,
            ..Default::default()
        })
        .await?;

    let error: JSONRPCError = timeout(
        DEFAULT_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(request_id)),
    )
    .await??;

    assert_eq!(error.id, RequestId::Integer(request_id));
    assert_eq!(error.error.code, INVALID_REQUEST_ERROR_CODE);
    assert_eq!(error.error.message, "invalid cursor: invalid");
    Ok(())
}
