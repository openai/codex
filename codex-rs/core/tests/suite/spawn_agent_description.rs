#![cfg(not(target_os = "windows"))]
#![allow(clippy::unwrap_used)]

use anyhow::Result;
use codex_core::config::AgentRoleConfig;
use codex_core::config::Config;
use codex_features::Feature;
use codex_history::RolloutItem;
use codex_login::CodexAuth;
use codex_models_manager::manager::RefreshStrategy;
use codex_models_manager::manager::SharedModelsManager;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::openai_models::ConfigShellToolType;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelServiceTier;
use codex_protocol::openai_models::ModelVisibility;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use codex_protocol::openai_models::TruncationPolicyConfig;
use codex_protocol::openai_models::default_input_modalities;
use codex_protocol::protocol::MULTI_AGENT_MODE_OPEN_TAG;
use codex_protocol::protocol::MultiAgentVersion;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_models_once;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::namespace_child_tool;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;
use serde_json::Value;
use std::time::Duration;
use std::time::Instant;
use test_case::test_case;
use tokio::time::sleep;

const MULTI_AGENT_V1_NAMESPACE: &str = "multi_agent_v1";
const MULTI_AGENT_V2_NAMESPACE: &str = "collaboration";
const SPAWN_AGENT_TOOL_NAME: &str = "spawn_agent";

fn spawn_agent_description(body: &Value, namespace: &str) -> Option<String> {
    namespace_child_tool(body, namespace, SPAWN_AGENT_TOOL_NAME)
        .and_then(|tool| tool.get("description"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn spawn_agent_exposes_agent_type(body: &Value, namespace: &str) -> bool {
    namespace_child_tool(body, namespace, SPAWN_AGENT_TOOL_NAME)
        .and_then(|tool| tool.pointer("/parameters/properties/agent_type"))
        .is_some()
}

fn resolved_root_usage_hint(config: &Config, request: &ResponsesRequest) -> String {
    if let Some(configured) = config.multi_agent_v2.root_agent_usage_hint_text.as_deref() {
        return format!("<multi_agent_role>{configured}</multi_agent_role>");
    }

    request
        .message_input_text_groups("developer")
        .into_iter()
        .rev()
        .find_map(|group| {
            (group.len() == 1 && group[0].contains("available concurrency slots"))
                .then(|| group[0].clone())
        })
        .expect("resolved root usage hint should be a standalone developer message")
}

fn test_model_info(
    slug: &str,
    display_name: &str,
    description: &str,
    visibility: ModelVisibility,
    default_reasoning_level: ReasoningEffort,
    supported_reasoning_levels: Vec<ReasoningEffortPreset>,
    service_tiers: Vec<ModelServiceTier>,
) -> ModelInfo {
    ModelInfo {
        slug: slug.to_string(),
        display_name: display_name.to_string(),
        description: Some(description.to_string()),
        default_reasoning_level: Some(default_reasoning_level),
        supported_reasoning_levels,
        shell_type: ConfigShellToolType::UnifiedExec,
        visibility,
        supported_in_api: true,
        input_modalities: default_input_modalities(),
        supports_search_tool: false,
        deferred_message_user_tools: false,
        defer_environment_context: false,
        supports_experimental_context: false,
        use_responses_lite: false,
        supports_reasoning_effort_updates: false,
        guardian: None,
        node_repl_auto_review_required: false,
        node_repl_disabled: false,
        auto_review_model_override: None,
        model_specialty: None,
        tool_mode: None,
        multi_agent_version: None,
        multi_agent_reasoning_effort: None,
        multi_agent_tools_in_code_mode: None,
        code_mode_all_tools_schema: None,
        compress_skill_paths: None,
        model_etag: None,
        pathless_host_skills: None,
        injected_additional_context_keys: None,
        priority: 1,
        additional_speed_tiers: Vec::new(),
        service_tiers,
        default_service_tier: None,
        available_access_programs: None,
        upgrade: None,
        model_messages: None,
        skill_catalog_layout: None,
        defer_skill_tools: None,
        short_skill_tool_descriptions: None,
        include_skills_usage_instructions: false,
        include_plugin_usage_instructions: false,
        include_apps_usage_instructions: false,
        supports_reasoning_summary_parameter: true,
        default_reasoning_summary: ReasoningSummary::Auto,
        support_verbosity: false,
        default_verbosity: None,
        availability_nux: None,
        apply_patch_tool_type: None,
        web_search_tool_type: Default::default(),
        truncation_policy: TruncationPolicyConfig::bytes(/*limit*/ 10_000),
        supports_image_detail_original: false,
        context_window: Some(272_000),
        max_context_window: None,
        auto_compact_token_limit: None,
        comp_hash: None,
        effective_context_window_percent: 95,
        experimental_supported_tools: Vec::new(),
    }
}

async fn wait_for_model_available(manager: &SharedModelsManager, slug: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let available_models = manager
            .list_models(
                RefreshStrategy::Online,
                codex_core::test_support::default_http_client_factory(),
            )
            .await;
        if available_models.iter().any(|model| model.model == slug) {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for remote model {slug} to appear");
        }
        sleep(Duration::from_millis(25)).await;
    }
}

#[test_case(MultiAgentVersion::V1, false; "v1_description")]
#[test_case(MultiAgentVersion::V2, false; "v2_description")]
#[test_case(MultiAgentVersion::V2, true; "v2_context")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_catalog_flag_controls_refresh(
    multi_agent_version: MultiAgentVersion,
    model_catalog_in_context: bool,
) -> Result<()> {
    // The V1 context case also snapshots the full request history in scenarios.rs.
    model_catalog_refresh_requests(multi_agent_version, model_catalog_in_context).await?;
    Ok(())
}

#[test_case(false, true; "schema")]
#[test_case(true, false; "context")]
#[test_case(true, true; "hidden")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expanded_spawn_model_catalog_and_error_preserve_the_visible_limit(
    model_catalog_in_context: bool,
    hide_model_catalog_in_context: bool,
) -> Result<()> {
    let server = start_mock_server().await;
    let long_description = "x".repeat(300);
    let mut models = (1..=17)
        .map(|index| {
            let slug = format!("picker-model-{index:02}");
            let description = if index == 1 {
                long_description.as_str()
            } else {
                "Picker model"
            };
            let mut model = test_model_info(
                &slug,
                &slug,
                description,
                ModelVisibility::List,
                ReasoningEffort::Low,
                Vec::new(),
                Vec::new(),
            );
            model.priority = index;
            model
        })
        .collect::<Vec<_>>();
    let mut hidden = models[0].clone();
    hidden.slug = "hidden-model".to_string();
    hidden.visibility = ModelVisibility::Hide;
    hidden.priority = -2;
    let mut disabled = models[0].clone();
    disabled.slug = "disabled-model".to_string();
    disabled.multi_agent_version = Some(MultiAgentVersion::Disabled);
    disabled.priority = -1;
    models.extend([hidden, disabled]);
    mount_models_once(&server, ModelsResponse { models }).await;

    const CALL_ID: &str = "unknown-spawn-model";
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp1"),
                ev_function_call_with_namespace(
                    CALL_ID,
                    MULTI_AGENT_V2_NAMESPACE,
                    SPAWN_AGENT_TOOL_NAME,
                    &serde_json::json!({
                        "message": "Do the task",
                        "task_name": "worker",
                        "model": "missing-model",
                    })
                    .to_string(),
                ),
                ev_completed("resp1"),
            ]),
            sse(vec![ev_response_created("resp2"), ev_completed("resp2")]),
        ],
    )
    .await;
    let test = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model("picker-model-01")
        .with_config(move |config| {
            config.features.enable(Feature::Collab).unwrap();
            config.features.enable(Feature::MultiAgentV2).unwrap();
            config
                .features
                .set_enabled(Feature::ModelCatalogInContext, model_catalog_in_context)
                .unwrap();
            config
                .features
                .set_enabled(
                    Feature::HideModelCatalogInContext,
                    hide_model_catalog_in_context,
                )
                .expect("configure world-state listing");
            config.multi_agent_v2.hide_spawn_agent_metadata = false;
        })
        .build_with_auto_env(&server)
        .await?;
    wait_for_model_available(&test.thread_manager.get_models_manager(), "picker-model-01").await;
    test.submit_turn("hello").await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 2);
    let description = spawn_agent_description(&requests[0].body_json(), MULTI_AGENT_V2_NAMESPACE)
        .expect("spawn_agent description");
    let catalog = requests[0]
        .message_input_texts("developer")
        .into_iter()
        .find(|message| message.starts_with("<model_catalog>"));
    let show_catalog = model_catalog_in_context && !hide_model_catalog_in_context;
    assert_eq!(catalog.is_some(), show_catalog);
    assert_eq!(description.contains("<model_catalog>"), show_catalog);
    let expected = (1..=16)
        .map(|index| format!("picker-model-{index:02}"))
        .collect::<Vec<_>>();
    let listing = catalog.as_deref().unwrap_or(&description);
    let listed = listing
        .lines()
        .filter_map(|line| line.strip_prefix("- `"))
        .filter_map(|line| line.split_once('`').map(|(slug, _)| slug.to_string()))
        .collect::<Vec<_>>();
    if model_catalog_in_context && hide_model_catalog_in_context {
        assert!(listed.is_empty());
    } else {
        assert_eq!(listed, expected);
    }
    if model_catalog_in_context {
        assert!(!listing.contains(&"x".repeat(251)));
    } else {
        assert!(listing.contains(&long_description));
    }

    let (output, _) = requests[1]
        .function_call_output_content_and_success(CALL_ID)
        .expect("spawn_agent error output");
    assert_eq!(
        output,
        Some(format!(
            "Unknown model `missing-model` for spawn_agent. Available models: {}",
            expected.join(", ")
        ))
    );
    Ok(())
}

pub(super) fn spawn_model_catalog() -> ModelsResponse {
    ModelsResponse {
        models: vec![
            test_model_info(
                "visible-model",
                "Visible Model",
                "Fast and capable",
                ModelVisibility::List,
                ReasoningEffort::Medium,
                vec![
                    ReasoningEffortPreset {
                        effort: ReasoningEffort::Low,
                        description: "Quick scan".to_string(),
                    },
                    ReasoningEffortPreset {
                        effort: ReasoningEffort::Medium,
                        description: "Balanced".to_string(),
                    },
                    ReasoningEffortPreset {
                        effort: ReasoningEffort::High,
                        description: "Deep dive".to_string(),
                    },
                ],
                vec![ModelServiceTier {
                    id: "priority".to_string(),
                    name: "Fast".to_string(),
                    description: "1.5x speed, increased usage".to_string(),
                }],
            ),
            test_model_info(
                "hidden-model",
                "Hidden Model",
                "Should not be shown",
                ModelVisibility::Hide,
                ReasoningEffort::Low,
                vec![ReasoningEffortPreset {
                    effort: ReasoningEffort::Low,
                    description: "Not visible".to_string(),
                }],
                Vec::new(),
            ),
        ],
    }
}

pub(super) async fn model_catalog_refresh_requests(
    multi_agent_version: MultiAgentVersion,
    model_catalog_in_context: bool,
) -> Result<Vec<ResponsesRequest>> {
    let server = start_mock_server().await;
    mount_models_once(&server, spawn_model_catalog()).await;
    let resp_mock = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp1"), ev_completed("resp1")]),
    )
    .await;

    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model("visible-model")
        .with_config(move |config| {
            config
                .features
                .enable(Feature::Collab)
                .expect("test config should allow feature update");
            config
                .features
                .set_enabled(
                    Feature::MultiAgentV2,
                    multi_agent_version == MultiAgentVersion::V2,
                )
                .expect("set multi-agent version");
            config
                .features
                .disable(Feature::ModelCatalogLookup)
                .expect("disable model lookup");
            config
                .features
                .disable(Feature::HideModelCatalogInContext)
                .expect("show the inline catalog");
            config
                .features
                .set_enabled(Feature::ModelCatalogInContext, model_catalog_in_context)
                .expect("set inline catalog placement");
            config.multi_agent_v2.hide_spawn_agent_metadata = false;
            config.base_instructions = Some("Test model instructions.".to_string());
            config.include_environment_context = false;
        });
    let test = builder.build_with_auto_env(&server).await?;
    wait_for_model_available(&test.thread_manager.get_models_manager(), "visible-model").await;

    test.submit_turn("hello").await?;

    let request = resp_mock.single_request();
    let body = request.body_json();
    let namespace = match multi_agent_version {
        MultiAgentVersion::V1 => MULTI_AGENT_V1_NAMESPACE,
        MultiAgentVersion::V2 | MultiAgentVersion::V3 => MULTI_AGENT_V2_NAMESPACE,
        MultiAgentVersion::Disabled => unreachable!("this scenario requires spawning"),
    };
    let description = spawn_agent_description(&body, namespace)
        .expect("spawn_agent description should be present");
    let catalog = request.message_input_texts("developer").join("\n");
    let listing = if model_catalog_in_context {
        &catalog
    } else {
        &description
    };

    assert!(
        listing.contains("- `visible-model`: Fast and capable"),
        "expected visible model summary in model catalog: {catalog:?}"
    );
    assert_eq!(
        description.contains("Pick model overrides from the latest <model_catalog> listing."),
        model_catalog_in_context
    );
    assert_eq!(
        catalog.contains("<model_catalog>"),
        model_catalog_in_context
    );
    assert_eq!(
        description.contains("- `visible-model`: Fast and capable"),
        !model_catalog_in_context
    );
    let expected_inherited_model_guidance = if multi_agent_version == MultiAgentVersion::V2
        && model_catalog_in_context
    {
        "Spawned agents inherit your current model by default. Do not set the `model` field unless the user explicitly asks for a different model."
    } else {
        "Spawned agents inherit your current model by default. Omit `model` to use that preferred default; set `model` only when an explicit override is needed."
    };
    assert!(
        description.contains(expected_inherited_model_guidance),
        "expected inherited-model guidance in spawn_agent description: {description:?}"
    );
    assert_eq!(
        description.contains(
            "Do not set the `model` field unless the user explicitly asks for a different model."
        ),
        multi_agent_version == MultiAgentVersion::V1 || model_catalog_in_context,
        "expected model override usage guidance in spawn_agent description: {description:?}"
    );
    assert!(
        listing.contains("Reasoning efforts: low, medium (default), high."),
        "expected default reasoning effort in model catalog: {catalog:?}"
    );
    assert!(
        listing.contains("Service tiers: priority."),
        "expected service tier guidance in model catalog: {catalog:?}"
    );
    assert!(
        !listing.contains("hidden-model"),
        "hidden picker model should be omitted from model catalog: {catalog:?}"
    );
    if multi_agent_version == MultiAgentVersion::V1 {
        assert!(
        description.contains(
            "Do not spawn sub-agents unless the user or applicable AGENTS.md/skill instructions explicitly ask for sub-agents, delegation, or parallel agent work."
        ),
        "expected explicit authorization rule in spawn_agent description: {description:?}"
    );
        assert!(
        description.contains(
            "Requests for depth, thoroughness, research, investigation, or detailed codebase analysis do not count as permission to spawn."
        ) && description.contains("### When to delegate vs. do the subtask yourself"),
        "expected delegation decision guidance in spawn_agent description: {description:?}"
    );
        assert!(
            !description.contains("A mini model can solve many tasks faster than the main model."),
            "spawn_agent description should not encourage choosing a smaller model by default: {description:?}"
        );
    }

    // Only the opt-in path keeps the tool schema stable across a catalog refresh.
    let manager = test.thread_manager.get_models_manager();
    let mut refreshed = manager
        .raw_model_catalog(RefreshStrategy::Offline, test.config.http_client_factory())
        .await;
    refreshed
        .models
        .iter_mut()
        .find(|model| model.slug == "visible-model")
        .expect("visible model")
        .description = Some("Updated picker copy".to_string());
    mount_models_once(&server, refreshed.clone()).await;
    assert_eq!(
        manager
            .raw_model_catalog(RefreshStrategy::Online, test.config.http_client_factory())
            .await
            .models,
        refreshed.models
    );
    let expected_catalogs = request
        .message_input_texts("developer")
        .into_iter()
        .filter(|text| text.starts_with("<model_catalog>"))
        .flat_map(|catalog| {
            [
                catalog.clone(),
                catalog.replace("Fast and capable", "Updated picker copy"),
            ]
        })
        .collect::<Vec<_>>();
    let mut requests = vec![request];
    for turn in ["after catalog refresh", "without another catalog change"] {
        let response = mount_sse_once(&server, sse(vec![ev_completed(turn)])).await;
        test.submit_turn(turn).await?;
        let current = response.single_request();
        if model_catalog_in_context {
            assert_eq!(current.body_json()["tools"], body["tools"]);
        } else {
            let expected_tools = serde_json::to_string(&body["tools"])?
                .replace("Fast and capable", "Updated picker copy");
            assert_eq!(
                current.body_json()["tools"],
                serde_json::from_str::<Value>(&expected_tools)?
            );
        }
        assert!(
            current
                .input()
                .starts_with(&requests.last().unwrap().input())
        );
        assert_eq!(
            current
                .message_input_texts("developer")
                .into_iter()
                .filter(|text| text.starts_with("<model_catalog>"))
                .collect::<Vec<_>>(),
            expected_catalogs,
        );
        requests.push(current);
    }
    Ok(requests)
}

#[test_case(false, false, MULTI_AGENT_V1_NAMESPACE; "v1 hides agent type without roles")]
#[test_case(true, true, "collaboration"; "v2 exposes agent type with a role")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_agent_roles_control_spawn_agent_type(
    multi_agent_v2: bool,
    has_agent_role: bool,
    namespace: &str,
) -> Result<()> {
    let server = start_mock_server().await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp1"), ev_completed("resp1")]),
    )
    .await;
    let test = test_codex()
        .with_config(move |config| {
            config
                .features
                .enable(Feature::Collab)
                .expect("test config should allow feature update");
            if multi_agent_v2 {
                config
                    .features
                    .enable(Feature::MultiAgentV2)
                    .expect("test config should allow feature update");
            } else {
                config
                    .features
                    .disable(Feature::MultiAgentV2)
                    .expect("test config should allow feature update");
            }
            if has_agent_role {
                config.agent_roles.insert(
                    "researcher".to_string(),
                    AgentRoleConfig {
                        description: Some("Research role".to_string()),
                        config_file: None,
                        nickname_candidates: None,
                    },
                );
            }
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("hello").await?;

    assert_eq!(
        spawn_agent_exposes_agent_type(&response.single_request().body_json(), namespace),
        has_agent_role
    );
    Ok(())
}

/// Wait guidance belongs to overridable developer instructions, never the tool schema.
#[test_case(None, true; "default developer instructions include wait guidance")]
#[test_case(Some("Custom root instructions."), false; "custom developer instructions replace wait guidance")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_agent_v2_wait_guidance_uses_overridable_developer_instructions(
    root_agent_usage_hint_text: Option<&str>,
    expected_wait_guidance: bool,
) -> Result<()> {
    let root_agent_usage_hint_text = root_agent_usage_hint_text.map(str::to_string);
    let server = start_mock_server().await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp1"), ev_completed("resp1")]),
    )
    .await;
    let test = test_codex()
        .with_config(move |config| {
            config
                .features
                .enable(Feature::MultiAgentV2)
                .expect("test config should allow feature update");
            if let Some(root_agent_usage_hint_text) = root_agent_usage_hint_text {
                config.multi_agent_v2.root_agent_usage_hint_text = Some(root_agent_usage_hint_text);
            }
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("hello").await?;

    let request = response.single_request();
    let developer_messages = request.message_input_texts("developer");
    let has_wait_guidance = developer_messages.iter().any(|message| {
        message.contains(
            "When calling `wait_agent`, prefer longer waits (minutes) to avoid busy polling.",
        )
    });
    assert_eq!(has_wait_guidance, expected_wait_guidance);

    let body = request.body_json();
    let wait_agent_tool = namespace_child_tool(&body, MULTI_AGENT_V2_NAMESPACE, "wait_agent")
        .expect("wait_agent should be exposed");
    assert_eq!(
        wait_agent_tool
            .pointer("/parameters/properties/timeout_ms/description")
            .and_then(Value::as_str),
        Some("Timeout in milliseconds. Defaults to 30000, min 10000, max 3600000.")
    );

    Ok(())
}

/// Resumed legacy threads receive current usage hints once, before their active mode.
/// Configured hint overrides and disabled wait tools must retain their existing semantics.
#[test_case(true, None, true; "legacy resume restores default wait guidance")]
#[test_case(true, Some("Custom root instructions."), false; "legacy resume preserves custom usage hints")]
#[test_case(true, Some("Legacy root instructions."), false; "legacy resume preserves unchanged custom usage hints")]
#[test_case(false, None, false; "legacy resume omits disabled wait guidance")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_agent_v2_cold_resume_refreshes_legacy_usage_hints_once(
    wait_agent_enabled: bool,
    resumed_root_agent_usage_hint_text: Option<&str>,
    expected_wait_guidance: bool,
) -> Result<()> {
    let resumed_root_agent_usage_hint_text = resumed_root_agent_usage_hint_text.map(str::to_string);
    let legacy_root_agent_usage_hint_text = "Legacy root instructions.";
    let wait_guidance =
        "When calling `wait_agent`, prefer longer waits (minutes) to avoid busy polling.";
    let config_toml = format!(
        "[features.multi_agent_v2]\nenabled = true\nwait_agent_enabled = {wait_agent_enabled}\n"
    );
    let server = start_mock_server().await;
    let initial_response = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-initial"),
            ev_completed("resp-initial"),
        ]),
    )
    .await;
    let initial = test_codex()
        .with_pre_build_hook(move |home| {
            std::fs::write(home.join("config.toml"), &config_toml)
                .expect("write multi-agent configuration");
        })
        .with_config(move |config| {
            config.multi_agent_v2.root_agent_usage_hint_text =
                Some(legacy_root_agent_usage_hint_text.to_string());
        })
        .build_with_auto_env(&server)
        .await?;

    initial.submit_turn("before upgrading").await?;

    let initial_request = initial_response.single_request();
    let tagged_legacy_hint = resolved_root_usage_hint(&initial.config, &initial_request);
    assert!(
        initial_request
            .message_input_text_groups("developer")
            .iter()
            .any(|group| group.len() == 1 && group[0] == tagged_legacy_hint),
        "legacy usage hint should be its own developer message"
    );
    assert!(
        !initial_request
            .message_input_texts("developer")
            .iter()
            .any(|message| message.contains(wait_guidance)),
        "legacy rollout should not already contain wait guidance"
    );

    let home = initial.home.clone();
    let rollout_path = initial
        .session_configured
        .rollout_path
        .clone()
        .expect("initial session should have a rollout path");
    initial.codex.shutdown_and_wait().await?;

    let mut removed_recorded_usage_hint = false;
    let mut removed_usage_hint_presence = false;
    let legacy_rollout = std::fs::read_to_string(&rollout_path)?
        .replace(&tagged_legacy_hint, legacy_root_agent_usage_hint_text)
        .lines()
        .map(codex_rollout::parse_rollout_line)
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .map(|mut line| {
            if let RolloutItem::WorldState(world_state) = &mut line.item {
                let state = &mut world_state.state;
                removed_recorded_usage_hint |= state.remove("multi_agent_usage_hint").is_some();
                if let Some(mode) = state
                    .get_mut("multi_agent_mode")
                    .and_then(Value::as_object_mut)
                {
                    removed_usage_hint_presence |= mode.remove("usage_hint_hash").is_some();
                }
            }
            serde_json::to_string(&line)
        })
        .collect::<std::result::Result<Vec<_>, _>>()?
        .join("\n");
    assert!(
        removed_recorded_usage_hint,
        "initial rollout should contain a usage-hint world-state section"
    );
    assert!(
        removed_usage_hint_presence,
        "initial rollout should record usage-hint presence on its active mode"
    );
    std::fs::write(&rollout_path, format!("{legacy_rollout}\n"))?;

    let resumed_responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-resumed-first"),
                ev_completed("resp-resumed-first"),
            ]),
            sse(vec![
                ev_response_created("resp-resumed-second"),
                ev_completed("resp-resumed-second"),
            ]),
        ],
    )
    .await;
    let mut resumed_builder = test_codex().with_config(move |config| {
        if let Some(root_agent_usage_hint_text) = resumed_root_agent_usage_hint_text {
            config.multi_agent_v2.root_agent_usage_hint_text = Some(root_agent_usage_hint_text);
        }
    });
    let resumed = resumed_builder.resume(&server, home, rollout_path).await?;

    resumed.submit_turn("first turn after upgrading").await?;
    resumed.submit_turn("second turn after upgrading").await?;

    let requests = resumed_responses.requests();
    assert_eq!(requests.len(), 2);
    let current_usage_hint = resolved_root_usage_hint(&resumed.config, &requests[0]);
    for request in &requests {
        let developer_messages = request.message_input_text_groups("developer");
        let current_usage_hint_positions = developer_messages
            .iter()
            .enumerate()
            .filter_map(|(index, group)| {
                (group.len() == 1 && group[0] == current_usage_hint).then_some(index)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            current_usage_hint_positions.len(),
            1,
            "current usage hint should appear exactly once as a standalone developer message: \
             {developer_messages:?}"
        );
        let active_mode_position = developer_messages
            .iter()
            .rposition(|group| {
                group
                    .iter()
                    .any(|message| message.contains(MULTI_AGENT_MODE_OPEN_TAG))
            })
            .expect("resumed context should include an active multi-agent mode");
        assert!(
            current_usage_hint_positions[0] < active_mode_position,
            "active mode must follow the current usage hint: {developer_messages:?}"
        );
        let wait_guidance_count = developer_messages
            .iter()
            .flatten()
            .filter(|message| message.contains(wait_guidance))
            .count();
        assert_eq!(
            wait_guidance_count,
            usize::from(expected_wait_guidance),
            "wait guidance must follow configured tool availability and usage-hint overrides"
        );

        let body = request.body_json();
        let wait_agent_tool = namespace_child_tool(&body, MULTI_AGENT_V2_NAMESPACE, "wait_agent");
        assert_eq!(wait_agent_tool.is_some(), wait_agent_enabled);
        if let Some(wait_agent_tool) = wait_agent_tool {
            assert_eq!(
                wait_agent_tool
                    .pointer("/parameters/properties/timeout_ms/description")
                    .and_then(Value::as_str),
                Some("Timeout in milliseconds. Defaults to 30000, min 10000, max 3600000.")
            );
        }
    }

    Ok(())
}

/// Resuming after wait-tool availability changes must refresh stale usage guidance once.
/// The active multi-agent mode must remain after the updated instructions.
#[test_case(true, false; "disabled wait agent invalidates prior guidance")]
#[test_case(false, true; "enabled wait agent adds current guidance")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_agent_v2_resume_refreshes_changed_wait_guidance(
    initial_wait_agent_enabled: bool,
    resumed_wait_agent_enabled: bool,
) -> Result<()> {
    let wait_guidance =
        "When calling `wait_agent`, prefer longer waits (minutes) to avoid busy polling.";
    let initial_config_toml = format!(
        "[features.multi_agent_v2]\nenabled = true\nwait_agent_enabled = {initial_wait_agent_enabled}\n"
    );
    let server = start_mock_server().await;
    let initial_response = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-initial"),
            ev_completed("resp-initial"),
        ]),
    )
    .await;
    let initial = test_codex()
        .with_pre_build_hook(move |home| {
            std::fs::write(home.join("config.toml"), &initial_config_toml)
                .expect("write initial multi-agent configuration");
        })
        .build_with_auto_env(&server)
        .await?;

    initial
        .submit_turn("before changing wait-agent availability")
        .await?;

    let initial_request = initial_response.single_request();
    assert_eq!(
        namespace_child_tool(
            &initial_request.body_json(),
            MULTI_AGENT_V2_NAMESPACE,
            "wait_agent"
        )
        .is_some(),
        initial_wait_agent_enabled
    );

    let home = initial.home.clone();
    let rollout_path = initial
        .session_configured
        .rollout_path
        .clone()
        .expect("initial session should have a rollout path");
    initial.codex.shutdown_and_wait().await?;
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            "[features.multi_agent_v2]\nenabled = true\nwait_agent_enabled = {resumed_wait_agent_enabled}\n"
        ),
    )?;

    let resumed_responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-resumed-first"),
                ev_completed("resp-resumed-first"),
            ]),
            sse(vec![
                ev_response_created("resp-resumed-second"),
                ev_completed("resp-resumed-second"),
            ]),
        ],
    )
    .await;
    let resumed = test_codex().resume(&server, home, rollout_path).await?;

    resumed
        .submit_turn("first turn with updated wait-agent availability")
        .await?;
    resumed
        .submit_turn("second turn with updated wait-agent availability")
        .await?;

    let requests = resumed_responses.requests();
    assert_eq!(requests.len(), 2);
    let current_usage_hint = resolved_root_usage_hint(&resumed.config, &requests[0]);
    for request in &requests {
        let developer_messages = request.message_input_text_groups("developer");
        let current_usage_hint_positions = developer_messages
            .iter()
            .enumerate()
            .filter_map(|(index, group)| {
                (group.len() == 1 && group[0] == current_usage_hint).then_some(index)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            current_usage_hint_positions.len(),
            1,
            "current usage hint should refresh earlier guidance exactly once: \
             {developer_messages:?}"
        );
        let current_usage_hint_position = current_usage_hint_positions[0];
        let current_usage_message = &developer_messages[current_usage_hint_position][0];
        assert_eq!(
            current_usage_message.contains(wait_guidance),
            resumed_wait_agent_enabled
        );
        let active_mode_position = developer_messages
            .iter()
            .rposition(|group| {
                group
                    .iter()
                    .any(|message| message.contains(MULTI_AGENT_MODE_OPEN_TAG))
            })
            .expect("resumed context should include an active multi-agent mode");
        assert!(
            current_usage_hint_position < active_mode_position,
            "active mode must follow updated usage instructions: {developer_messages:?}"
        );

        assert_eq!(
            namespace_child_tool(&request.body_json(), MULTI_AGENT_V2_NAMESPACE, "wait_agent")
                .is_some(),
            resumed_wait_agent_enabled
        );
    }

    Ok(())
}

#[test_case(true, false; "wait agent remains available without clock sleep")]
#[test_case(true, true; "wait agent remains available with clock sleep")]
#[test_case(false, false; "wait agent can be disabled without clock sleep")]
#[test_case(false, true; "wait agent can be disabled with clock sleep")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_agent_v2_wait_agent_tool_follows_configuration(
    wait_agent_enabled: bool,
    sleep_tool_enabled: bool,
) -> Result<()> {
    let current_time_reminder = if sleep_tool_enabled {
        r#"
[features.current_time_reminder]
enabled = true
sleep_tool = true
"#
    } else {
        ""
    };
    let config_toml = format!(
        r#"
[features.multi_agent_v2]
enabled = true
wait_agent_enabled = {wait_agent_enabled}
{current_time_reminder}"#
    );
    let server = start_mock_server().await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp1"), ev_completed("resp1")]),
    )
    .await;
    let test = test_codex()
        .with_pre_build_hook(move |home| {
            std::fs::write(home.join("config.toml"), &config_toml)
                .expect("write multi-agent configuration");
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("hello").await?;

    let request = response.single_request();
    let body = request.body_json();
    assert!(namespace_child_tool(&body, MULTI_AGENT_V2_NAMESPACE, SPAWN_AGENT_TOOL_NAME).is_some());
    assert_eq!(
        namespace_child_tool(&body, MULTI_AGENT_V2_NAMESPACE, "wait_agent").is_some(),
        wait_agent_enabled
    );
    assert_eq!(
        namespace_child_tool(&body, "clock", "sleep").is_some(),
        sleep_tool_enabled
    );
    assert_eq!(
        request
            .message_input_texts("developer")
            .iter()
            .any(|message| {
                message.contains(
                "When calling `wait_agent`, prefer longer waits (minutes) to avoid busy polling.",
            )
            }),
        wait_agent_enabled
    );

    Ok(())
}
