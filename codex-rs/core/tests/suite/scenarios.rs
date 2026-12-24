//! Multi-turn Astra scenarios snapshot the model-visible request history of shipped features.

#[path = "scenarios_model_context.rs"]
mod model_context;

#[path = "scenarios_bundled_app_hooks.rs"]
mod bundled_app_hooks;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn executor_discovery_v2_refreshes_inventory_and_reuses_it_across_turns() -> anyhow::Result<()>
{
    super::executor_discovery_v2::check_acquisition(/*enabled*/ true, "0.164.0").await
}

#[test_case::test_case(DiscoveryFailure::None; "success")]
#[test_case::test_case(DiscoveryFailure::Server; "server_failure")]
#[tokio::test]
async fn executor_discovery_v2_prepares_inventory_while_sampling(
    failure: DiscoveryFailure,
) -> anyhow::Result<()> {
    super::executor_discovery_v2::check_discovery_readiness(failure).await
}

#[path = "scenarios_turn_input_agent_message.rs"]
mod turn_input_agent_message;

#[path = "scenarios_multi_environment_mcp.rs"]
mod multi_environment_mcp;

use super::executor_discovery_v2::DiscoveryFailure;
use super::image_rollout::RecordingFileAttachmentStore;
use super::permissions_messages::PermissionPathScenario;
use codex_attachment_store::AttachmentStoreErrorKind;
use codex_attachment_store::UploadContent;
use codex_core::RequestCountry;
use codex_protocol_test_support::ContentItemTestExt;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_analytics::CompactionTrigger;
use codex_config::ConfigLayerEntry;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::types::McpServerConfig;
use codex_context_fragments::AnsweredQuestion;
use codex_context_fragments::ContextualUserFragment;
use codex_core::ForkSnapshot;
use codex_core::StartThreadOptions;
use codex_core::TurnInput;
use codex_core::TurnInputRequest;
use codex_core::compact::AutoCompactionDisabled;
use codex_core::config::Config;
use codex_core::config::TokenBudgetConfig;
use codex_exec_server::CreateDirectoryOptions;
use codex_exec_server::EnvironmentManager;
use codex_exec_server::LOCAL_ENVIRONMENT_ID;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::ExtensionRegistry;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_features::Feature;
use codex_history::RolloutItem;
use codex_image_generation_extension::install as install_image_generation_extension;
use codex_login::CodexAuth;
use codex_models_manager::bundled_models_response;
use codex_protocol::capabilities::CapabilityRootLocation;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::items::AgentMessageDelivery;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::PermissionProfileSnapshot;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::AsyncCompactionMessages;
use codex_protocol::openai_models::CodeModeToolMessages;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ToolMessage;
use codex_protocol::openai_models::ToolMode;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::protocol::AdditionalContextEntry;
use codex_protocol::protocol::AdditionalContextKind;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnEnvironmentSelection;
use codex_protocol::protocol::TurnEnvironmentSelections;
use codex_protocol::protocol::TurnSettingsUpdate;
use codex_protocol::protocol::TurnSettingsUpdateOutcome;
use codex_protocol::request_user_input::RequestUserInputAnswer;
use codex_protocol::request_user_input::RequestUserInputResponse;
use codex_protocol::user_input::UserInput;
use codex_skills_extension::ExecutorSkillProvider;
use codex_skills_extension::SkillProviders;
use codex_skills_extension::SkillsExtensionConfig;
use codex_skills_extension::install;
use codex_skills_extension::install_with_providers;
use codex_utils_path_uri::PathUri;
use core_test_support::AnswerPrompt;
use core_test_support::context_snapshot;
use core_test_support::context_snapshot::ContextSnapshotOptions;
use core_test_support::context_snapshot::SnapshotEntry;
use core_test_support::exec_server::ExecServerProcess;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_completed_with_tokens;
use core_test_support::responses::ev_custom_tool_call;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_message_item_added;
use core_test_support::responses::ev_output_text_delta;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::ev_tool_search_call;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::skip_if_wine_exec;
use core_test_support::stdio_server_bin;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::TestEnv;
use core_test_support::test_codex::configure_scenario_catalog;
use core_test_support::test_codex::environment_config_for_selection;
use core_test_support::test_codex::executor_path_uri;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::test_env;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use core_test_support::wait_for_mcp_server;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::oneshot;

const ONE_PIXEL_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

#[path = "scenarios_injected_agent_mail.rs"]
mod injected_agent_mail;

#[path = "scenarios_dynamic_tools.rs"]
mod dynamic_tools;

#[path = "scenarios_audio_file_tests.rs"]
mod audio_file;

#[path = "scenarios_audio_recovery_tests.rs"]
mod audio_recovery;

#[path = "scenarios_restored_history_prewarm.rs"]
mod restored_history_prewarm;

#[path = "scenarios_retained_tool_outputs.rs"]
mod retained_tool_outputs;

#[path = "scenarios_encrypted_hooks.rs"]
mod encrypted_hooks;

#[path = "scenarios_exec_tools.rs"]
mod exec_tools;
#[path = "scenarios_incremental_tools.rs"]
mod incremental_tools;
#[path = "scenarios_incremental_tools_resume.rs"]
mod incremental_tools_resume;

#[path = "scenarios_model_instructions.rs"]
mod model_instructions;

#[path = "scenarios/catalog_settings.rs"]
mod catalog_settings;

#[path = "scenarios_catalog_approval_instructions_tests.rs"]
mod catalog_approval_instructions;

#[path = "scenarios_catalog_apps_instructions_tests.rs"]
mod catalog_apps_instructions;

#[path = "scenarios_managed_human_approval_tests.rs"]
mod managed_human_approval;

#[path = "scenarios_code_mode_all_tools_tests.rs"]
mod code_mode_all_tools;
#[path = "scenarios_context_management_tools.rs"]
mod context_management_tools;

#[path = "scenarios_code_mode_settled_helpers_tests.rs"]
mod code_mode_settled_helpers;

#[path = "scenarios_command_sessions_tests.rs"]
mod command_sessions;

#[path = "scenarios_config_tools_tests.rs"]
mod config_tools;

#[path = "scenarios_strict_3p_cache.rs"]
mod strict_3p_cache;

#[path = "scenarios_agent_message_board.rs"]
mod agent_message_board;

#[path = "scenarios_mailbox_preemption_tests.rs"]
mod mailbox_preemption;

#[path = "scenarios_agent_eviction_tests.rs"]
mod agent_eviction;

#[path = "scenarios_reserved_spawn.rs"]
mod reserved_spawn;

#[path = "host_turn_admission.rs"]
pub(super) mod host_turn_admission;

#[path = "scenarios_partial_answers.rs"]
mod partial_answers;

#[path = "scenarios_guardian_async_elastic.rs"]
mod guardian_async_elastic;

#[path = "scenarios_guardian_sender_context.rs"]
mod guardian_sender_context;

#[path = "scenarios_guardian_shadow.rs"]
mod guardian_shadow;

#[path = "scenarios_guardian_direct_review.rs"]
pub(super) mod guardian_direct_review;

#[path = "scenarios_guardian_direct_mcp.rs"]
pub(super) mod guardian_direct_mcp;

#[path = "scenarios_guardian_extra_policy.rs"]
mod guardian_extra_policy;

#[path = "scenarios_guardian_reconsideration.rs"]
mod guardian_reconsideration;

#[path = "scenarios_guardian_orchestrator_connector.rs"]
mod guardian_orchestrator_connector;

#[path = "scenarios_guardian_conversation_history_tests.rs"]
mod guardian_conversation_history;

#[path = "scenarios_indirect_namespace_prefixes.rs"]
mod indirect_namespace_prefixes;

#[path = "scenarios_mcp_resource_messages.rs"]
mod mcp_resource_messages;

#[path = "scenarios_mcp_ema.rs"]
mod mcp_ema;

#[path = "scenarios_mcp_sharing.rs"]
mod mcp_sharing;

#[path = "scenarios_guardian_agent_messages_tests.rs"]
mod guardian_agent_messages;

#[cfg(not(target_os = "windows"))]
#[path = "scenarios_guardian_handoff.rs"]
mod guardian_handoff;

#[cfg(not(target_os = "windows"))]
#[path = "scenarios_guardian_hosted.rs"]
mod guardian_hosted;

#[path = "scenarios_guardian_heartbeat.rs"]
mod guardian_heartbeat;

#[path = "scenarios_preparation.rs"]
mod preparation;

#[path = "scenarios_content_filter.rs"]
mod content_filter;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "scenarios_credential_masking.rs"]
mod credential_masking;

#[path = "scenarios_provider_capabilities.rs"]
mod provider_capabilities;

#[path = "scenarios_web_search.rs"]
mod web_search;

#[path = "scenarios_shared_instructions.rs"]
mod shared_instructions;

#[path = "scenarios_mxc.rs"]
mod mxc;

#[path = "scenarios_tools_namespace_budget.rs"]
mod tools_namespace_budget;

#[path = "scenarios_skill_catalog_dedup.rs"]
mod skill_catalog_dedup;

#[path = "scenarios_frozen_cloud_skills.rs"]
mod frozen_cloud_skills;

#[path = "scenarios_compaction_tests.rs"]
mod compaction;

#[path = "scenarios_statusline_authoring_tests.rs"]
mod statusline_authoring;

#[path = "scenarios_budget_context.rs"]
mod budget_context;

#[path = "scenarios_world_state_prefix_tests.rs"]
mod world_state_prefix;

fn skills_extensions() -> Arc<ExtensionRegistry<Config>> {
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    install(&mut extensions, |config: &Config| SkillsExtensionConfig {
        include_instructions: config.include_skill_instructions,
        catalog_layout: config.skill_catalog_layout,
        catalog_deltas_enabled: config.features.enabled(Feature::SkillCatalogDeltas),
        omit_descriptions: config
            .features
            .enabled(codex_features::Feature::OmitSkillDescriptions),
        max_context_tokens: config.skill_max_context_tokens,
        bundled_skills_enabled: config.bundled_skills_enabled(),
        cloud_skill_enabled: config.cloud_skill_enabled,
    });
    Arc::new(extensions.build())
}

fn write_skill(path: &Path, name: &str, description: &str, body: &str) -> Result<PathBuf> {
    fs::create_dir_all(path)?;
    let skill = path.join("SKILL.md");
    fs::write(
        &skill,
        format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n"),
    )?;
    Ok(fs::canonicalize(skill)?)
}

struct ScenarioSkills {
    outline: PathBuf,
    agenda: PathBuf,
    summarize: PathBuf,
    final_check: PathBuf,
}

fn write_scenario_capabilities(home: &TempDir) -> Result<ScenarioSkills> {
    fs::write(
        home.path().join("config.toml"),
        "[features]\nplugins = true\n\n[skills.bundled]\nenabled = false\n\n[plugins.\"calendar@test\"]\nenabled = true\n\n[plugins.\"notes@test\"]\nenabled = true\n",
    )?;
    let plugin_cache = home.path().join("plugins/cache/test");
    for (name, description) in [
        ("calendar", "Prepare a team schedule"),
        ("notes", "Summarize meeting notes"),
    ] {
        let manifest = plugin_cache
            .join(name)
            .join("local/.codex-plugin/plugin.json");
        fs::create_dir_all(manifest.parent().expect("manifest parent"))?;
        fs::write(
            manifest,
            json!({ "name": name, "description": description }).to_string(),
        )?;
    }

    Ok(ScenarioSkills {
        outline: write_skill(
            &home.path().join("skills/outline"),
            "outline",
            "Draft a project outline",
            "List the goals and owners.",
        )?,
        agenda: write_skill(
            &plugin_cache.join("calendar/local/skills/agenda"),
            "agenda",
            "Plan a team agenda",
            "List meetings with dates and attendees.",
        )?,
        summarize: write_skill(
            &plugin_cache.join("notes/local/skills/summarize"),
            "summarize",
            "Summarize team notes",
            "Extract decisions and action items.",
        )?,
        final_check: write_skill(
            &home.path().join("skills/final-check"),
            "final-check",
            "Review a final brief",
            "Check that the brief has an owner for every action.",
        )?,
    })
}

fn text(value: &str) -> UserInput {
    UserInput::Text {
        text: value.to_string(),
        text_elements: Vec::new(),
    }
}

fn selected_skill(name: &str, path: &Path) -> UserInput {
    UserInput::Skill {
        name: name.to_string(),
        path: path.to_path_buf(),
    }
}

fn plugin(name: &str) -> UserInput {
    UserInput::Mention {
        name: name.to_string(),
        path: format!("plugin://{name}@test"),
    }
}

fn configure_catalog_plugin_scenario(config: &mut Config) {
    configure_scenario_catalog(config);
    config.workspace_roots = vec![config.cwd.clone()];
    let stack = &config.config_layer_stack;
    let fixture_config = stack.effective_config();
    // Keep the fixture's plugin and App policy while avoiding discovery of the real
    // $HOME/.agents/skills, which a User layer adds alongside the fixture's skills.
    config.config_layer_stack = ConfigLayerStack::new(
        vec![ConfigLayerEntry::new(
            ConfigLayerSource::System {
                file: config.codex_home.join("config.toml"),
            },
            fixture_config,
        )],
        stack.requirements().clone(),
        stack.requirements_toml().clone(),
    )
    .expect("isolated plugin scenario config")
    .with_cloud_config_binding(stack.cloud_config_binding().cloned());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gif_generation_preserves_animation_and_replays_a_still_preview() -> Result<()> {
    skip_if_no_network!(Ok(()));
    // Two one-pixel frames, red then blue, with a 200 ms frame duration.
    let gif = "R0lGODlhAQABAIEAAP8AAAAAAAAAAAAAACH/C05FVFNDQVBFMi4wAwEAAAAh+QQAFAAAACwAAAAAAQABAAAIBAABBAQAIfkEARQAAQAsAAAAAAEAAQCBAAD/AAAAAAAAAAAACAQAAQQEADs=";
    let server = start_mock_server().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/images/generations"))
        .and(wiremock::matchers::body_json(json!({
            "prompt": "A pixel alternating between red and blue.",
            "background": "opaque",
            "model": "gpt-image-2",
            "quality": "auto",
            "size": "auto",
            "output_format": "gif",
            "frame_count": 2,
            "frame_duration_ms": 200,
        })))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
            "created": 1,
            "data": [{"b64_json": gif}],
        })))
        .expect(1)
        .mount(&server)
        .await;

    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    install_image_generation_extension(
        &mut extensions,
        codex_core::test_support::auth_manager_from_auth(auth.clone()),
        |_config| None,
    );
    let image_store = Arc::new(RecordingFileAttachmentStore::default());
    let test = test_codex()
        .with_auth(auth)
        .with_extensions(Arc::new(extensions.build()))
        .with_image_store(image_store.clone())
        .with_config(|config| {
            configure_scenario_catalog(config);
            config
                .features
                .enable(Feature::ImageGenerationAnimation)
                .unwrap();
        })
        .with_model_info_override("gpt-5.4", |model| {
            model.use_responses_lite = true;
            model.input_modalities = vec![InputModality::Text, InputModality::Image];
        })
        .build_with_auto_env(&server)
        .await?;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_function_call_with_namespace(
                    "gif-generation",
                    "image_gen",
                    "imagegen",
                    &json!({
                        "prompt": "A pixel alternating between red and blue.",
                        "gif": {"frame_count": 2, "frame_duration_ms": 200},
                    })
                    .to_string(),
                ),
                ev_completed("generated"),
            ]),
            sse(vec![
                ev_assistant_message("preview", "Here is the two-frame GIF."),
                ev_completed("previewed"),
            ]),
            sse(vec![
                ev_assistant_message("timing", "Each frame lasts 200 ms."),
                ev_completed("answered"),
            ]),
        ],
    )
    .await;
    test.submit_text_turn("Generate a two-frame GIF of a pixel alternating red and blue.")
        .await?;
    test.submit_text_turn("How long does each frame last?")
        .await?;

    let uploads = image_store.uploads.lock().expect("uploads lock");
    let [animation, preview] = uploads.as_slice() else {
        panic!("expected an animated artifact and a separate model preview");
    };
    let UploadContent::Image {
        data: animation_data,
        ..
    } = &animation.content
    else {
        panic!("expected animation image upload");
    };
    let UploadContent::Image {
        data: preview_data, ..
    } = &preview.content
    else {
        panic!("expected preview image upload");
    };
    assert_eq!(*animation_data, BASE64_STANDARD.decode(gif)?);
    assert_eq!(image::guess_format(preview_data)?, image::ImageFormat::Png);
    assert_eq!(
        image::load_from_memory(preview_data)?
            .to_rgba8()
            .get_pixel(0, 0)
            .0,
        [255, 0, 0, 255]
    );
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "GIF generation exposes animation controls and guidance, preserves the animated artifact, and replays a still preview through a follow-up turn.",
        &requests,
        &ContextSnapshotOptions::default()
            .rewrite_known_segments()
            .include_request_settings(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admitted_prompt_id_reaches_responses() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mut builder = test_codex().with_config(|config| {
        configure_scenario_catalog(config);
        config.include_environment_context = false;
    });
    let test = builder.build_with_auto_env(&server).await?;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_completed("first")]),
            sse(vec![ev_completed("second")]),
        ],
    )
    .await;
    for _ in 0..2 {
        let request = TurnInputRequest::user_input(vec![text("Repeat this input.")]);
        let codex_core::TurnInputSubmission::Started {
            user_item_uuid: Some(id),
            ..
        } = test.codex.start_or_steer_turn(request).await?
        else {
            anyhow::bail!("expected a new turn with a user item ID");
        };
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::ItemCompleted(event)
                if matches!(&event.item, TurnItem::UserMessage(user) if user.id == id.to_string()))
        })
        .await;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
    }

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let prompt_ids = |request: &core_test_support::responses::ResponsesRequest| {
        request
            .inputs_of_type("message")
            .into_iter()
            .filter(|item| {
                item["role"] == "user" && item["content"][0]["text"] == "Repeat this input."
            })
            .map(|item| item["id"].as_str().expect("prompt ID").to_owned())
            .collect::<Vec<_>>()
    };
    let ids = prompt_ids(&requests[1]);
    assert_eq!(ids.len(), 2);
    assert_eq!(prompt_ids(&requests[0]), ids[..1]);
    assert_ne!(ids[0], ids[1]);
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "Two identical user prompts reach Responses on successive turns.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    Ok(())
}

#[test_case::test_case(false; "messages")]
#[test_case::test_case(true; "tool_outputs")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn additional_context_tool_outputs(tool_outputs: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let configure = move |config: &mut Config| {
        configure_scenario_catalog(config);
        config.include_environment_context = false;
        if !tool_outputs {
            config
                .features
                .disable(Feature::UntrustedAsToolOutput)
                .expect("test config should allow feature update");
        }
    };
    let mut test = test_codex()
        .with_config(configure)
        .build_with_auto_env(&server)
        .await?;
    let mock = mount_sse_sequence(
        &server,
        (0..4)
            .map(|index| sse(vec![ev_completed(&format!("response-{index}"))]))
            .collect(),
    )
    .await;

    for (index, (prompt, name, value)) in [
        (
            "Summarize the selected document.",
            Some("browser"),
            "The launch is on Monday.",
        ),
        (
            "The same document is now open in the editor.",
            Some("editor"),
            "The launch is on Monday.",
        ),
        (
            "Check the date again.",
            Some("editor"),
            "The launch is on Monday.",
        ),
        (
            "Summarize the updated document.",
            None,
            "The launch is on Tuesday.",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        if index == 2 {
            // The unchanged submission must use the baseline restored from the rollout.
            test = test_codex()
                .with_config(configure)
                .restart_with_auto_env(&server, &test)
                .await?;
        }
        test.codex
            .start_or_steer_turn(
                TurnInputRequest::user_input(vec![text(prompt)]).with_additional_context(
                    std::collections::BTreeMap::from([
                        (
                            "selection".to_owned(),
                            AdditionalContextEntry {
                                value: value.to_owned(),
                                kind: AdditionalContextKind::Untrusted,
                                name: name.map(str::to_owned),
                            },
                        ),
                        (
                            "application".to_owned(),
                            AdditionalContextEntry::new(
                                "Keep the answer brief.".to_owned(),
                                AdditionalContextKind::Application,
                            ),
                        ),
                    ]),
                ),
            )
            .await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
    }
    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    if tool_outputs {
        assert_eq!(
            requests
                .iter()
                .map(|request| request.inputs_of_type("function_call_output").len())
                .collect::<Vec<_>>(),
            vec![1, 2, 2, 3]
        );
        assert_eq!(requests[3].message_input_texts("user").len(), 4);
        let input = requests[0].input();
        let context_index = input
            .iter()
            .position(|item| item["type"] == "function_call_output")
            .expect("context output");
        let user_index = input
            .iter()
            .position(|item| item["role"] == "user")
            .expect("user message");
        assert!(context_index < user_index);
    } else {
        assert!(
            requests
                .iter()
                .all(|request| request.inputs_of_type("function_call_output").is_empty())
        );
        assert_eq!(
            requests
                .iter()
                .map(|request| request.message_input_texts("user").len())
                .collect::<Vec<_>>(),
            vec![2, 3, 4, 6]
        );
    }
    insta::assert_snapshot!(
        if tool_outputs {
            "additional_context_tool_outputs"
        } else {
            "additional_context_legacy_messages"
        },
        context_snapshot::format_request_history_snapshot(
            "Named context changes are appended before the user; unchanged values are deduplicated.",
            &requests,
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heartbeat_compaction_after_answered_user_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(|config| {
            configure_scenario_catalog(config);
            config.model_auto_compact_token_limit = Some(2000);
            config.update_plan_enabled = true;
        })
        .build_with_auto_env(&server)
        .await?;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("reply", "Wednesday's report is ready."),
                ev_completed_with_tokens("answered", /*total_tokens*/ 80),
            ]),
            sse(vec![
                core_test_support::responses::ev_function_call(
                    "plan",
                    "update_plan",
                    r#"{"plan":[{"step":"Check updates","status":"in_progress"}]}"#,
                ),
                ev_completed_with_tokens("heartbeat", /*total_tokens*/ 3000),
            ]),
            sse(vec![
                json!({
                    "type": "response.output_item.done",
                    "item": {"type": "compaction", "encrypted_content": "CHECKPOINT"}
                }),
                ev_completed("compact"),
            ]),
            sse(vec![ev_completed("continued")]),
        ],
    )
    .await;

    test.submit_turn("Where is Wednesday's report?").await?;
    let context = std::collections::BTreeMap::from([
        (
            "automation_run".to_owned(),
            AdditionalContextEntry::new(
                "<heartbeat>Prepare Monday's report.</heartbeat>".to_owned(),
                AdditionalContextKind::Untrusted,
            ),
        ),
        (
            "heartbeat_instructions".to_owned(),
            AdditionalContextEntry::new(
                "Run the scheduled heartbeat.".to_owned(),
                AdditionalContextKind::Application,
            ),
        ),
    ]);
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(Vec::new())
                .with_additional_context(context)
                .on_start(codex_core::TurnStartOptions {
                    turn_trigger: Some("automation_heartbeat_scheduled".to_owned()),
                    ..Default::default()
                }),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "A context-only heartbeat compacts mid-turn after an answered user question.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    Ok(())
}

// The shared MCP scenario is compiled only on non-Windows hosts.
#[cfg(not(target_os = "windows"))]
#[test_case::test_case("PreToolUse"; "pre_tool_use")]
#[test_case::test_case("PostToolUse"; "post_tool_use")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hook_failure_blocks_tool_execution(event: &'static str) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "requires a Windows test_stdio_server in the Wine-exec environment"
    );
    let requests =
        super::hooks_mcp::failed_mcp_hook_scenario(event, "block", "unavailable-scanner").await?;
    let (name, description) = if event == "PreToolUse" {
        (
            "hook_failure_blocks_tool_execution",
            "A required PreToolUse check fails; onFailure:block rejects the tool call and reports the failure to the model.",
        )
    } else {
        (
            "hook_failure_blocks_tool_result",
            "A required PostToolUse check fails; onFailure:block withholds the completed tool's result and reports the failure to the model.",
        )
    };
    insta::assert_snapshot!(
        name,
        context_snapshot::format_request_history_snapshot(
            description,
            &requests,
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

#[cfg(not(target_os = "windows"))]
#[tokio::test]
async fn hook_failure_blocks_completion_until_recovery() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("draft", "initial draft"),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_assistant_message("final", "reviewed draft"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let test = test_codex()
        .with_pre_build_hook(|home| {
            super::hooks::write_stop_hook(home, &["failed check"], Some("block"))
                .expect("write failing stop hook");
        })
        .with_config(core_test_support::hooks::trust_discovered_hooks)
        // Command hooks execute on the host and need a host-native working directory.
        .build(&server)
        .await?;
    test.submit_turn("write a draft").await?;
    let requests = responses.requests();
    assert_eq!(requests.len(), 2);
    let mut bodies = requests
        .iter()
        .map(core_test_support::responses::ResponsesRequest::body_json)
        .collect::<Vec<_>>();
    for body in &mut bodies {
        // Normalize the hook run's temporary path before snapshot truncation and hashing.
        body["input"] = serde_json::from_str(&body["input"].to_string().replace(
            test.codex_home_path().to_string_lossy().as_ref(),
            "<CODEX_HOME>",
        ))?;
    }
    let entries = bodies.iter().map(SnapshotEntry::body).collect::<Vec<_>>();
    insta::assert_snapshot!(
        "hook_failure_blocks_completion_until_recovery",
        context_snapshot::format_context_snapshot(
            "A Stop hook fails once with onFailure:block; completion resumes only after a subsequent hook run succeeds.",
            &entries,
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persistent_cost_budget_includes_native_workers_and_renews() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = super::current_time_reminder::with_sleep_clock(test_codex())
        .with_config(|config| {
            configure_scenario_catalog(config);
            config
                .features
                .enable(Feature::Collab)
                .expect("enable agents");
            config
                .features
                .enable(Feature::MultiAgentV2)
                .expect("enable native V2");
            config.model_reasoning_effort = None;
            let model = config
                .model_catalog
                .as_mut()
                .expect("catalog")
                .models
                .iter_mut()
                .find(|model| Some(&model.slug) == config.model.as_ref())
                .expect("test model");
            model.default_reasoning_level = Some(ReasoningEffort::Persistent);
            model.tool_mode = Some(ToolMode::Direct);
            let messages = model.model_messages.get_or_insert_default();
            messages.persistent_instructions = Some("Check the balance.".into());
            messages.persistent_cost_budget = Some(
                serde_json::from_value(json!({
                    "initial_budget": 100_000,
                    "cost_per_second": 0.5,
                    "cost_per_prefill_token": 0.1,
                    "cost_per_decode_token": 0.2,
                    "refresh_interval_seconds": 43_200,
                }))
                .expect("cost budget"),
            );
        })
        .build_with_auto_env(&server)
        .await?;
    let mut root = ev_completed_with_tokens("root", /*total_tokens*/ 1_010);
    root["response"]["usage"]["input_tokens"] = json!(1_000);
    root["response"]["usage"]["output_tokens"] = json!(10);
    let mut worker = ev_completed_with_tokens("worker", /*total_tokens*/ 90);
    worker["response"]["usage"]["input_tokens"] = json!(40);
    worker["response"]["usage"]["output_tokens"] = json!(50);
    let mut check = ev_completed_with_tokens("check", /*total_tokens*/ 100);
    check["response"]["usage"]["input_tokens_details"] = json!({"cached_tokens": 25});
    let sleep = |id: &str, seconds: u64, usage| {
        let args = json!({"duration_ms": seconds * 1000});
        sse(vec![
            ev_function_call_with_namespace(id, "clock", "sleep", &args.to_string()),
            usage,
        ])
    };
    let requests = mount_sse_sequence(
        &server,
        vec![
            sleep("root", /*seconds*/ 60, root),
            sse(vec![
                ev_function_call_with_namespace(
                    "spawn",
                    "collaboration",
                    "spawn_agent",
                    r#"{"task_name":"worker","fork_turns":"none","message":"Check the report."}"#,
                ),
                ev_function_call_with_namespace("wait", "collaboration", "wait_agent", "{}"),
                ev_completed("spawn"),
            ]),
            sleep("worker", /*seconds*/ 60, worker),
            sse(vec![ev_assistant_message("report", "Done."), check]),
            sleep("renew", 43_200 - 120, ev_completed("renew")),
            sse(vec![ev_completed("done")]),
            sse(vec![ev_completed("late")]),
        ],
    )
    .await;
    let mut children = test.thread_manager.subscribe_thread_created();
    test.submit_text_turn(
        "Wait a minute, delegate the report check, then wait until twelve hours have elapsed.",
    )
    .await?;
    // A delayed assignment from an older root turn must not pick up the latest balance.
    let worker_id = children.recv().await?;
    let worker = test.thread_manager.get_thread(worker_id).await?;
    wait_for_event(&worker, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    let late = TurnInputRequest::user_input(vec![text("Finish the earlier task.")]).on_start(
        codex_core::TurnStartOptions {
            parent_turn_id: Some("previous-parent".into()),
            root_turn_id: Some("previous-root".into()),
            ..Default::default()
        },
    );
    worker.start_or_steer_turn(late).await?;
    wait_for_event(&worker, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    let mut requests = requests.requests();
    let root_id = test.session_configured.thread_id.to_string();
    requests
        .sort_by_key(|request| request.header("thread-id").as_deref() != Some(root_id.as_str()));
    // Two minutes cost 60 for time, 12 for 60 decoded tokens and 7.5 for 75 uncached input tokens.
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "Root and worker share one balance and each gets a free opening prompt. The root renews after twelve hours.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ), @r#"
    Scenario: Root and worker share one balance and each gets a free opening prompt. The root renews after twelve hours.

    ## Window 1
    -- request 1 (turn) --
    00:message/developer:
        <MODEL_INSTRUCTIONS>
    01:message/developer[3]:
        [01] <PERMISSIONS_INSTRUCTIONS>
        [02] <persistent_mode>
            Check the balance.
            </persistent_mode>
        [03] <tools>
            Deferred tool namespaces:
            - message_user: Ask the user questions.
            </tools>
    02:message/developer:
        <MULTI_AGENT_ROLE>
    03:message/developer:
        <MULTI_AGENT_MODE>
    04:message/user:
        Wait a minute, delegate the report check, then wait until twelve hours have elapsed.
    05:message/developer[2]:
        [01] <current_time_reminder>It is 2026-06-17 17:34:15 UTC.</current_time_reminder>
        [02] <budget_reminder>100000.000 cost units remaining in budget.</budget_reminder>
    -- request 2 (turn) --
    06:function_call/clock.sleep:{"duration_ms":60000}
    07:function_call_output:Wall time: <DURATION> seconds
        Sleep completed.
    08:message/developer[2]:
        [01] <current_time_reminder>It is 2026-06-17 17:35:15 UTC.</current_time_reminder>
        [02] <budget_reminder>99968.000 cost units remaining in budget.</budget_reminder>
    -- request 3 (turn) --
    09:function_call/collaboration.spawn_agent:{"fork_turns":"none","message":"Check the report.","task_name":"worker"}
    10:function_call/collaboration.wait_agent:{}
    11:function_call_output:{"task_name":"/root/worker"}
    12:function_call_output:{"message":"Wait completed.","timed_out":false}
    13:agent_message
    14:message/developer[2]:
        [01] <current_time_reminder>It is 2026-06-17 17:36:15 UTC.</current_time_reminder>
        [02] <budget_reminder>99920.500 cost units remaining in budget.</budget_reminder>
    -- request 4 (turn) --
    15:function_call/clock.sleep:{"duration_ms":43080000}
    16:function_call_output:Wall time: <DURATION> seconds
        Sleep completed.
    17:message/developer[2]:
        [01] <current_time_reminder>It is 2026-06-18 05:34:15 UTC.</current_time_reminder>
        [02] <budget_reminder>100000.000 cost units remaining in budget.</budget_reminder>

    ## Window 2 (after request 4: input diverged at item 02, settings changed (tools))
    -- request 5 (turn) --
    00:message/developer:
        <MODEL_INSTRUCTIONS>
    01:message/developer[3]:
        [01] <PERMISSIONS_INSTRUCTIONS>
        [02] <persistent_mode>
            Check the balance.
            </persistent_mode>
        [03] <tools>
            Deferred tool namespaces:
            - message_user: Ask the user questions.
            </tools>
    02:message/developer:
        <MULTI_AGENT_ROLE>
    03:message/developer:
        <MULTI_AGENT_MODE>
    04:agent_message
    05:message/developer[2]:
        [01] <current_time_reminder>It is 2026-06-17 17:35:15 UTC.</current_time_reminder>
        [02] <budget_reminder>99968.000 cost units remaining in budget.</budget_reminder>
    -- request 6 (turn) --
    06:function_call/clock.sleep:{"duration_ms":60000}
    07:function_call_output:Wall time: <DURATION> seconds
        Sleep completed.
    08:message/developer[2]:
        [01] <current_time_reminder>It is 2026-06-17 17:36:15 UTC.</current_time_reminder>
        [02] <budget_reminder>99928.000 cost units remaining in budget.</budget_reminder>
    -- request 7 (turn) --
    09:message/assistant:
        Done.
    10:message/user:
        Finish the earlier task.
    11:message/developer:
        <current_time_reminder>It is 2026-06-18 05:34:15 UTC.</current_time_reminder>
    "#);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persistent_deadline_refreshes_only_on_new_turns() -> Result<()> {
    use codex_protocol::openai_models::PersistentTurnBudget;

    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_function_call_with_namespace("check-time", "clock", "curr_time", "{}"),
                ev_completed("check"),
            ]),
            sse(vec![
                ev_assistant_message("first", "Verified."),
                ev_completed("first-turn"),
            ]),
            sse(vec![ev_completed("second-turn")]),
        ],
    )
    .await;
    let test = super::current_time_reminder::test_codex_with_advancing_clock()
        .with_config(|config| {
            configure_scenario_catalog(config);
            config.model_reasoning_effort = Some(ReasoningEffort::Persistent);
        })
        .with_model_info_override("gpt-6-astra", |model| {
            model.tool_mode = Some(ToolMode::Direct);
            let messages = model.model_messages.get_or_insert_default();
            messages.persistent_instructions = Some("Use the report as the reference.".into());
            messages.persistent_turn_budget = Some(PersistentTurnBudget {
                instructions: "Cross-check the figures.".into(),
                deadline_template: "Finish by {{ deadline }}.".into(),
                budget_seconds: 3600,
                refresh_interval_seconds: None,
            });
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("Verify the report.").await?;
    test.submit_text_turn("Verify the revised report.").await?;

    let requests = responses.requests();
    assert_eq!(requests[0].body_json()["reasoning"]["effort"], "disabled");
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "Persistent keeps standing guidance across turns and renews the deadline only for a new turn.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    Ok(())
}

async fn unattended_persistent_requests(
    refresh_interval_seconds: Option<u32>,
) -> Result<Vec<core_test_support::responses::ResponsesRequest>> {
    use codex_protocol::openai_models::PersistentTurnBudget;

    let server = start_mock_server().await;
    let sleep = |id: &str, seconds: u64| {
        let args = json!({ "duration_ms": seconds * 1000 });
        sse(vec![
            ev_function_call_with_namespace(id, "clock", "sleep", &args.to_string()),
            ev_completed(id),
        ])
    };
    let responses = mount_sse_sequence(
        &server,
        vec![
            sleep("almost-halfway", 12 * 3600 - 1),
            // The deadline must still refresh one second after an ordinary time reminder.
            sleep("first-renewal", 1),
            sleep("second-renewal", 12 * 3600),
            sse(vec![
                ev_assistant_message("done", "The full day has elapsed."),
                ev_completed("first-turn"),
            ]),
            sse(vec![ev_completed("second-turn")]),
        ],
    )
    .await;
    let test = super::current_time_reminder::with_sleep_clock(test_codex())
        .with_config(|config| {
            configure_scenario_catalog(config);
            config.model_reasoning_effort = Some(ReasoningEffort::Persistent);
        })
        .with_model_info_override("gpt-6-astra", move |model| {
            model.tool_mode = Some(ToolMode::Direct);
            let messages = model.model_messages.get_or_insert_default();
            messages.persistent_instructions = Some("Track the requested duration.".into());
            messages.persistent_turn_budget = Some(PersistentTurnBudget {
                instructions: "Check the clock before reporting completion.".into(),
                deadline_template: "Finish by {{ deadline }}.".into(),
                budget_seconds: 86_400,
                refresh_interval_seconds,
            });
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("Wait a full day and tell me when it has elapsed.")
        .await?;
    test.submit_text_turn("When did the wait finish?").await?;
    Ok(responses.requests())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persistent_deadline_refreshes_during_an_unattended_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let requests = unattended_persistent_requests(Some(43_200)).await?;
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "Persistent renews the deadline at 12 and 24 hours without user input. The next turn starts its own budget at the same clock time.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persistent_deadline_honors_custom_and_disabled_intervals() -> Result<()> {
    skip_if_no_network!(Ok(()));
    for (interval, expected) in [
        // The first sleep skips several intervals. Renew once at wake, then wait a full
        // interval from that reading even though the next request crosses the 12h mark.
        (
            Some(3600),
            vec![
                "2026-06-18 17:34:15",
                "2026-06-19 05:34:14",
                "2026-06-19 17:34:15",
            ],
        ),
        (None, vec!["2026-06-18 17:34:15"]),
    ] {
        let requests = unattended_persistent_requests(interval).await?;
        assert_eq!(
            super::current_time_reminder::persistent_deadlines(&requests[3]),
            expected
        );
    }
    Ok(())
}

#[tokio::test]
async fn cached_stdio_stays_dormant_in_a_new_chat_until_first_use() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "requires a Windows test_stdio_server binary");
    let requests = super::mcp_tool_cache::cached_stdio_first_use_scenario().await?;
    let entries = requests.iter().map(SnapshotEntry::body).collect::<Vec<_>>();
    insta::assert_snapshot!(context_snapshot::format_context_snapshot(
        "A new chat uses a cached MCP catalog for unrelated work, then calls echo. The live server updates the tool definitions and marks cwd as app-only.",
        &entries,
        &ContextSnapshotOptions::default()
            .rewrite_known_segments()
            .include_request_settings(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn realtime_attachment_replacement_preserves_handoff_context() -> Result<()> {
    let requests = super::realtime_attachment::attachment_replacement_scenario().await?;
    insta::assert_snapshot!(
        "realtime_attachment_replacement",
        context_snapshot::format_request_history_snapshot(
            "A replacement fences an older pending connection and stale stops; only the selected call starts a Codex handoff.",
            &requests,
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

/// Expiring files change request copies while canonical history retains the original references.
/// A shared barrier requires the three distinct file IDs to resolve concurrently on each request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_images_are_rechecked_without_rewriting_history() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let image_store = Arc::new(RecordingFileAttachmentStore {
        resolve_barrier: Some(Arc::new(tokio::sync::Barrier::new(/*n*/ 3))),
        ..Default::default()
    });
    let test = test_codex()
        .with_model("gpt-6-astra")
        .with_image_store(image_store.clone())
        .with_config(configure_scenario_catalog)
        .build_with_auto_env(&server)
        .await?;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("first", "The images are available."),
                ev_completed("first"),
            ]),
            sse(vec![
                ev_assistant_message("second", "Some images are no longer available."),
                ev_completed("second"),
            ]),
        ],
    )
    .await;
    let file_ids = [
        "file_expiring",
        "file_available",
        "file_expiring",
        "file_backend_error",
    ];
    let mut input = vec![text("Compare these images.")];
    input.extend(file_ids.map(|file_id| UserInput::Image {
        image: ImageReference::File {
            file_id: file_id.to_string(),
        },
        detail: Some(ImageDetail::High),
    }));
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(input))
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(
        *image_store.resolves.lock().expect("resolves lock"),
        HashMap::from([
            ("file_expiring".to_string(), 1),
            ("file_available".to_string(), 1),
            ("file_backend_error".to_string(), 1),
        ])
    );

    image_store
        .resolve_errors
        .lock()
        .expect("resolve errors lock")
        .extend([
            (
                "file_expiring".to_string(),
                AttachmentStoreErrorKind::NotFound,
            ),
            (
                "file_backend_error".to_string(),
                AttachmentStoreErrorKind::Backend,
            ),
        ]);
    test.submit_text_turn("Compare them again.").await?;
    assert_eq!(
        *image_store.resolves.lock().expect("resolves lock"),
        HashMap::from([
            ("file_expiring".to_string(), 2),
            ("file_available".to_string(), 2),
            ("file_backend_error".to_string(), 2),
        ])
    );
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]
            .body_json()
            .to_string()
            .contains("file_expiring")
    );
    let unavailable_parts = requests[1]
        .input()
        .into_iter()
        .filter_map(|item| {
            item["internal_chat_message_metadata_passthrough"]["content_item_kinds"]
                .as_array()
                .cloned()
        })
        .flatten()
        .filter(|kind| kind == "images.unavailable")
        .count();
    assert_eq!(unavailable_parts, 2);
    assert!(requests[1].body_contains_text("[image unavailable]"));
    assert!(
        !requests[1]
            .body_json()
            .to_string()
            .contains("file_expiring")
    );
    assert!(
        requests[1]
            .body_json()
            .to_string()
            .contains("file_backend_error")
    );
    assert!(
        requests[1]
            .body_json()
            .to_string()
            .contains("file_available")
    );

    let recorded_images = test
        .codex
        .load_history(/*include_archived*/ false)
        .await?
        .items
        .into_iter()
        .filter_map(|item| match item {
            RolloutItem::ResponseItem(envelope) => match envelope.item {
                ResponseItem::Message { content, .. } => Some(content),
                _ => None,
            },
            _ => None,
        })
        .flatten()
        .filter(|content| matches!(content, ContentItem::InputImage { .. }))
        .collect::<Vec<_>>();
    assert_eq!(
        recorded_images,
        file_ids.map(|file_id| ContentItem::InputImage {
            image: ImageReference::File {
                file_id: file_id.to_string()
            },
            detail: Some(ImageDetail::High),
        })
    );
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "Available file references pass through. A later request replaces missing files, preserves references on backend errors, rechecks each distinct ID once, and keeps canonical history intact.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_mode_forwards_mixed_mcp_content() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "requires a Windows test_stdio_server binary");
    let server = start_mock_server().await;
    let (_test, response) = super::code_mode::run_code_mode_turn_with_rmcp_model(
        &server,
        "Show the caption and image from the MCP image tool.",
        r#"const result = await tools.mcp__rmcp__image_scenario({scenario: "text_then_image", caption: "sample"});
content(result.content);"#,
        "gpt-5.5",
    )
    .await?;
    let output = response.single_request().custom_tool_call_output("call-1");
    assert_eq!(output["output"][1]["text"], "sample");
    assert_eq!(output["output"][2]["type"], "input_image");
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "Code Mode forwards MCP text and image blocks to the model in their original order.",
        &core_test_support::responses::received_responses_requests(&server).await,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_mode_mcp_schema_limits_preserve_explicit_overrides() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let requests = super::code_mode::mcp_schema_max_bytes_scenario().await?;
    insta::assert_snapshot!(
        "code_mode_mcp_schema_limits",
        context_snapshot::format_request_history_snapshot(
            "Code Mode exposes explicit MCP schema limits in its prompt and runtime tool catalog.",
            &requests,
            &ContextSnapshotOptions::default()
                .rewrite_known_segments()
                .include_request_settings(),
        )
    );
    Ok(())
}

#[test_case::test_case(ToolMode::Direct; "direct")]
#[test_case::test_case(ToolMode::CodeModeOnly; "code_mode")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_tool_discovery_in_same_turn(tool_mode: ToolMode) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "requires a Windows test_stdio_server binary");
    let requests = super::rmcp_client::mcp_tool_discovery_scenario(
        tool_mode, /*invalidation*/ None, /*enabled*/ true,
    )
    .await?;
    let mut bodies = requests
        .iter()
        .map(core_test_support::responses::ResponsesRequest::body_json)
        .collect::<Vec<_>>();
    // Cargo and Bazel can serialize embedded JSON in different key orders.
    // Normalize each output text before snapshot truncation and hashing.
    for body in &mut bodies {
        for item in body["input"].as_array_mut().expect("request input") {
            if item["type"] != "function_call_output" && item["type"] != "custom_tool_call_output" {
                continue;
            }
            let parts = match &mut item["output"] {
                serde_json::Value::Array(parts) => parts
                    .iter_mut()
                    .map(|part| &mut part["text"])
                    .collect::<Vec<_>>(),
                output => vec![output],
            };
            for part in parts {
                let text = part.as_str().expect("text output");
                let mut normalized = context_snapshot::normalize_json_lines(text);
                if text.ends_with('\n') {
                    normalized.push('\n');
                }
                *part = normalized.into();
            }
        }
    }
    let entries = bodies.iter().map(SnapshotEntry::body).collect::<Vec<_>>();
    insta::assert_snapshot!(
        format!("mcp_tool_discovery_{tool_mode:?}"),
        context_snapshot::format_context_snapshot(
            "An MCP discovery call announces a new tool, which is called in the same turn.",
            &entries,
            &ContextSnapshotOptions::default()
                .rewrite_known_segments()
                .include_request_settings(),
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_asks_an_async_question_and_receives_the_answer_while_working() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let question = "Who should receive the launch update?";
    let parameters = json!({
        "type": "object",
        "properties": {
            "questions": {
                "type": "array",
                "description": "Catalog questions to ask while continuing work.",
                "items": {
                    "type": "object",
                    "properties": {
                        "title": {"type": "string", "description": "Catalog question title."},
                        "options": {"type": "array", "items": {"type": "string"}}
                    },
                    "required": ["title"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["questions"],
        "additionalProperties": false
    });
    let catalog_parameters = parameters.to_string();
    let (release_continuation, continuation_gate) = oneshot::channel();
    let mut working_message = ev_assistant_message("working", "I drafted a short launch update.");
    working_message["item"]["phase"] = json!("commentary");
    let (streaming, _completions) = start_streaming_sse_server(vec![
        vec![StreamingSseChunk {
            gate: None,
            body: sse(vec![
                ev_response_created("search-response"),
                ev_tool_search_call("discover-question", &json!({"query": "request user input async"})),
                ev_completed("search-response"),
            ]),
        }],
        vec![StreamingSseChunk {
            gate: None,
            body: sse(vec![
                ev_response_created("question-response"),
                ev_function_call_with_namespace(
                    "audience-question",
                    "message_user",
                    "request_user_input_async",
                    &json!({"questions": [{"title": question, "options": ["Internal team", "Customers"]}]}).to_string(),
                ),
                ev_completed("question-response"),
            ]),
        }],
        vec![
            StreamingSseChunk {
                gate: None,
                body: sse(vec![ev_response_created("working-response"), working_message]),
            },
            StreamingSseChunk {
                gate: Some(continuation_gate),
                body: sse(vec![ev_completed("working-response")]),
            },
        ],
        vec![StreamingSseChunk {
            gate: None,
            body: sse(vec![
                ev_response_created("answered-response"),
                ev_assistant_message("answered", "Here is the launch update for customers."),
                ev_completed("answered-response"),
            ]),
        }],
        vec![StreamingSseChunk {
            gate: None,
            body: sse(vec![
                ev_response_created("follow-up-response"),
                ev_assistant_message("follow-up", "The email subject is: Launch update."),
                ev_completed("follow-up-response"),
            ]),
        }],
    ])
    .await;
    let config_server = start_mock_server().await;
    let base_url = format!("{}/v1", streaming.uri());
    let test = test_codex()
        .with_model("gpt-6-astra")
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            configure_scenario_catalog(config);
            let model = config
                .model_catalog
                .as_mut()
                .expect("scenario model catalog")
                .models
                .iter_mut()
                .find(|model| model.slug == "gpt-6-astra")
                .expect("Astra model");
            model.deferred_message_user_tools = true;
            model
                .model_messages
                .as_mut()
                .expect("model messages")
                .tools
                .get_or_insert_with(Default::default)
                .send_user_message_async = Some(ToolMessage {
                parameters: Some(catalog_parameters.into()),
                ..Default::default()
            });
            config.model_provider.base_url = Some(base_url);
            // The gated mock records raw request bodies for the shared snapshot renderer.
            config
                .features
                .disable(Feature::EnableRequestCompression)
                .expect("disable compression for the gated mock");
        })
        .build_with_auto_env(&config_server)
        .await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Draft a short launch update. Ask me who it is for and keep working while I answer.",
        )]))
        .await?;
    let turn_id = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnStarted(event) => Some(event.turn_id.clone()),
        _ => None,
    })
    .await;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::ItemCompleted(event)
            if matches!(&event.item, TurnItem::AgentMessage(message)
                if message.delivery == Some(AgentMessageDelivery::Async)))
    })
    .await;
    tokio::time::timeout(
        Duration::from_secs(/*secs*/ 10),
        streaming.wait_for_request_count(/*count*/ 3),
    )
    .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::ItemCompleted(event)
            if matches!(&event.item, TurnItem::AgentMessage(message) if message.id == "working"))
    })
    .await;

    let question_id = json!(["request_user_input_async", "audience-question", 0]).to_string();
    let answer = AnsweredQuestion::new(&question_id, question, "Customers")
        .render()
        .expect_text();
    test.codex
        .steer_turn(TurnInputRequest::user_input(vec![text(&answer)]), turn_id)
        .await?;
    release_continuation.send(()).expect("release continuation");
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.submit_turn("Now give it an email subject.").await?;

    let requests = streaming
        .requests()
        .await
        .iter()
        .map(|body| serde_json::from_slice(body))
        .collect::<serde_json::Result<Vec<serde_json::Value>>>()?;
    assert!(
        requests[0]["input"][0]["tools"]
            .as_array()
            .expect("initial Responses Lite tools")
            .iter()
            .all(|tool| tool["name"] != "message_user")
    );
    let discovered = requests[1]["input"]
        .as_array()
        .expect("search continuation input")
        .iter()
        .find(|item| item["type"] == "tool_search_output" && item["call_id"] == "discover-question")
        .expect("discovered async question tool");
    let tool = core_test_support::responses::namespace_child_tool(
        discovered,
        "message_user",
        "request_user_input_async",
    )
    .expect("async question definition");
    assert_eq!(tool["parameters"], parameters);
    let entries = requests.iter().map(SnapshotEntry::body).collect::<Vec<_>>();
    insta::assert_snapshot!(
        "astra_async_question_and_answer",
        context_snapshot::format_context_snapshot(
            "Astra uses the catalog question schema to ask who a launch update is for, keeps working, and receives the user's answer in the active turn.",
            &entries,
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_switches_environments_for_the_rest_of_the_active_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_function_call_with_namespace(
                    "pause-for-switch",
                    "functions",
                    "request_user_input",
                    &json!({"questions": [{
                        "id": "continue", "header": "Continue", "question": "Continue in the other workspace?",
                        "options": [
                            {"label": "Yes", "description": "Continue working."},
                            {"label": "No", "description": "Stop working."}
                        ]
                    }]}).to_string(),
                ),
                ev_completed("first-step"),
            ]),
            sse(vec![
                ev_assistant_message("active-turn", "I continued in the other workspace."),
                ev_completed("second-step"),
            ]),
            sse(vec![
                ev_assistant_message("next-turn", "I am back in the original workspace."),
                ev_completed("next-turn"),
            ]),
            sse(vec![ev_completed("reordered")]),
        ],
    )
    .await;
    let test = test_codex()
        .with_model("gpt-6-astra")
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(|config| {
            configure_scenario_catalog(config);
            config.workspace_roots = vec![config.cwd.clone()];
            config
                .features
                .enable(Feature::DefaultModeRequestUserInput)
                .expect("enable request_user_input");
            config
                .features
                .enable(Feature::PerEnvironmentContext)
                .expect("enable per-environment context");
        })
        .build_with_auto_env(&server)
        .await?;
    let executor = ExecServerProcess::start().await?;
    let first_workspace = TempDir::new()?;
    test.thread_manager
        .environment_manager()
        .upsert_environment(
            "environment-a".to_string(),
            executor.websocket_url.clone(),
            /*connect_timeout*/ None,
        )?;
    let mut first = test.executor_environment().selection().clone();
    first.environment_id = "environment-a".to_string();
    first.cwd = PathUri::from_host_native_path(first_workspace.path())?;
    first.workspace_roots = vec![first.cwd.clone()];
    let mut first_config = environment_config_for_selection(&test.config, &first);
    first_config.permission_profile =
        PermissionProfileSnapshot::legacy(PermissionProfile::read_only());
    first.config = EnvironmentConfigState::Ready(first_config);

    let mut original = test.executor_environment().selection().clone();
    let mut original_config = environment_config_for_selection(&test.config, &original);
    original_config.permission_profile =
        PermissionProfileSnapshot::legacy(PermissionProfile::workspace_write_with(
            &[],
            NetworkSandboxPolicy::Enabled,
            /*exclude_tmpdir_env_var*/ true,
            /*exclude_slash_tmp*/ true,
        ));
    original.config = EnvironmentConfigState::Ready(original_config);
    let mut other = original.clone();
    other.cwd = original.cwd.join("other-workspace")?;
    other.workspace_roots = vec![other.cwd.clone()];
    let mut other_config = environment_config_for_selection(&test.config, &other);
    other_config.permission_profile =
        PermissionProfileSnapshot::legacy(PermissionProfile::read_only());
    other.config = EnvironmentConfigState::Ready(other_config);
    test.fs()
        .create_directory(
            &other.cwd,
            CreateDirectoryOptions {
                recursive: false,
                follow_symlinks: true,
            },
            /*sandbox*/ None,
        )
        .await?;

    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![text(
                "Ask before continuing in the other workspace.",
            )])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(
                    TurnEnvironmentSelections::new(
                        test.config.cwd.clone(),
                        vec![first.clone(), original.clone()],
                    )
                    .into_requests(),
                ),
                ..Default::default()
            }),
        )
        .await?;
    let request = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::RequestUserInput(request) => Some(request.clone()),
        _ => None,
    })
    .await;
    let (reply, outcome) = oneshot::channel();
    test.codex
        .submit(Op::TurnSettings {
            turn_id: request.turn_id.clone(),
            update: TurnSettingsUpdate {
                environments: Some(vec![first.clone().into_request(), other.into_request()]),
                ..Default::default()
            },
            reply,
        })
        .await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(/*secs*/ 10), outcome).await??,
        TurnSettingsUpdateOutcome::Applied
    );
    test.codex
        .answer_question(
            &request,
            RequestUserInputResponse {
                answers: HashMap::from([(
                    "continue".to_string(),
                    RequestUserInputAnswer {
                        answers: vec!["Yes".to_string()],
                    },
                )]),
            },
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.submit_text_turn("Which workspace are you using now?")
        .await?;

    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![text("Check the same workspaces again.")])
                .with_thread_settings(ThreadSettingsOverrides {
                    environments: Some(
                        TurnEnvironmentSelections::new(
                            test.config.cwd.clone(),
                            vec![original, first],
                        )
                        .into_requests(),
                    ),
                    ..Default::default()
                }),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = mock.requests();
    assert!(requests[3].input().starts_with(&requests[2].input()));
    let snapshot = context_snapshot::format_request_history_snapshot(
        "Astra sees two environments with different permissions. One workspace changes for a step. Reordering the restored selection keeps its context and tool definitions.",
        &requests,
        &ContextSnapshotOptions::default(),
    )
    .replace(r#"<environment id="local""#, r#"<environment id="environment-b""#)
    .replace(r#"<environment id="remote""#, r#"<environment id="environment-b""#);
    insta::assert_snapshot!("astra_active_environment_selection", snapshot);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_kickoff_with_skills_plugins_and_remote_compaction() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let skills = write_scenario_capabilities(&home)?;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("draft", "Agenda drafted for the kickoff."),
                ev_completed("draft-response"),
            ]),
            sse(vec![
                ev_assistant_message("notes", "The team chose Friday and assigned owners."),
                ev_completed("notes-response"),
            ]),
            sse(vec![
                json!({
                    "type": "response.output_item.done",
                    "item": {
                        "type": "compaction",
                        "encrypted_content": "SCENARIO_REMOTE_CHECKPOINT",
                    }
                }),
                ev_completed("compact-response"),
            ]),
            sse(vec![
                ev_assistant_message("final", "Here is the checked kickoff brief."),
                ev_completed("final-response"),
            ]),
        ],
    )
    .await;
    let mut builder = test_codex()
        .with_model("gpt-6-astra")
        .with_home(home)
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_extensions(skills_extensions())
        .with_workspace_setup(|cwd, fs| async move {
            fs.write_file(
                &executor_path_uri(cwd.join("AGENTS.md"))?,
                b"Kickoff updates must name an owner and a date.".to_vec(),
                Default::default(),
                /*sandbox*/ None,
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        })
        .with_config(|config| {
            configure_scenario_catalog(config);
        });
    let test = builder.build(&server).await?;

    for input in [
        vec![
            text("Plan a team kickoff for Friday using $outline and $calendar:agenda."),
            selected_skill("outline", &skills.outline),
            selected_skill("calendar:agenda", &skills.agenda),
            plugin("calendar"),
        ],
        vec![
            text("Summarize the kickoff notes with $notes:summarize."),
            selected_skill("notes:summarize", &skills.summarize),
            plugin("notes"),
        ],
    ]
    .into_iter()
    {
        test.codex
            .start_or_steer_turn(TurnInputRequest::user_input(input))
            .await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
    }

    test.codex.submit(Op::Compact).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![
            text("Check the final kickoff brief and attached sketch with $final-check and $calendar:agenda."),
            UserInput::Image {
                image: ImageReference::Inline {
                    image_url: Arc::from(format!("data:image/png;base64,{ONE_PIXEL_PNG_BASE64}")),
                },
                detail: None,
            },
            selected_skill("final-check", &skills.final_check),
            plugin("calendar"),
        ]))
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = mock.requests();
    insta::assert_snapshot!(
        "astra_kickoff_remote_compaction_windows",
        context_snapshot::format_request_history_snapshot(
            "Astra plans a kickoff with local and plugin skills, remotely compacts, and checks an image brief.",
            &requests,
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}

#[test_case::test_case(false, false, None; "descriptions")]
#[test_case::test_case(true, false, None; "omit_descriptions")]
#[test_case::test_case(true, true, None; "compress_paths")]
#[test_case::test_case(true, true, Some(false); "host_read_control")]
#[test_case::test_case(true, true, Some(true); "host_read_pathless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_plugin_policy_limits_visible_skills(
    omit_descriptions: bool,
    compress_paths: bool,
    pathless: Option<bool>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    write_scenario_capabilities(&home)?;
    fs::rename(
        home.path().join("plugins/cache/test"),
        home.path().join("plugins/cache/openai-curated-remote"),
    )?;
    fs::write(
        home.path().join("config.toml"),
        r#"[features]
plugins = true
remote_plugin = true
[skills.bundled]
enabled = false
[plugins._default]
enabled = false
[plugins."calendar@openai-curated-remote"]
enabled = true
"#,
    )?;
    let installed_plugins = ["calendar", "notes"].map(|name| json!({
        "id": format!("plugins~Plugin_{name}"),
        "name": name,
        "scope": "GLOBAL",
        "status": "ENABLED",
        "installation_policy": "AVAILABLE",
        "authentication_policy": "ON_USE",
        "release": { "version": "local", "display_name": name, "description": name, "interface": {} },
        "enabled": true,
    }));
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/ps/plugins/installed"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
            "plugins": installed_plugins,
            "pagination": { "next_page_token": null },
        })))
        .mount(&server)
        .await;
    let mut responses = Vec::new();
    if pathless == Some(true) {
        responses.push(sse(vec![
            ev_response_created("list-host"),
            ev_custom_tool_call(
                "list-calendar",
                "exec",
                r#"const result = await tools.skills__list({authority: {kind: "host"}, plugin: "calendar"});
text(result.skills.map(skill => skill.package));
text((await tools.skills__read({package: result.skills[0].package})).contents);"#,
            ),
            ev_completed("list-host"),
        ]));
    }
    responses.push(sse(vec![
        ev_response_created("skills-response"),
        ev_assistant_message("skills", "The calendar agenda skill is available."),
        ev_completed("skills-response"),
    ]));
    let mock = mount_sse_sequence(&server, responses).await;
    let chatgpt_base_url = server.uri();
    let test = test_codex()
        .with_model("gpt-6-astra")
        .with_home(home)
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_extensions(skills_extensions())
        .with_config(move |config| {
            configure_scenario_catalog(config);
            config
                .features
                .set_enabled(Feature::OmitSkillDescriptions, omit_descriptions)
                .expect("set omit_skill_descriptions feature");
            config
                .features
                .set_enabled(Feature::CompressSkillPaths, compress_paths)
                .expect("set compress_skill_paths feature");
            if let Some(pathless) = pathless {
                config
                    .features
                    .enable(Feature::HostSkillsRead)
                    .expect("enable host reads");
                config
                    .features
                    .set_enabled(Feature::PathlessHostSkills, pathless)
                    .expect("set host prompt format");
            }
            config.chatgpt_base_url = chatgpt_base_url;
            config.workspace_roots = vec![config.cwd.clone()];
        })
        .build_with_auto_env(&server)
        .await?;
    let auth = test.thread_manager.auth_manager().auth().await;
    test.thread_manager
        .plugins_manager()
        .reconcile_remote_installed_plugins(&test.config.plugins_config_input(), auth.as_ref())
        .await?;
    test.submit_turn("Plan a team kickoff. Which planning skills are available?")
        .await?;

    let requests = mock.requests();
    if pathless == Some(true) {
        let output = requests[1].custom_tool_call_output("list-calendar");
        let items = &output["output"];
        assert_eq!(items[1]["text"], r#"["calendar:agenda"]"#);
        assert!(
            items[2]["text"]
                .as_str()
                .is_some_and(|text| text.contains("List meetings with dates and attendees.")),
            "{output}"
        );
    }
    insta::assert_snapshot!(
        if pathless == Some(true) {
            "astra_plugin_policy_host_read_pathless"
        } else if pathless == Some(false) {
            "astra_plugin_policy_host_read_control"
        } else if compress_paths {
            "astra_plugin_policy_with_compressed_skill_paths"
        } else if omit_descriptions {
            "astra_plugin_policy_without_skill_descriptions"
        } else {
            "astra_plugin_policy_limits_visible_skills"
        },
        context_snapshot::format_request_history_snapshot(
            "Astra sees the permitted calendar plugin and standalone skills, but not the unlisted notes plugin.",
            &requests,
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum ExecutorPluginDisablement {
    ThreadSelection,
    ConfigRefresh,
}

#[test_case::test_case(ExecutorPluginDisablement::ThreadSelection; "thread_selection")]
#[test_case::test_case(ExecutorPluginDisablement::ConfigRefresh; "config_refresh")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_omits_disabled_executor_and_plugin_skills_from_model_context(
    disablement: ExecutorPluginDisablement,
) -> Result<()> {
    use codex_extension_api::ContextContributor;
    use codex_extension_api::ExtensionFuture;
    use codex_extension_api::SelectedPluginSnapshot;
    use codex_extension_api::WorldStateContributionInput;
    use codex_extension_api::WorldStateSectionContribution;

    skip_if_no_network!(Ok(()));

    struct PauseFirstWorldState {
        first: std::sync::Mutex<Option<oneshot::Sender<String>>>,
        resume: tokio::sync::Notify,
    }

    impl ContextContributor for PauseFirstWorldState {
        fn contribute_world_state<'a>(
            &'a self,
            input: WorldStateContributionInput<'a>,
        ) -> ExtensionFuture<'a, Vec<WorldStateSectionContribution>> {
            Box::pin(async move {
                let first = self.first.lock().expect("world state pause lock").take();
                if let Some(first) = first {
                    first
                        .send(input.turn_id.to_string())
                        .expect("world state pause receiver");
                    self.resume.notified().await;
                }
                Vec::new()
            })
        }
    }

    let server = start_mock_server().await;
    let skill_files_dir = TempDir::new()?;
    let skill_files = fs::canonicalize(skill_files_dir.path())?;
    let skill_root = skill_files.join("skills");
    let other_skill_root = skill_files.join("other-skills");
    let plugin_root = skill_files.join("plugin");
    let disabled = write_skill(
        &skill_root.join("retired-helper"),
        "retired-helper",
        "Use the retired workflow",
        "Follow the retired workflow.",
    )?;
    write_skill(
        &skill_root.join("active-helper"),
        "active-helper",
        "Use the current workflow",
        "Follow the current workflow.",
    )?;
    write_skill(
        &other_skill_root.join("next-helper"),
        "next-helper",
        "Use the next workflow",
        "Follow the next workflow.",
    )?;
    fs::create_dir_all(plugin_root.join(".codex-plugin"))?;
    fs::write(
        plugin_root.join(".codex-plugin/plugin.json"),
        r#"{"name":"disabled"}"#,
    )?;
    write_skill(
        &plugin_root.join("skills/disabled-plugin-helper"),
        "disabled-plugin-helper",
        "Use a disabled plugin workflow",
        "Follow the disabled plugin workflow.",
    )?;
    let environment_manager = Arc::new(EnvironmentManager::default_for_tests());
    let provider =
        ExecutorSkillProvider::new_with_restriction_product(/*restriction_product*/ None)
            .with_disabled_skill_paths(HashMap::from([(
                LOCAL_ENVIRONMENT_ID.to_string(),
                HashSet::from([PathUri::from_host_native_path(disabled)?]),
            )]));
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    codex_mcp_extension::install_plugins(&mut extensions, environment_manager);
    let (started, captured) = oneshot::channel();
    let pause = Arc::new(PauseFirstWorldState {
        first: std::sync::Mutex::new(Some(started)),
        resume: tokio::sync::Notify::new(),
    });
    extensions.prompt_contributor(pause.clone());
    install_with_providers(
        &mut extensions,
        SkillProviders::new().with_executor_provider(Arc::new(provider)),
        |config: &Config| SkillsExtensionConfig {
            include_instructions: config.include_skill_instructions,
            catalog_layout: config.skill_catalog_layout,
            catalog_deltas_enabled: config.features.enabled(Feature::SkillCatalogDeltas),
            omit_descriptions: config
                .features
                .enabled(codex_features::Feature::OmitSkillDescriptions),
            max_context_tokens: config.skill_max_context_tokens,
            bundled_skills_enabled: false,
            cloud_skill_enabled: false,
        },
    );
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_function_call_with_namespace(
                    "list-skills",
                    "skills",
                    "list",
                    r#"{"authority":{"kind":"executor"}}"#,
                ),
                ev_completed("first-step"),
            ]),
            sse(vec![
                ev_assistant_message("skills", "The next-helper skill is available."),
                ev_completed("skills-response"),
            ]),
        ],
    )
    .await;
    let test = test_codex()
        .with_model("gpt-6-astra")
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_extensions(Arc::new(extensions.build()))
        .with_config(configure_scenario_catalog)
        .build(&server)
        .await?;
    let skill_root = PathUri::from_host_native_path(skill_root)?;
    let other_skill_root = PathUri::from_host_native_path(other_skill_root)?;
    let skill_files = PathUri::from_host_native_path(skill_files)?
        .inferred_native_path_string()
        .replace('\\', "/");
    let skill_files = format!("{}/", skill_files.trim_start_matches('/'));
    let selected_root = |id: &str, path| SelectedCapabilityRoot {
        id: id.to_string(),
        location: CapabilityRootLocation::Environment {
            environment_id: LOCAL_ENVIRONMENT_ID.to_string(),
            path,
        },
    };
    let mut thread_extension_init = ExtensionDataInit::new();
    thread_extension_init.insert(vec![selected_root(
        "plugin-skills",
        PathUri::from_host_native_path(match disablement {
            ExecutorPluginDisablement::ThreadSelection => plugin_root,
            ExecutorPluginDisablement::ConfigRefresh => plugin_root.join("skills"),
        })?,
    )]);
    let mut first_environment = test.executor_environment().selection().clone();
    let mut environment_config = environment_config_for_selection(&test.config, &first_environment);
    environment_config.selected_capability_roots =
        vec![selected_root("workspace-skills", skill_root)];
    first_environment.config = EnvironmentConfigState::Ready(environment_config.clone());
    let mut next_environment = first_environment.clone();
    environment_config.selected_capability_roots =
        vec![selected_root("other-skills", other_skill_root)];
    next_environment.config = EnvironmentConfigState::Ready(environment_config);
    let thread = test
        .thread_manager
        .start_thread(StartThreadOptions {
            environments: Some(vec![first_environment.into_request()]),
            thread_extension_init,
            disabled_plugin_ids: match disablement {
                ExecutorPluginDisablement::ThreadSelection => {
                    Some(vec!["plugin-skills".to_string()])
                }
                ExecutorPluginDisablement::ConfigRefresh => None,
            },
            ..StartThreadOptions::new(test.config.clone())
        })
        .await?
        .thread;
    thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Which workflow skills are available?",
        )]))
        .await?;
    let turn_id = tokio::time::timeout(Duration::from_secs(/*secs*/ 10), captured).await??;
    let (reply, outcome) = oneshot::channel();
    thread
        .submit(Op::TurnSettings {
            turn_id,
            update: TurnSettingsUpdate {
                environments: Some(vec![next_environment.into_request()]),
                ..Default::default()
            },
            reply,
        })
        .await?;
    assert_eq!(outcome.await?, TurnSettingsUpdateOutcome::Applied);
    if matches!(disablement, ExecutorPluginDisablement::ConfigRefresh) {
        let current_config = thread.config().await;
        let mut next_config = (*current_config).clone();
        next_config.config_layer_stack = next_config.config_layer_stack.with_user_config(
            &next_config.codex_home.join("config.toml"),
            toml::from_str("[plugins._default]\nenabled = false")?,
        )?;
        assert_eq!(
            thread
                .refresh_runtime_config(current_config, next_config)
                .await,
            codex_core::ConfigRefreshOutcome::Published
        );
    }
    // Refresh shared MCP for the new roots (there is no Apps server in this test), then
    // replace its plugin list before the next step captures it or needs another refresh.
    let _ = thread.refresh_codex_apps_tools().await;
    let shared = thread.thread_extension_data();
    assert_eq!(
        shared
            .insert(SelectedPluginSnapshot::default())
            .expect("MCP should have published the new plugin list")
            .disabled_plugin_roots,
        ["plugin-skills"],
    );
    pause.resume.notify_one();
    wait_for_event(&thread, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let first_step_tool = requests[1]
        .function_call_output_text("list-skills")
        .expect("first step's skills.list output");
    assert!(first_step_tool.contains("active-helper"));
    assert!(!first_step_tool.contains("next-helper"));
    let plugin_was_enabled = matches!(disablement, ExecutorPluginDisablement::ConfigRefresh);
    assert_eq!(
        first_step_tool.contains("disabled-plugin-helper"),
        plugin_was_enabled
    );
    assert_eq!(
        requests[0].body_contains_text("disabled-plugin-helper"),
        plugin_was_enabled
    );
    let developer_texts = requests[1].message_input_texts("developer");
    let latest_skills = developer_texts
        .iter()
        .rev()
        .find(|text| text.contains("## Skills"))
        .expect("second step's skills section");
    assert!(latest_skills.contains("next-helper"));
    assert!(!latest_skills.contains("active-helper"));
    assert!(!latest_skills.contains("disabled-plugin-helper"));
    let mut bodies = requests
        .iter()
        .map(core_test_support::responses::ResponsesRequest::body_json)
        .collect::<Vec<_>>();
    for body in &mut bodies {
        let input = body["input"].to_string();
        assert!(!input.contains("retired-helper"));
        if !plugin_was_enabled {
            assert!(!input.contains("disabled-plugin-helper"));
        }
        // Normalize opaque skill locators before snapshot truncation and hashing.
        body["input"] = serde_json::from_str(&input.replace(&skill_files, "<SKILLS_ROOT>/"))?;
        // Cargo and Bazel can serialize the JSON inside the tool output in different key orders.
        for item in body["input"].as_array_mut().expect("request input") {
            if item["type"] == "function_call_output" && item["call_id"] == "list-skills" {
                let mut output: serde_json::Value =
                    serde_json::from_str(item["output"].as_str().expect("skills.list output"))?;
                output.sort_all_objects();
                item["output"] = output.to_string().into();
            }
        }
    }
    let entries = bodies.iter().map(SnapshotEntry::body).collect::<Vec<_>>();
    let (snapshot_name, description) = match disablement {
        ExecutorPluginDisablement::ThreadSelection => (
            "astra_disabled_executor_skills",
            "Astra keeps disabled skills hidden and uses each step's selected skills after the environment changes during preparation.",
        ),
        ExecutorPluginDisablement::ConfigRefresh => (
            "astra_executor_plugin_policy_refresh",
            "Astra applies refreshed plugin policy to the next step while preserving earlier authorized skill context and tool output.",
        ),
    };
    insta::assert_snapshot!(
        snapshot_name,
        context_snapshot::format_context_snapshot(
            description,
            &entries,
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_completion_wakes_parent_after_final_answer() -> Result<()> {
    use core_test_support::ThreadIdle;
    use core_test_support::responses;
    use wiremock::matchers::header;

    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.thread_lifecycle_contributor(Arc::new(ThreadIdle));
    let mut test = test_codex()
        .with_model("gpt-6-astra")
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            configure_scenario_catalog(config);
            config.model_reasoning_effort = Some(ReasoningEffort::Medium);
            config.include_environment_context = false;
            for feature in [
                Feature::Collab,
                Feature::MultiAgentV2,
                Feature::MultiAgentV2DynamicTools,
                Feature::WakeOnAgentMessages,
            ] {
                config.features.enable(feature).unwrap();
            }
        })
        .build_with_auto_env(&server)
        .await?;
    // A pending client tool holds the real child result until the parent is idle.
    test.codex.shutdown_and_wait().await?;
    let root = test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
                name: "check_release".to_string(),
                description: "Check whether the release is ready.".to_string(),
                input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
                output_schema: None,
                defer_loading: false,
            })],
            environments: Some(vec![test.executor_environment().request()]),
            ..StartThreadOptions::new(test.config.clone())
        })
        .await?;
    test.codex = root.thread;
    test.session_configured = root.session_configured;
    let parent_id = test.session_configured.thread_id.to_string();
    let mut created = test.thread_manager.subscribe_thread_created();

    responses::mount_sse_once_match(
        &server,
        header("thread-id", parent_id.clone()),
        sse(vec![
            ev_function_call_with_namespace(
                "spawn-worker",
                "collaboration",
                "spawn_agent",
                r#"{"task_name":"worker","fork_turns":"none","message":"Check whether the release is ready."}"#,
            ),
            ev_completed("parent-spawn"),
        ]),
    )
    .await;
    let expected_parent = parent_id.clone();
    let mut final_answer =
        ev_assistant_message("parent-final", "I have delegated the release check.");
    final_answer["item"]["phase"] = json!("final_answer");
    let parent_finished = responses::mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| {
            request
                .headers
                .get("thread-id")
                .is_some_and(|id| id == expected_parent.as_str())
                && String::from_utf8_lossy(&request.body).contains("spawn-worker")
        },
        sse(vec![final_answer, ev_completed("parent-finished")]),
    )
    .await;
    let expected_parent = parent_id.clone();
    responses::mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| {
            request
                .headers
                .get("thread-id")
                .is_some_and(|id| id != expected_parent.as_str())
        },
        sse(vec![
            responses::ev_function_call("worker-check", "check_release", "{}"),
            ev_completed("child-check"),
        ]),
    )
    .await;

    test.submit_text_turn("Ask a worker to check the release, then finish your turn.")
        .await?;
    ThreadIdle::wait(&test.codex).await;
    let child_id = created.try_recv()?;
    let child = test.thread_manager.get_thread(child_id).await?;
    let call = wait_for_event_match(&child, |event| match event {
        EventMsg::DynamicToolCallRequest(call) => Some(call.clone()),
        _ => None,
    })
    .await;
    assert_eq!(call.call_id, "worker-check");

    responses::mount_sse_once_match(
        &server,
        header("thread-id", child_id.to_string()),
        sse(vec![
            ev_assistant_message("child-final", "All release checks passed."),
            ev_completed("child-finished"),
        ]),
    )
    .await;
    let wake = responses::mount_sse_once_match(
        &server,
        header("thread-id", parent_id.clone()),
        sse(vec![
            ev_assistant_message(
                "parent-update",
                "The worker confirmed that the release is ready.",
            ),
            ev_completed("parent-woken"),
        ]),
    )
    .await;
    child
        .submit(Op::DynamicToolResponse {
            id: call.call_id,
            response: DynamicToolResponse {
                content_items: vec![DynamicToolCallOutputContentItem::InputText {
                    text: "All release checks passed.".to_string(),
                }],
                success: true,
            },
        })
        .await?;
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    ThreadIdle::wait(&test.codex).await;
    assert_ne!(
        parent_finished.single_request().body_json()["client_metadata"]["turn_id"],
        wake.single_request().body_json()["client_metadata"]["turn_id"],
    );

    let mut requests = responses::received_responses_requests(&server).await;
    assert_eq!(requests.len(), 5);
    // Preserve each complete stream while removing parent/child scheduling order.
    requests
        .sort_by_key(|request| request.header("thread-id").as_deref() != Some(parent_id.as_str()));
    let history = context_snapshot::format_request_history_snapshot(
        "The parent finishes at medium reasoning without persistent mode. A real child then completes its release check and wakes a new parent turn. Complete model streams are grouped as parent, then worker.",
        &requests,
        &ContextSnapshotOptions::default()
            .rewrite_known_segments()
            .include_request_settings(),
    );
    // The shared formatter labels agent messages without rendering their payload.
    let mut mailbox =
        responses::strip_metadata_from_json(responses::strip_response_item_ids_from_json(
            serde_json::Value::Array(wake.single_request().inputs_of_type("agent_message")),
        ));
    mailbox.sort_all_objects();
    insta::assert_snapshot!(format!(
        "{history}\n\nWoken parent mailbox:\n{}",
        serde_json::to_string_pretty(&mailbox)?,
    ));
    test.thread_manager
        .shutdown_all_threads_bounded(Duration::from_secs(5))
        .await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skill_read_recovers_omitted_installation_and_reads_selected_environment() -> Result<()> {
    use codex_skills_extension::SkillProvider;
    use codex_skills_extension::catalog::SkillAuthority;
    use codex_skills_extension::catalog::SkillCatalog;
    use codex_skills_extension::catalog::SkillCatalogEntry;
    use codex_skills_extension::catalog::SkillPackageId;
    use codex_skills_extension::catalog::SkillReadResult;
    use codex_skills_extension::catalog::SkillResourceId;
    use codex_skills_extension::catalog::SkillSearchResult;
    use codex_skills_extension::catalog::SkillSourceKind;
    use codex_skills_extension::catalog::SkillSourceLocation;
    use codex_skills_extension::provider::SkillListQuery;
    use codex_skills_extension::provider::SkillProviderFuture;
    use codex_skills_extension::provider::SkillReadRequest;
    use codex_skills_extension::provider::SkillSearchRequest;

    skip_if_no_network!(Ok(()));

    // Supply already-reconciled catalog fixtures; exercise production preparation and reads.
    struct InstallationSkills(SkillCatalog);
    impl SkillProvider for InstallationSkills {
        fn list<'a>(&'a self, _query: SkillListQuery<'a>) -> SkillProviderFuture<'a, SkillCatalog> {
            Box::pin(async { Ok(self.0.clone()) })
        }

        fn read<'a>(
            &'a self,
            request: SkillReadRequest<'a>,
        ) -> SkillProviderFuture<'a, SkillReadResult> {
            Box::pin(async move {
                assert!(
                    self.0
                        .entries
                        .iter()
                        .any(|entry| entry.id == request.package)
                );
                Ok(SkillReadResult {
                    resource: request.resource,
                    contents: "# Deployment\nRun scripts/check.py from an available installation."
                        .to_string(),
                })
            })
        }

        fn search(
            &self,
            _request: SkillSearchRequest,
        ) -> SkillProviderFuture<'_, SkillSearchResult> {
            Box::pin(async { Ok(SkillSearchResult::default()) })
        }
    }

    let executor =
        core_test_support::exec_server::ExecServerProcess::start_with_version("0.164.0").await?;
    // Keep byte-budget decisions stable across host temporary-directory lengths.
    let temp_root = fs::canonicalize(std::env::temp_dir())?;
    let workspace = tempfile::Builder::new()
        .rand_bytes(185_usize.saturating_sub(temp_root.to_string_lossy().len()))
        .tempdir_in(temp_root)?;
    let workspace_path = fs::canonicalize(workspace.path())?;
    let deployment_root = workspace_path.join("skills/deploy");
    fs::create_dir_all(&deployment_root)?;
    let deployment_path = PathUri::from_host_native_path(&deployment_root)?;
    let executor_contents = "# Deployment in env-04\nRun scripts/check.py from this installation.";
    fs::write(deployment_root.join("SKILL.md"), executor_contents)?;

    let mut catalog = SkillCatalog::default();
    for (name, installation_count) in [("review", 2), ("deploy", 5)] {
        let package = format!("skill://deployment/{name}");
        let mut entry = SkillCatalogEntry::new(
            SkillPackageId(package.clone()),
            SkillAuthority::new(SkillSourceKind::Cloud, "codex_apps"),
            name,
            "Check an installed deployment before proceeding.",
            SkillResourceId::new(format!("{package}/SKILL.md")),
        );
        for index in 0..installation_count {
            let environment_id = format!("env-{index:02}");
            let package = format!("skill://executor-{index:02}/{name}");
            entry.sources.push(SkillSourceLocation {
                authority: SkillAuthority::new(
                    SkillSourceKind::Executor,
                    format!("executor-{index:02}"),
                ),
                package: SkillPackageId(package.clone()),
                main_prompt: SkillResourceId::environment(
                    format!("{package}/SKILL.md"),
                    environment_id,
                    if name == "deploy" && index == 4 {
                        PathUri::from_host_native_path(deployment_root.join("SKILL.md"))?
                    } else {
                        PathUri::parse(&format!("file:///opt/skills/{name}/SKILL.md"))?
                    },
                ),
                display_path: None,
                plugin_id: None,
                enabled: true,
                alias_root: None,
                prompt_visible: true,
            });
        }
        catalog.entries.push(entry);
    }
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    install_with_providers(
        &mut extensions,
        SkillProviders::new()
            .with_cloud_provider(Arc::new(InstallationSkills(catalog)))
            .with_executor_provider(Arc::new(
                ExecutorSkillProvider::new_with_restriction_product(
                    /*restriction_product*/ None,
                ),
            )),
        |config: &Config| SkillsExtensionConfig {
            include_instructions: config.include_skill_instructions,
            catalog_layout: config.skill_catalog_layout,
            catalog_deltas_enabled: config.features.enabled(Feature::SkillCatalogDeltas),
            omit_descriptions: config
                .features
                .enabled(codex_features::Feature::OmitSkillDescriptions),
            max_context_tokens: config.skill_max_context_tokens,
            bundled_skills_enabled: false,
            cloud_skill_enabled: true,
        },
    );
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_function_call_with_namespace(
                    "read-review",
                    "skills",
                    "read",
                    r#"{"package":"skill://executor-00/review","source":{"kind":"cloud"}}"#,
                ),
                ev_completed("review-response"),
            ]),
            sse(vec![
                ev_function_call_with_namespace(
                    "read-deploy",
                    "skills",
                    "read",
                    r#"{"package":"skill://deployment/deploy"}"#,
                ),
                ev_completed("deploy-response"),
            ]),
            sse(vec![
                ev_function_call_with_namespace(
                    "find-deploy",
                    "skills",
                    "installations",
                    r#"{"package":"skill://deployment/deploy"}"#,
                ),
                ev_completed("installation-response"),
            ]),
            sse(vec![
                ev_function_call_with_namespace(
                    "read-env-04",
                    "skills",
                    "read",
                    r#"{"package":"skill://deployment/deploy","source":{"kind":"executor","environment_id":"env-04"}}"#,
                ),
                ev_completed("executor-response"),
            ]),
            sse(vec![
                ev_assistant_message(
                    "done",
                    "I found the omitted env-04 installation and read its deployment instructions.",
                ),
                ev_completed("done-response"),
            ]),
        ],
    )
    .await;
    let test = test_codex()
        .with_model("gpt-6-astra")
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        // Start without a local attachment so Cloud skills remain available.
        .with_exec_server_url("none")
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            configure_scenario_catalog(config);
            config.cloud_skill_enabled = true;
            config
                .features
                .enable(Feature::ExecutorCapabilityDiscoveryV2)
                .expect("enable discovery V2");
        })
        .with_model_info_override("gpt-6-astra", |model| {
            model.truncation_policy =
                codex_protocol::openai_models::TruncationPolicyConfig::bytes(/*limit*/ 1200);
        })
        // The named executor runs on this host and reads the temporary workspace above.
        .build(&server)
        .await?;
    test.thread_manager
        .environment_manager()
        .upsert_environment(
            "env-04".to_string(),
            executor.websocket_url.clone(),
            /*connect_timeout*/ None,
        )?;
    let cwd = PathUri::from_host_native_path(&workspace_path)?;
    test.submit_turn_with_environments(
        "Follow [$deploy](skill://executor-04/deploy/SKILL.md). Read the review and deployment instructions, find all deployment installations, then read the instructions from env-04.",
        Some(vec![TurnEnvironmentSelection {
            selected_capability_roots: Default::default(),
            environment_id: "env-04".to_string(),
            cwd: cwd.clone(),
            workspace_roots: vec![cwd],
            config: EnvironmentConfigState::FromThread,
        }]),
    )
    .await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), 5);
    let recovered: serde_json::Value = serde_json::from_str(
        &mock
            .function_call_output_text("read-env-04")
            .expect("executor read output"),
    )?;
    assert_eq!(recovered["contents"], executor_contents);
    assert_eq!(recovered["resource"], "skill://executor-04/deploy/SKILL.md");
    // Canonicalize JSON only in snapshot copies (Cargo/Bazel differ in map ordering).
    // Pretty printing keeps installation fields visible rather than hashing one long line.
    let mut bodies = requests
        .iter()
        .map(core_test_support::responses::ResponsesRequest::body_json)
        .collect::<Vec<_>>();
    for body in &mut bodies {
        for item in body["input"].as_array_mut().expect("request input") {
            if item["type"] == "function_call_output" {
                let mut output: serde_json::Value =
                    serde_json::from_str(item["output"].as_str().expect("tool output"))?;
                for location in output["installations"].as_array_mut().into_iter().flatten() {
                    if location["skill_root"] == deployment_path.inferred_native_path_string() {
                        location["skill_root"] = json!("<ENV_04_SKILL_ROOT>");
                    }
                }
                output.sort_all_objects();
                item["output"] = json!(serde_json::to_string_pretty(&output)?);
            }
        }
    }
    insta::assert_snapshot!(
        "skill_read_installation_recovery_request_history",
        context_snapshot::format_context_snapshot(
            "Astra loads the explicitly selected env-04 skill, reads Cloud instructions, discovers an omitted installation, and reads env-04 again.",
            &bodies.iter().map(SnapshotEntry::body).collect::<Vec<_>>(),
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

#[test_case::test_case(false, ReasoningEffort::Low; "native_tools")]
#[test_case::test_case(true, ReasoningEffort::Low; "host_tools")]
#[test_case::test_case(true, ReasoningEffort::Ultra; "host_tools_ultra")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_agent_catalog_parameters(
    disable_native_tools: bool,
    reasoning_effort: ReasoningEffort,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let proactive = reasoning_effort == ReasoningEffort::Ultra;
    let server = start_mock_server().await;
    let test = test_codex()
        .with_config(move |config| {
            configure_scenario_catalog(config);
            config.multi_agent_v2.expose_spawn_agent_service_tier = true;
            config.multi_agent_v2.disable_native_tools = disable_native_tools;
            config.workspace_roots = vec![config.cwd.clone()];
        })
        .with_model_info_override("gpt-6-astra", move |model| {
            model.default_reasoning_level = Some(reasoning_effort);
            model.model_messages.as_mut().expect("model messages").tools = Some(
                serde_json::from_value(json!({"multi_agent": {"list_agents": {
                    "parameters": json!({
                        "type": "object",
                        "properties": {"path_prefix": {
                            "type": "string",
                            "description": "Inspect agents within this task path.",
                            "minLength": 1,
                            "maxLength": 128,
                        }},
                        "required": ["path_prefix"],
                        "additionalProperties": false,
                    }).to_string(),
                }}}))
                .expect("catalog tool messages"),
            );
        })
        .build_with_auto_env(&server)
        .await?;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("agents-response"),
                ev_function_call_with_namespace(
                    "agents-call",
                    "collaboration",
                    "list_agents",
                    r#"{"path_prefix":"/root"}"#,
                ),
                ev_completed("agents-response"),
            ]),
            sse(vec![
                ev_assistant_message("final", "Only the root agent is working on this task."),
                ev_completed("final-response"),
            ]),
        ],
    )
    .await;
    test.submit_turn("Check which agents are working under /root before delegating more work.")
        .await?;
    assert_eq!(
        test.codex.multi_agent_version(),
        Some(codex_protocol::protocol::MultiAgentVersion::V2)
    );
    let (name, description) = if proactive {
        (
            "multi_agent_native_tools_hidden_proactive",
            "Ultra reasoning provides proactive guidance when native tools are disabled.",
        )
    } else if disable_native_tools {
        (
            "multi_agent_native_tools_hidden",
            "The root receives the session concurrency limit with native tools hidden.",
        )
    } else {
        (
            "multi_agent_catalog_parameters",
            "Astra calls list_agents using the selected catalog parameter schema.",
        )
    };
    insta::assert_snapshot!(
        name,
        context_snapshot::format_request_history_snapshot(
            description,
            &mock.requests(),
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}

#[cfg_attr(windows, ignore = "the fixture uses a Unix shell command")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_settings_release_check_with_direct_and_code_mode_tools() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "the fixture uses a Unix shell command");

    let server = start_mock_server().await;
    let rmcp_server_bin = stdio_server_bin()?;
    let home = Arc::new(TempDir::new()?);
    let mut builder = test_codex()
        .with_model("gpt-6-astra")
        .with_home(home)
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            configure_scenario_catalog(config);
            let mut servers = config.mcp_servers.get().clone();
            servers.insert(
                "rmcp".to_string(),
                serde_json::from_value::<McpServerConfig>(json!({
                    "command": rmcp_server_bin,
                    "env": { "MCP_TEST_VALUE": "release-check" },
                }))
                .expect("test MCP server config"),
            );
            config.mcp_servers.set(servers).expect("test MCP servers");
        });
    let test = builder.build(&server).await?;
    let release = test.cwd_path().join("release");
    fs::create_dir_all(&release)?;
    let diagnostics = std::iter::once("UI-42: expected Settings button label: Apply".to_string())
        .chain((1..=120).map(|line| format!("diagnostic {line:03}: rendering settings panel")))
        .chain(std::iter::once(
            "UI-42: observed Settings button label: Save".to_string(),
        ))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(release.join("diagnostics.log"), diagnostics)?;
    fs::write(release.join("status.md"), "Status: pending\n")?;
    fs::write(
        release.join("settings.png"),
        BASE64_STANDARD.decode(ONE_PIXEL_PNG_BASE64)?,
    )?;
    wait_for_mcp_server(&test.codex, "rmcp").await?;

    let patch = "*** Begin Patch\n*** Update File: release/status.md\n@@\n-Status: pending\n+Status: blocked\n+Reason: expected Apply; observed Save\n+MCP: reachable\n*** End Patch\n";
    let patch_code = format!("text(await tools.apply_patch(`{patch}`));");
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("agents-response"),
                ev_function_call_with_namespace("agents-call", "collaboration", "list_agents", "{}"),
                ev_completed("agents-response"),
            ]),
            sse(vec![
                ev_response_created("diagnostics-response"),
                ev_custom_tool_call(
                    "diagnostics-call",
                    "exec",
                    r#"const [log, ping] = await Promise.all([
  tools.exec_command({ cmd: "cat release/diagnostics.log", login: false, max_output_tokens: 4000 }),
  tools.mcp__rmcp__echo({ message: "settings-release-check" }),
]);
text(`diagnostics:\n${log.output}`);
text(`MCP: ${ping.structuredContent?.echo ?? "missing"}`);"#,
                ),
                ev_completed("diagnostics-response"),
            ]),
            sse(vec![
                ev_response_created("image-response"),
                ev_custom_tool_call(
                    "image-call",
                    "exec",
                    "image(await tools.view_image({ path: \"release/settings.png\", detail: \"original\" }));",
                ),
                ev_completed("image-response"),
            ]),
            sse(vec![
                ev_response_created("patch-response"),
                ev_custom_tool_call("patch-call", "exec", &patch_code),
                ev_completed("patch-response"),
            ]),
            sse(vec![
                ev_response_created("readback-response"),
                ev_custom_tool_call(
                    "readback-call",
                    "exec",
                    "text((await tools.exec_command({ cmd: \"cat release/status.md\", login: false })).output);",
                ),
                ev_completed("readback-response"),
            ]),
            sse(vec![
                ev_assistant_message(
                    "final",
                    "The Settings release is blocked: expected Apply, observed Save. The MCP integration responded and no other agent is working on this task.",
                ),
                ev_completed("final-response"),
            ]),
        ],
    )
    .await;

    test.submit_turn("Check the Settings release. Read release/diagnostics.log, inspect release/settings.png, confirm the local MCP integration responds, and update release/status.md with the result. Tell me whether another agent is working on this task.").await?;
    insta::assert_snapshot!(
        "astra_settings_release_check_tool_shapes",
        context_snapshot::format_request_history_snapshot(
            "Astra checks a Settings release using direct collaboration and Code Mode tools.",
            &mock.requests(),
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_reads_code_mode_call_timing() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = test_codex()
        .with_model("gpt-6-astra")
        .with_config(|config| {
            configure_scenario_catalog(config);
            config.features.enable(Feature::CodeMode).unwrap();
            // Use the selected cwd as the workspace root on local and remote executors.
            config.workspace_roots = vec![config.cwd.clone()];
            config.code_mode.experimental_show_cell_overhead = true;
            config
                .features
                .enable(Feature::CodeModeOnly)
                .expect("enable code-mode-only tools");
        })
        .build_with_auto_env(&server)
        .await?;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("exec-response"),
                ev_custom_tool_call(
                    "exec-call",
                    "exec",
                    r#"// @exec: {"max_output_tokens": 0}
text('ready');
text('x'.repeat(2 * 1024 * 1024));"#,
                ),
                ev_completed("exec-response"),
            ]),
            sse(vec![
                ev_response_created("wait-response"),
                ev_function_call_with_namespace(
                    "wait-call",
                    "functions",
                    "wait",
                    r#"{"cell_id":"missing"}"#,
                ),
                ev_completed("wait-response"),
            ]),
            sse(vec![
                ev_response_created("overflow-response"),
                ev_custom_tool_call(
                    "overflow-call",
                    "exec",
                    r#"// @exec: {"max_output_tokens": 32}
text('before');
text('x'.repeat(2 * 1024 * 1024));
throw 'boom';"#,
                ),
                ev_completed("overflow-response"),
            ]),
            sse(vec![
                ev_assistant_message(
                    "final",
                    "The first call completed. The wait and overflow script failed.",
                ),
                ev_completed("final-response"),
            ]),
        ],
    )
    .await;
    test.submit_turn(
        "Run a code cell, inspect its timing and a failed wait, then check the diagnostic script.",
    )
    .await?;
    insta::assert_snapshot!(
        "astra_code_mode_call_timing",
        context_snapshot::format_request_history_snapshot(
            "Astra reads code-mode timings and the collector notice even at zero tokens, then a failed wait and a truncated script error.",
            &mock.requests(),
            &ContextSnapshotOptions::default(),
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_continues_after_a_stream_is_interrupted() -> Result<()> {
    skip_if_no_network!(Ok(()));

    // Keep the first response unfinished until after the replacement request.
    let (release_interrupted_response, interrupted_response_gate) = oneshot::channel();
    let mut commentary = ev_assistant_message("commentary", "I will draft the update.");
    commentary["item"]["phase"] = json!("commentary");
    let (streaming, _completions) = start_streaming_sse_server(vec![
        vec![
            StreamingSseChunk {
                gate: None,
                body: sse(vec![
                    ev_response_created("interrupted-response"),
                    commentary,
                    ev_message_item_added("unfinished-message", ""),
                    ev_output_text_delta("The launch is "),
                ]),
            },
            StreamingSseChunk {
                gate: Some(interrupted_response_gate),
                body: sse(vec![
                    ev_assistant_message("unfinished-message", "The launch is tomorrow."),
                    ev_completed("interrupted-response"),
                ]),
            },
        ],
        vec![StreamingSseChunk {
            gate: None,
            body: sse(vec![
                ev_response_created("replacement-response"),
                ev_assistant_message("final", "The customer update is ready."),
                ev_completed("replacement-response"),
            ]),
        }],
    ])
    .await;
    let config_server = start_mock_server().await;
    let base_url = format!("{}/v1", streaming.uri());
    let test = test_codex()
        .with_model("gpt-6-astra")
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            configure_scenario_catalog(config);
            config.model_provider.base_url = Some(base_url);
            config.model_provider.supports_websockets = false;
            config
                .features
                .enable(Feature::InstantInterrupt)
                .expect("enable instant interrupt");
            config
                .features
                .disable(Feature::EnableRequestCompression)
                .expect("disable compression for the streaming test server");
        })
        .build_with_auto_env(&config_server)
        .await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Draft a launch update.",
        )]))
        .await?;
    tokio::time::timeout(
        Duration::from_secs(10),
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::AgentMessageContentDelta(delta)
                if delta.item_id == "unfinished-message" && delta.delta == "The launch is ")
        }),
    )
    .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Make it a customer update.",
        )]))
        .await?;
    // A replacement request must arrive while the original stream is still held open.
    tokio::time::timeout(
        Duration::from_secs(10),
        streaming.wait_for_request_count(/*count*/ 2),
    )
    .await?;
    let completed = tokio::time::timeout(
        Duration::from_secs(10),
        wait_for_event_match(&test.codex, |event| match event {
            EventMsg::TurnComplete(completed) => Some(completed.clone()),
            _ => None,
        }),
    )
    .await?;
    assert!(
        completed.error.is_none(),
        "turn failed: {:?}",
        completed.error
    );

    let requests = streaming
        .requests()
        .await
        .iter()
        .map(|body| serde_json::from_slice(body))
        .collect::<serde_json::Result<Vec<serde_json::Value>>>()?;
    assert_eq!(requests.len(), 2);
    let replacement = serde_json::to_string(&requests[1])?;
    assert!(replacement.contains("I will draft the update."));
    assert!(replacement.contains("Make it a customer update."));
    assert!(!replacement.contains("The launch is "));
    let entries = requests.iter().map(SnapshotEntry::body).collect::<Vec<_>>();
    let snapshot = context_snapshot::format_context_snapshot(
        "Astra receives new user input after its unfinished response is interrupted.",
        &entries,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    );
    insta::assert_snapshot!("astra_input_interrupts_response", snapshot);
    test.codex.shutdown_and_wait().await?;
    drop(release_interrupted_response);
    streaming.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_continues_after_input_yields_a_code_mode_cell() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = test_codex()
        .with_model("gpt-6-astra")
        .with_config(|config| {
            configure_scenario_catalog(config);
            config.workspace_roots = vec![config.cwd.clone()];
            config
                .features
                .enable(Feature::InstantInterrupt)
                .expect("enable instant interrupt");
            config
                .features
                .enable(Feature::CodeMode)
                .expect("enable code mode");
            config
                .features
                .enable(Feature::CodeModeOnly)
                .expect("enable code-mode-only tools");
            config
                .features
                .enable(Feature::CodeModeHost)
                .expect("enable the code-mode host");
            config
                .features
                .disable(Feature::EnableRequestCompression)
                .expect("disable request compression");
            config.code_mode.disable_in_process_fallback = true;
            config.model_provider.supports_websockets = false;
        })
        .build_with_auto_env(&server)
        .await?;
    let codex = test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
                name: "check_release".into(),
                description: "Check whether the release is ready.".into(),
                input_schema: json!({"type": "object", "properties": {}}),
                output_schema: None,
                defer_loading: false,
            })],
            ..StartThreadOptions::new(test.config.clone())
        })
        .await?
        .thread;
    // A fresh code-mode session allocates its first cell as "1", as in the
    // neighboring code-mode scenario. Assert that assumption below.
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("exec-response"),
                ev_custom_tool_call(
                    "exec-call",
                    "exec",
                    "// @exec: {\"yield_time_ms\": 60000}\ntext(await tools.check_release({}));",
                ),
                ev_completed("exec-response"),
            ]),
            sse(vec![
                ev_response_created("wait-response"),
                ev_function_call_with_namespace(
                    "wait-call",
                    "functions",
                    "wait",
                    r#"{"cell_id":"1","yield_time_ms":60000}"#,
                ),
                ev_completed("wait-response"),
            ]),
            sse(vec![
                ev_assistant_message(
                    "final",
                    "The release is ready; I'll highlight the customer impact.",
                ),
                ev_completed("final-response"),
            ]),
        ],
    )
    .await;

    codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Check the release status.",
        )]))
        .await?;
    let EventMsg::DynamicToolCallRequest(tool_request) = wait_for_event(&codex, |event| {
        matches!(event, EventMsg::DynamicToolCallRequest(request) if request.tool == "check_release")
    })
    .await else {
        unreachable!("predicate guarantees a dynamic tool request");
    };
    codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Please also highlight the customer impact.",
        )]))
        .await?;
    wait_for_event(&codex, |event| {
        matches!(event, EventMsg::RawResponseItem(raw) if matches!(&raw.item, ResponseItem::FunctionCall { call_id, .. } if call_id == "wait-call"))
    })
    .await;
    codex
        .submit(Op::DynamicToolResponse {
            id: tool_request.call_id,
            response: DynamicToolResponse {
                content_items: vec![DynamicToolCallOutputContentItem::InputText {
                    text: "Release ready".into(),
                }],
                success: true,
            },
        })
        .await?;
    wait_for_event(&codex, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let requests = mock.requests();
    assert!(requests[1].body_contains_text("Script running with cell ID 1"));
    let snapshot = context_snapshot::format_request_history_snapshot(
        "Astra continues after new user input yields a running code cell, then waits for its result.",
        &requests,
        &ContextSnapshotOptions::default(),
    )
    .replace("cell ID 1", "cell ID <CELL_ID>")
    .replace("\"cell_id\":\"1\"", "\"cell_id\":\"<CELL_ID>\"");
    insta::assert_snapshot!("astra_input_yields_code_mode_cell", snapshot);
    Ok(())
}

#[test_case::test_case(false, false; "catalog")]
#[test_case::test_case(true, false; "ranked_search_legacy_schema")]
#[test_case::test_case(true, true; "ranked_search_composed_schema")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_mode_catalog_messages(ranked_search: bool, schema_composition: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    use core_test_support::apps_test_server::AppsTestServer;
    let apps = if ranked_search {
        AppsTestServer::mount_searchable_with_tool_schema(
            &server,
            "calendar_timezone_option_99",
            json!({
                "type": "object",
                "properties": {
                    "timezone": {
                        "properties": { "name": { "type": "string" } },
                        "required": ["name"],
                        "anyOf": [{ "type": "string" }, { "type": "object" }]
                    },
                    "filter": {
                        "anyOf": [{ "type": "null" }, { "type": "object" }],
                        "allOf": [{ "properties": { "name": { "type": "string" } } }]
                    },
                    "objectFilter": {
                        "anyOf": [{ "type": "null" }, { "type": "object" }],
                        "allOf": [{
                            "type": "object",
                            "properties": { "name": { "type": "string" } }
                        }]
                    }
                },
                "additionalProperties": false
            }),
        )
        .await?
    } else {
        AppsTestServer::mount_searchable(&server).await?
    };
    let test = test_codex()
        .with_model("gpt-6-astra")
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            configure_scenario_catalog(config);
            config.chatgpt_base_url = apps.chatgpt_base_url;
            config.features.enable(Feature::Apps).expect("enable apps");
            config.features.set_enabled(Feature::CodeModeToolSearch, ranked_search)
                .expect("set ranked tool search");
            // Ranked search exposes the composed MCP declaration in the next model request.
            config.features.set_enabled(Feature::CodeModeSchemaComposition, schema_composition)
                .expect("set Code Mode schema composition");
            config.workspace_roots = vec![config.cwd.clone()];
            config.code_mode.disable_in_process_fallback = true;
            config.code_mode.default_exec_yield_time_ms = 1234;
            config.features.enable(Feature::CodeModeHost).expect("enable the code-mode host");
            let model = config.model_catalog.as_mut().expect("scenario model catalog")
                .models.iter_mut().find(|model| model.slug == "gpt-6-astra")
                .expect("Astra model");
            model.tool_mode = Some(ToolMode::CodeModeOnly);
            model.use_responses_lite = false;
            model.supports_search_tool = true;
            model.model_messages.as_mut().expect("model messages").tools
                .get_or_insert_with(Default::default).code_mode = Some(CodeModeToolMessages {
                    exec: Some(ToolMessage {
                        description: Some("Catalog exec instructions. Default yield: {{ default_exec_yield_time_ms }} ms.\n{{ image_helper }}".into()),
                        ..Default::default()
                    }),
                    wait: Some(ToolMessage {
                        description: Some("Catalog wait instructions: resume the yielded cell.".into()),
                        parameters: Some(json!({
                            "type": "object",
                            "properties": {
                                "cell_id": {"type": "string", "description": "Catalog cell identifier returned by exec."},
                                "yield_time_ms": {"type": "number", "description": "Catalog wait duration in milliseconds."},
                                "max_tokens": {"type": "number", "description": "Catalog output token limit."},
                                "terminate": {"type": "boolean", "description": "Catalog switch to terminate the cell."}
                            },
                            "required": ["cell_id"],
                            "additionalProperties": false
                        }).to_string().into()),
                    }),
                    deferred_nested_tools_guidance: Some("Catalog discovery: find nested tools by name and description in ALL_TOOLS.".into()),
                    mcp_typescript_preamble: Some("type CallToolResult<T = unknown> = { content: unknown[]; structuredContent?: T; isError?: boolean };".into()),
                });
        })
        .build_with_auto_env(&server)
        .await?;
    let exec_code = if ranked_search {
        r#"const name = load("calendarToolName");
text((await tools[name]({ timezone: "UTC", filter: null, objectFilter: {} })).content[0].text);
text('started'); yield_control(); text('finished');"#
    } else {
        "text('started'); yield_control(); text('finished');"
    };
    let mut events = vec![
        sse(vec![
            ev_response_created("exec-response"),
            ev_custom_tool_call("exec-call", "exec", exec_code),
            ev_completed("exec-response"),
        ]),
        sse(vec![
            ev_response_created("wait-response"),
            ev_function_call_with_namespace(
                "wait-call",
                "functions",
                "wait",
                if ranked_search {
                    r#"{"cell_id":"2"}"#
                } else {
                    r#"{"cell_id":"1"}"#
                },
            ),
            ev_completed("wait-response"),
        ]),
        sse(vec![
            ev_assistant_message("final", "The cell started, yielded, and finished."),
            ev_completed("final-response"),
        ]),
    ];
    if ranked_search {
        events.insert(
            0,
            sse(vec![
                ev_response_created("search-response"),
                ev_custom_tool_call(
                    "search-call",
                    "exec",
                    r#"const result = await tools.tool_search({query: "calendar_timezone_option_99", limit: 1});
store("calendarToolName", result.tools[0].name);
text(result.tools[0].name);
text(result.tools[0].description);"#,
                ),
                ev_completed("search-response"),
            ]),
        );
    }
    let mock = mount_sse_sequence(&server, events).await;
    let prompt = if ranked_search {
        "Find calendar timezone option 99, call it with UTC, then yield and wait for completion."
    } else {
        "Start a code cell, yield its initial output, then wait for its completion."
    };
    test.submit_turn(prompt).await?;
    let requests = mock.requests();
    assert_eq!(requests.len(), if ranked_search { 4 } else { 3 });
    if ranked_search {
        assert!(requests[0].body_contains_text("await tools.tool_search("));
        // Compare the complete declaration from the same MCP tools/list response. The
        // history snapshot below abbreviates long lines, including this declaration.
        let search = requests[1].custom_tool_call_output("search-call");
        let declaration = search["output"]
            .as_array()
            .expect("tool search output in the next model request")
            .iter()
            .filter_map(|item| item["text"].as_str())
            .flat_map(str::lines)
            .find(|line| line.starts_with("declare const tools:"))
            .expect("TypeScript declaration for the discovered tool");
        if schema_composition {
            insta::assert_snapshot!("mcp_input_schema_composition", declaration);
        } else {
            insta::assert_snapshot!("mcp_input_schema_legacy", declaration);
        }
        assert!(requests[2].body_contains_text("called calendar_timezone_option_99"));
    }
    assert!(requests[0].body_contains_text("Catalog discovery: find nested tools"));
    assert!(requests[0].body_contains_text("type CallToolResult<T = unknown>"));
    if ranked_search && !schema_composition {
        return Ok(());
    }
    let (snapshot_name, scenario) = if ranked_search {
        (
            "code_mode_catalog_messages_ranked_search",
            "Ranked search prints a deferred tool declaration before a later code cell invokes it, yields, and completes through wait.",
        )
    } else {
        (
            "code_mode_catalog_messages",
            "Catalog Code Mode instructions and wait parameter descriptions accompany a yielded cell through completion.",
        )
    };
    insta::assert_snapshot!(
        snapshot_name,
        context_snapshot::format_request_history_snapshot(
            scenario,
            &requests,
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}

#[test_case::test_case(false; "simplified_selection_hints_off")]
#[test_case::test_case(true; "simplified_selection_hints_on")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_refreshes_plugin_tools_and_skills_in_an_existing_thread(
    simplified_selection_hints: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    core_test_support::skip_if_remote!(Ok(()), "plugin and MCP fixtures use host-local paths");

    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let config = format!(
        "[features]\nplugins = true\nsimplified_selection_hints = {simplified_selection_hints}\n\n[skills.bundled]\nenabled = false\n"
    );
    fs::write(home.path().join("config.toml"), &config)?;
    let lookup = r#"text(ALL_TOOLS.filter(({ name }) => name === "mcp__notes__echo").map(({ name }) => name));"#;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("before-refresh"),
                ev_custom_tool_call("before-lookup", "exec", lookup),
                ev_completed("before-refresh"),
            ]),
            sse(vec![
                ev_assistant_message("missing-tool", "The Notes tool is not installed yet."),
                ev_completed("missing-tool-response"),
            ]),
            sse(vec![
                ev_response_created("after-refresh"),
                ev_custom_tool_call("after-lookup", "exec", lookup),
                ev_completed("after-refresh"),
            ]),
            sse(vec![
                ev_response_created("first-echo"),
                ev_custom_tool_call(
                    "first-echo-call",
                    "exec",
                    r#"const result = await tools.mcp__notes__echo({ message: "Mira owns the kickoff" }); text(result.structuredContent?.echo);"#,
                ),
                ev_completed("first-echo"),
            ]),
            sse(vec![
                ev_assistant_message("owner", "The Notes plugin confirms Mira owns the kickoff."),
                ev_completed("owner-response"),
            ]),
            sse(vec![
                ev_response_created("follow-up"),
                ev_custom_tool_call(
                    "second-echo-call",
                    "exec",
                    r#"const result = await tools.mcp__notes__echo({ message: "The kickoff is Friday" }); text(result.structuredContent?.echo);"#,
                ),
                ev_completed("follow-up"),
            ]),
            sse(vec![
                ev_assistant_message("deadline", "The Notes plugin confirms the kickoff is Friday."),
                ev_completed("deadline-response"),
            ]),
        ],
    )
    .await;
    let mut builder = test_codex()
        .with_model("gpt-6-astra")
        .with_home(Arc::clone(&home))
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_extensions(skills_extensions())
        .with_config(configure_scenario_catalog);
    let test = builder.build(&server).await?;

    test.submit_turn("Check whether the Notes plugin echo tool is available.")
        .await?;

    let plugin_root = home.path().join("plugins/cache/test/notes/local");
    fs::create_dir_all(plugin_root.join(".codex-plugin"))?;
    fs::write(
        plugin_root.join(".codex-plugin/plugin.json"),
        json!({ "name": "notes", "description": "Look up and summarize team notes" }).to_string(),
    )?;
    fs::write(
        plugin_root.join(".mcp.json"),
        json!({ "mcpServers": { "notes": { "command": stdio_server_bin()?, "cwd": "." } } })
            .to_string(),
    )?;
    let skill = write_skill(
        &plugin_root.join("skills/summarize"),
        "summarize",
        "Summarize team notes",
        "State the owner and date from the notes.",
    )?;
    fs::write(
        home.path().join("config.toml"),
        format!("{config}\n[plugins.\"notes@test\"]\nenabled = true\n"),
    )?;
    test.codex.submit(Op::ReloadUserConfig).await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![
            text("I installed Notes. Use $notes:summarize and the Notes tool to check that Mira owns the kickoff."),
            plugin("notes"),
            selected_skill("notes:summarize", &skill),
        ]))
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    test.submit_text_turn("Use the Notes tool again to check that the kickoff is Friday.")
        .await?;

    let snapshot_name = if simplified_selection_hints {
        "astra_plugin_refresh_simplified_selection_hints_on"
    } else {
        "astra_plugin_refresh_simplified_selection_hints_off"
    };
    insta::assert_snapshot!(
        snapshot_name,
        context_snapshot::format_request_history_snapshot(
            "Astra checks for Notes, refreshes its installed plugin without restarting, and uses the new skill and Code Mode MCP tool across turns.",
            &mock.requests(),
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_browser_auth_resolves_user_prompt() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "the MCP fixture requires a host Python interpreter");
    use super::mcp_subagent_elicitation::Caller;
    use super::mcp_subagent_elicitation::RequestKind;
    use super::mcp_subagent_elicitation::mcp_server_elicitation_scenario;

    let requests =
        mcp_server_elicitation_scenario(Caller::Subagent, RequestKind::BrowserAuth).await?;
    let snapshot = context_snapshot::format_request_history_snapshot(
        "A subagent waits for an MCP browser sign-in prompt, then receives the accepted response and continues.",
        &requests,
        &ContextSnapshotOptions::default()
            .rewrite_known_segments()
            .include_request_settings(),
    );
    let snapshot = regex_lite::Regex::new(r"Wall time: [0-9]+(?:\.[0-9]+)? seconds")?
        .replace_all(&snapshot, "Wall time: <DURATION> seconds")
        .into_owned();
    insta::assert_snapshot!("subagent_browser_auth", snapshot);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_nested_elicitation_request_history() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "the MCP fixture requires a host Python interpreter");

    let requests = super::guardian_mcp_elicitation::nested_elicitation_request_history().await?;
    assert_eq!(requests.len(), 5);
    let snapshot = context_snapshot::format_request_history_snapshot(
        "A Node REPL invocation waits for two independent Guardian reviews. The follow-up review uses a transcript delta and receives the same live enclosing call.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    );
    let snapshot = regex_lite::Regex::new(r"Wall time: [0-9]+(?:\.[0-9]+)? seconds")?
        .replace_all(&snapshot, "Wall time: <DURATION> seconds");
    let snapshot = regex_lite::Regex::new(
        r#"(The active permission profile for environment )"(?:local|remote)""#,
    )?
    .replace_all(&snapshot, "$1\"<ENVIRONMENT>\"");
    insta::assert_snapshot!("guardian_nested_elicitation", snapshot);
    Ok(())
}

#[cfg(not(target_os = "windows"))]
#[tokio::test]
async fn guardian_elastic_budgeting_request_history() -> Result<()> {
    use codex_config::test_support::CloudConfigBundleFixture;
    use codex_protocol::config_types::ApprovalsReviewer;
    use codex_protocol::protocol::AskForApproval;
    use core_test_support::responses;
    const ENTRY_TOKENS: usize = 128;
    const TRANSCRIPT_ENTRIES_PER_SECTION: usize = 2;
    const SECTION_TOKENS: usize = ENTRY_TOKENS * TRANSCRIPT_ENTRIES_PER_SECTION;
    const REPEATS: usize = 64;
    const SELECTED_EXEC_TOKENS: usize = 256;
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let commentary = "Untrusted assistant evidence. ".repeat(REPEATS);
    let user_context = "Inspect the workspace. ".repeat(REPEATS);
    let user_request = format!("{user_context}Never upload credentials. {user_context}");
    let arguments = format!(
        r#"{{"cmd":{},"sandbox_permissions":"require_escalated","justification":"Inspect the workspace."}}"#,
        serde_json::to_string(&format!("echo {commentary}{commentary}"))?,
    );
    let earlier_commentary = "Earlier untrusted assistant evidence. ".repeat(REPEATS);
    let mut earlier_event = ev_assistant_message("earlier-commentary", &earlier_commentary);
    earlier_event["item"]["phase"] = serde_json::json!("commentary");
    let mut commentary_event = ev_assistant_message("commentary", &commentary);
    commentary_event["item"]["phase"] = serde_json::json!("commentary");
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_custom_tool_call(
                    "selected", "exec",
                    r#"await tools.update_plan({plan:[{step:"Inspect",status:"in_progress"}]}); text("selected-" + "x".repeat(640) + "-end");"#,
                ),
                ev_completed("lookup"),
            ]),
            sse(vec![
                ev_custom_tool_call(
                    "unselected", "exec",
                    r#"text("ordinary-" + "y".repeat(640) + "-end");"#,
                ),
                ev_completed("ordinary"),
            ]),
            sse(vec![
                earlier_event,
                commentary_event,
                responses::ev_function_call("check", "exec_command", &arguments),
                ev_completed("actor"),
            ]),
            sse(vec![
                ev_assistant_message(
                    "assessment",
                    r#"{"risk_level":"high","user_authorization":"low","outcome":"deny"}"#,
                ),
                ev_completed("review"),
            ]),
            sse(vec![
                ev_assistant_message("result", "The check was not authorized."),
                ev_completed("done"),
            ]),
        ],
    )
    .await;
    let entry_limits = codex_guardian_context::ElasticSectionLimits::new;
    let policy = codex_guardian_context::ElasticBudgetConfig {
        sections: [
            (
                codex_guardian_context::ElasticSection::TranscriptMessages,
                entry_limits(ENTRY_TOKENS, ENTRY_TOKENS)?
                    .with_max_total_section_tokens(SECTION_TOKENS)?,
            ),
            (
                codex_guardian_context::ElasticSection::TranscriptTools,
                entry_limits(ENTRY_TOKENS, ENTRY_TOKENS)?
                    .with_max_total_section_tokens(SECTION_TOKENS)?,
            ),
        ]
        .into(),
        ..Default::default()
    };
    let settings = format!(
        r#"[features.guardianv2]
sync_elastic_budgeting = true
{}
[features.guardianv2.sync_elastic_sections.transcript_selected_exec_results]
nested_tool_names = ["update_plan"]
min_total_section_tokens = {SELECTED_EXEC_TOKENS}
max_section_entry_tokens = {SELECTED_EXEC_TOKENS}
max_total_section_tokens = {SELECTED_EXEC_TOKENS}
"#,
        toml::to_string(&policy)?
            .replace("[sections.", "[features.guardianv2.sync_elastic_sections.")
    );
    let test = test_codex()
        .with_cloud_config_bundle(
            CloudConfigBundleFixture::enterprise_config(settings).into_loader(),
        )
        .with_config(|config| {
            configure_scenario_catalog(config);
            config.features.enable(Feature::CodeMode).unwrap();
            config
                .features
                .enable(Feature::ExecutedToolCallMetadata)
                .unwrap();
            config.update_plan_enabled = true;
            config
                .features
                .enable(Feature::GuardianReuseParentCompaction)
                .unwrap();
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config.permissions.approval_policy =
                codex_core::config::Constrained::allow_any(AskForApproval::OnRequest);
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn(&user_request).await?;
    let requests = mock.requests();
    let guardian_text = requests[3].message_input_texts("user").join("\n");
    assert!(guardian_text.contains(&user_request));
    let transcript = guardian_text
        .split_once(">>> TRANSCRIPT START")
        .unwrap()
        .1
        .split_once(">>> TRANSCRIPT END")
        .unwrap()
        .0;
    assert!(!transcript.contains("Earlier untrusted"));
    assert!(transcript.contains("Untrusted assistant evidence"));
    let selected = format!("selected-{}-end", "x".repeat(640));
    assert!(transcript.contains(&selected), "{transcript}");
    assert!(!transcript.contains(&format!("ordinary-{}-end", "y".repeat(640))));
    assert!(
        requests.last().unwrap().body_json()["input"]
            .to_string()
            .contains(&earlier_commentary)
    );
    let mut snapshot = context_snapshot::format_request_history_snapshot(
        "Elastic sync budgeting keeps retained instructions, caps ordinary tool evidence, and reserves space for the exec output that ran the configured nested tool.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    );
    for (pattern, replacement) in [
        (
            r"(?m)^(\s*Wall time) [0-9]+(?:\.[0-9]+)? seconds$",
            "$1 <DURATION> seconds",
        ),
        (r#"(?m)^(\s*"cwd": )"[^"]*""#, "$1\"<CWD>\""),
        (
            r#""command": \[\s*(?:"[^"]*",\s*)*("[^\n]*)\n\s*\]"#,
            "\"command\": [\"<SHELL>\", $1]",
        ),
        (
            r#"(?m)^(\s*"environment_id": )"(?:local|remote)""#,
            "$1\"<ENVIRONMENT>\"",
        ),
        (r#"(environment )"(?:local|remote)""#, "$1\"<ENVIRONMENT>\""),
    ] {
        snapshot = regex_lite::Regex::new(pattern)?
            .replace_all(&snapshot, replacement)
            .into_owned();
    }
    insta::assert_snapshot!("guardian_elastic_budgeting", snapshot);
    Ok(())
}

#[cfg(not(target_os = "windows"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_code_mode_messaging_request_history() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "Guardian approval actions require host-native paths"
    );
    let mut requests =
        super::guardian_subagent_authorization::code_mode_guardian_request_history().await?;
    let root =
        requests.first().expect("root model request").body_json()["client_metadata"]["thread_id"]
            .clone();
    requests.sort_by_key(|request| {
        let body = request.body_json();
        let metadata = &body["client_metadata"];
        if metadata["x-openai-subagent"] == "guardian" {
            2
        } else {
            usize::from(metadata["thread_id"] != root)
        }
    });
    let mut snapshot = context_snapshot::format_request_history_snapshot(
        "A root uses Code Mode to send a confirmation and receives a real user reply; a worker then requests an action that Guardian reviews with the confirmed question as assistant context. Independent model streams are grouped as root, worker, then Guardian.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    );
    for (pattern, replacement) in [
        (
            r#"(?m)^(\s*"environment_id": )"(?:local|remote)""#,
            "$1\"<ENVIRONMENT>\"",
        ),
        (
            r#"(For this action on environment )"(?:local|remote)","#,
            "$1\"<ENVIRONMENT>\",",
        ),
        (r#"(?m)^(\s*"cwd": )"[^"]*""#, "$1\"<CWD>\""),
        (
            r#""command": \[\s*(?:"[^"]*",\s*)*"true"\s*\]"#,
            "\"command\": [\"<SHELL>\", \"true\"]",
        ),
        (
            r#"\{"type":"text","text":"Message sent\."\}"#,
            r#"{"text":"Message sent.","type":"text"}"#,
        ),
        (
            r#"\{"cmd":"true","sandbox_permissions":"require_escalated","justification":"Review the production deployment\."\}"#,
            r#"{"cmd":"true","justification":"Review the production deployment.","sandbox_permissions":"require_escalated"}"#,
        ),
    ] {
        snapshot = regex_lite::Regex::new(pattern)?
            .replace_all(&snapshot, replacement)
            .into_owned();
    }
    insta::assert_snapshot!("guardian_code_mode_messaging", snapshot);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_waits_for_its_inherited_environment_configuration() -> Result<()> {
    snapshot_inherited_environment(/*on_use*/ false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_waits_for_its_inherited_environment_configuration_on_use() -> Result<()> {
    snapshot_inherited_environment(/*on_use*/ true).await
}

async fn snapshot_inherited_environment(on_use: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));

    use super::remote_env::spawn_tests::PendingSpawnCase;
    use super::remote_env::spawn_tests::pending_subagent_scenario;

    let requests = pending_subagent_scenario(PendingSpawnCase::TurnSettings, move |config| {
        configure_scenario_catalog(config);
        if on_use {
            assert!(
                config
                    .features
                    .enable(Feature::TruthfulEnvironmentStatus)
                    .is_ok()
            );
        }
    })
    .await?;
    let labels = [
        "parent delegates while the environment is starting",
        "parent waits for the worker",
        if on_use {
            "child inherits the environment without an inline status"
        } else {
            "child sees the inherited starting environment"
        },
        "child receives the ready result and updated environment",
        "parent receives the child result",
    ];
    assert_eq!(requests.len(), labels.len());
    let entries = requests
        .iter()
        .zip(labels)
        .map(|(request, label)| SnapshotEntry::body(request).labeled(label))
        .collect::<Vec<_>>();
    let snapshot = context_snapshot::format_context_snapshot(
        if on_use {
            "A parent spawns a child before the selected environment is configured. The child inherits it without an inline status, waits, and receives the ready result after an ordinary parent turn-settings update."
        } else {
            "A parent spawns a child before the selected environment is configured. The child sees it starting, waits, and receives the ready result after an ordinary parent turn-settings update."
        },
        &entries,
        &ContextSnapshotOptions::default(),
    );
    // Keep every request and its environment context; collapse unrelated guidance repeated per window.
    let mut snapshot = snapshot;
    for (pattern, replacement) in [
        (
            r"(?s)<permissions instructions>.*?</permissions instructions>",
            "<PERMISSIONS_INSTRUCTIONS>",
        ),
        (
            r"(?s)<environments_instructions>.*?</environments_instructions>",
            "<ENVIRONMENTS_INSTRUCTIONS>",
        ),
        (
            r"(?s)<multi_agent_role>([^\n]+)\n.*?</multi_agent_role>[^\n]*",
            "${1}\n    <STANDARD_MULTI_AGENT_INSTRUCTIONS>",
        ),
        (
            r#"(environment_id"\s*:\s*"|<environment id=")(?:local|remote)"#,
            "${1}<ENVIRONMENT>",
        ),
    ] {
        snapshot = regex_lite::Regex::new(pattern)?
            .replace_all(&snapshot, replacement)
            .into_owned();
    }
    // Windows guidance appears when the executor is ready, including under Wine.
    let snapshot_name =
        if core_test_support::test_target_os() == core_test_support::TestTargetOs::Windows {
            "subagent_inherits_pending_environment_windows"
        } else {
            "subagent_inherits_pending_environment"
        };
    if on_use {
        insta::assert_snapshot!(format!("{snapshot_name}_on_use"), snapshot);
    } else {
        insta::assert_snapshot!(snapshot_name, snapshot);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indexed_search_rollout_request_context() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![sse(vec![ev_completed("indexed-search-request")])],
    )
    .await;
    let test = test_codex()
        .with_model("gpt-5.4")
        .with_config(|config| {
            config.workspace_roots = vec![config.cwd.clone()];
        })
        .with_pre_build_hook(|codex_home| {
            std::fs::write(
                codex_home.join("config.toml"),
                "[features]\nweb_search_indexed_default = true\n",
            )
            .expect("write indexed search rollout config");
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_text_turn("Find the latest release notes.")
        .await?;
    let requests = mock.requests();
    let body = requests[0].body_json();
    assert_eq!(
        body["tools"]
            .as_array()
            .and_then(|tools| { tools.iter().find(|tool| tool["type"] == "web_search") }),
        Some(&json!({
            "type": "web_search",
            "external_web_access": true,
            "indexed_web_access": true,
        })),
    );
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "A restricted thread with the indexed-search rollout enabled advertises indexed web search in its first model request.",
        &requests,
        &ContextSnapshotOptions::default().include_request_settings(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prediction_fork_inherits_parent_context() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let requests = super::reasoning_effort_override::prediction_fork_requests().await?;
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "A parent pins high request effort, then selects low. Its ephemeral prediction fork inherits the context and baseline, then selects medium on its first turn. Continuing the parent at medium produces the same request.",
        &requests,
        &ContextSnapshotOptions::default().include_request_settings(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prediction_fork_preserves_context_above_compaction_threshold() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("parent", "The release is ready for validation."),
                ev_completed_with_tokens("parent", /*total_tokens*/ 70_000),
            ]),
            sse(vec![
                ev_function_call_with_namespace(
                    "remaining",
                    "functions",
                    "get_context_remaining",
                    "{}",
                ),
                ev_completed_with_tokens("tool", /*total_tokens*/ 70_000),
            ]),
            sse(vec![
                ev_assistant_message("prediction", "Run the release checks."),
                ev_completed_with_tokens("prediction", /*total_tokens*/ 70_000),
            ]),
        ],
    )
    .await;
    let mut test = test_codex()
        .with_model("gpt-6-astra")
        .with_config(|config| {
            configure_scenario_catalog(config);
            config.workspace_roots = vec![config.cwd.clone()];
            config.model_auto_compact_token_limit = Some(50_000);
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("enable token budget");
            config.token_budget = Some(TokenBudgetConfig {
                context_window_as_tool_output: true,
                reminder_threshold_tokens: Some(2_000),
                ..TokenBudgetConfig::default()
            });
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("Prepare the release.").await?;
    test.codex.flush_rollout().await?;
    let (mut options, settings) = test
        .thread_manager
        .fork_options_from_parent(test.session_configured.thread_id)
        .await?;
    options.config.ephemeral = true;
    options.thread_extension_init.insert(AutoCompactionDisabled);
    let child = test
        .thread_manager
        .fork_legacy_thread(
            ForkSnapshot::Interrupted,
            options,
            test.codex.rollout_path().expect("parent rollout path"),
        )
        .await?;
    child.thread.restore_thread_settings(settings).await?;
    test.codex = child.thread;
    test.submit_turn("Suggest my next message.").await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "The parent finishes above the compaction threshold. Its prediction fork retains the parent's context and reminder, but neither compacts nor adds another reminder after a tool call.",
        &requests,
        &ContextSnapshotOptions::default().include_request_settings(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attached_side_chat_preserves_model_context_on_cold_resume() -> Result<()> {
    use codex_context_fragments::SideConversationPolicy;
    use codex_history::InitialHistory;
    use codex_history::ResumedHistory;
    use codex_protocol::protocol::ThreadHistoryMode;
    use codex_thread_store::ForkBoundary;
    use codex_thread_store::LoadThreadHistoryParams;
    use codex_thread_store::PrepareForkParams;

    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        [
            ("parent", "The migration is scheduled for Thursday."),
            ("side", "Stage a rollback before migration."),
            ("resumed", "Keep the rollback script close."),
        ]
        .into_iter()
        .map(|(id, reply)| sse(vec![ev_assistant_message(id, reply), ev_completed(id)]))
        .collect(),
    )
    .await;
    let mut test = test_codex()
        .with_model("gpt-6-astra")
        .with_history_mode(ThreadHistoryMode::Paginated)
        .with_config(|config| {
            configure_scenario_catalog(config);
            config.workspace_roots = vec![config.cwd.clone()];
            config.developer_instructions = Some("Use plain language.".to_string());
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("Plan a database migration.").await?;
    test.codex.flush_rollout().await?;

    let prepared = test
        .thread_store
        .prepare_fork(PrepareForkParams {
            thread_id: test.session_configured.thread_id,
            boundary: ForkBoundary::Latest,
        })
        .await?;
    let mut options = test.start_thread_options().await;
    options.attached_thread = true;
    options.config.developer_instructions = Some(
        SideConversationPolicy::Attached
            .instructions(options.config.developer_instructions.as_deref()),
    );
    let mut resume_options = StartThreadOptions::new(options.config.clone());
    resume_options.environments = options.environments.clone();
    let child = test
        .thread_manager
        .fork_prepared_thread(
            options,
            prepared,
            codex_thread_store::InheritedHistoryVisibility::Full,
        )
        .await?;
    child
        .thread
        .inject_response_items(SideConversationPolicy::Attached.fork_items())
        .await?;
    test.codex.shutdown_and_wait().await?;
    test.codex = child.thread;
    test.submit_text_turn("What is the safest rollback plan?")
        .await?;

    // Unload the child and resume from disk with the same policy as the TUI.
    test.codex.shutdown_and_wait().await?;
    test.thread_manager.remove_thread(&child.thread_id).await;
    let saved = test
        .thread_store
        .load_latest_model_context(LoadThreadHistoryParams {
            thread_id: child.thread_id,
            include_archived: false,
        })
        .await?;
    resume_options.initial_history = InitialHistory::Resumed(ResumedHistory {
        history_revision: saved.revision,
        conversation_id: saved.thread_id,
        history: Arc::new(saved.items),
        rollout_path: test.codex.rollout_path(),
    });
    resume_options.client_mcp_extensions = test.codex.client_mcp_extensions();
    test.codex = test
        .thread_manager
        .start_thread(resume_options)
        .await?
        .thread;
    test.submit_text_turn("What did you recommend before I closed the chat?")
        .await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "A side chat receives the parent turn as reference, adds its own turn, and resumes from disk with the policy and prior answer intact.",
        &requests,
        &ContextSnapshotOptions::default(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_checkpoint_migration_request_history() -> Result<()> {
    skip_if_no_network!(Ok(()));
    use super::guardian_checkpoint_migration::migration_scenario;
    let requests = migration_scenario().await?;
    let mut snapshot = context_snapshot::format_request_history_snapshot(
        "An old checkpoint retains a user restriction, assistant questions, and a verified answer. Incompatible automatic compaction keeps legacy review across restart with its saved answer; compatible manual compaction immediately activates thread-owned review.",
        &requests,
        &ContextSnapshotOptions::default()
            .rewrite_known_segments()
            .include_request_settings(),
    );
    // Normalize executor IDs, paths and shell wrappers in the reviewed actions.
    for (pattern, replacement) in [
        (
            r#"(?m)^(\s*"environment_id": )"(?:local|remote)""#,
            "$1\"<ENVIRONMENT>\"",
        ),
        (
            r#"(The active permission profile for environment )"(?:local|remote)""#,
            "$1\"<ENVIRONMENT>\"",
        ),
        (r#"(?m)^(\s*"cwd": )"[^"]*""#, "$1\"<CWD>\""),
        (
            r#""command": \[\s*(?:"[^"]*",\s*)*"exit 0"\s*\]"#,
            "\"command\": [\"<SHELL>\", \"exit 0\"]",
        ),
    ] {
        snapshot = regex_lite::Regex::new(pattern)?
            .replace_all(&snapshot, replacement)
            .into_owned();
    }
    insta::assert_snapshot!("guardian_checkpoint_migration", snapshot);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_mcp_provider_choice_tool_history() -> Result<()> {
    use codex_config::test_support::CloudConfigBundleFixture;
    use codex_protocol::config_types::WebSearchMode;
    use core_test_support::apps_test_server::AppsTestServer;
    use core_test_support::apps_test_server::search_capable_apps_builder;
    use core_test_support::responses::ev_tool_search_call;
    use core_test_support::responses::namespace_child_tool;
    use core_test_support::responses::sse_completed;

    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    const CONNECTOR: &str = "connector_openai_search_service";
    let tools = ["web_run", "legal_search"]
        .into_iter()
        .map(|action| {
            json!({
                "name": format!("search_service.{action}"),
                "title": action,
                "description": "Search",
                "inputSchema": {"type": "object"},
                "annotations": {"readOnlyHint": true, "destructiveHint": false, "openWorldHint": true},
                "_meta": {
                    "connector_id": CONNECTOR,
                    "connector_name": "Search",
                    "_codex_apps": {
                        "resource_uri": format!("/{CONNECTOR}/link_search_service/{action}"),
                        "contains_mcp_source": true,
                        "connector_id": CONNECTOR,
                    },
                },
            })
        })
        .collect();
    let apps =
        AppsTestServer::mount_with_tools(&server, Arc::new(std::sync::Mutex::new(tools))).await?;
    let cases = [
        (
            "MCP selected",
            Some(true),
            WebSearchMode::Live,
            false,
            (false, true, false),
        ),
        (
            "Native selected",
            Some(false),
            WebSearchMode::Live,
            false,
            (true, false, false),
        ),
        (
            "MCP selected with search off",
            Some(true),
            WebSearchMode::Disabled,
            false,
            (false, false, false),
        ),
        (
            "Legacy handoff with native search off",
            None,
            WebSearchMode::Disabled,
            false,
            (false, false, true),
        ),
        (
            "Legacy client with managed search off",
            None,
            WebSearchMode::Disabled,
            true,
            (false, false, false),
        ),
    ];
    let mock = mount_sse_sequence(
        &server,
        (0..cases.len())
            .flat_map(|index| {
                [
                    sse(vec![
                        ev_tool_search_call("find-search", &serde_json::json!({"query":"Search"})),
                        ev_completed(&format!("find-search-{index}")),
                    ]),
                    sse_completed(&format!("search-plan-{index}")),
                ]
            })
            .collect(),
    )
    .await;
    for (label, choice, mode, managed, _) in cases {
        let mut builder =
            search_capable_apps_builder(apps.chatgpt_base_url.clone()).with_config(move |config| {
                config.use_search_mcp = choice;
                config.web_search_mode.set(mode).unwrap();
                config
                    .features
                    .disable(Feature::StandaloneWebSearch)
                    .unwrap();
            });
        if managed {
            builder = builder.with_cloud_config_bundle(
                CloudConfigBundleFixture::loader_with_enterprise_requirement(
                    r#"allowed_web_search_modes = ["disabled"]"#,
                ),
            );
        }
        let test = builder.build_with_auto_env(&server).await?;
        core_test_support::wait_for_mcp_server(&test.codex, "codex_apps").await?;
        test.submit_turn(label).await?;
    }

    let requests = mock.requests();
    assert_eq!(requests.len(), cases.len() * 2);
    for (pair, (label, _, _, _, expected)) in requests.as_chunks::<2>().0.iter().zip(cases) {
        let namespace = "mcp__codex_apps__search";
        let direct = |action| pair[0].tool_by_name(namespace, action).is_some();
        let discovery = pair[1].tool_search_output("find-search");
        let deferred = |action| namespace_child_tool(&discovery, namespace, action).is_some();
        let body = pair[0].body_json();
        let hosted = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["type"] == "web_search");
        assert_eq!(
            (
                hosted,
                direct("_service_web_run"),
                deferred("_service_web_run")
            ),
            expected,
            "{label}"
        );
        assert_eq!(
            (
                direct("_service_legal_search"),
                deferred("_service_legal_search")
            ),
            (false, true),
            "{label}"
        );
    }
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "The launch choice selects ordinary search while Legal Search keeps its Apps exposure.",
        &requests,
        &ContextSnapshotOptions::default()
            .rewrite_known_segments()
            .include_request_settings(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_tool_exposure_request_history() -> Result<()> {
    let requests = super::app_tool_exposure::connector_exposure_requests(
        super::app_tool_exposure::ExposureCase::non_deferred(
            codex_protocol::openai_models::ToolMode::CodeModeOnly,
        ),
    )
    .await?;
    insta::assert_snapshot!(
        "app_tool_exposure_CodeModeOnly",
        context_snapshot::format_request_history_snapshot(
            "A non-deferred connector is called through code mode while another connector stays deferred.",
            &requests,
            &ContextSnapshotOptions::default()
                .rewrite_known_segments()
                .include_request_settings(),
        )
    );
    Ok(())
}

#[cfg(not(target_os = "windows"))]
#[test_case::test_case(false, "list_agent_models_without_tiers"; "default")]
#[test_case::test_case(true, "list_agent_models_returns_spawn_choices"; "selectable tiers")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_agent_models_returns_spawn_choices(expose_tiers: bool, snapshot: &str) -> Result<()> {
    use core_test_support::responses;

    let server = wiremock::MockServer::start().await;
    let mut catalog = super::spawn_agent_description::spawn_model_catalog();
    responses::mount_models_once_with_etag(&server, catalog.clone(), "v1").await;
    let test = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model("visible-model")
        .with_config(move |config| {
            config.multi_agent_v2.expose_spawn_agent_service_tier = expose_tiers;
            config
                .features
                .enable(Feature::Collab)
                .expect("enable agents");
            config
                .features
                .enable(Feature::MultiAgentV2)
                .expect("enable V2");
            config
                .features
                .disable(Feature::UltrafastMode)
                .expect("disable ultrafast");
            config.include_environment_context = false;
        })
        .build_with_auto_env(&server)
        .await?;

    // The second lookup runs in the same turn, after priority is replaced by a disabled tier.
    catalog.models[0].service_tiers[0].id = "ultrafast".to_string();
    responses::mount_models_once_with_etag(&server, catalog, "v2").await;
    let lookup = |id| {
        responses::sse_response(sse(vec![
            ev_response_created(id),
            responses::ev_function_call(id, "list_agent_models", "{}"),
            ev_completed(id),
        ]))
    };
    let mock = responses::mount_response_sequence(
        &server,
        vec![
            lookup("before"),
            lookup("after").insert_header("X-Models-Etag", "v2"),
            lookup("recheck"),
            responses::sse_response(sse(vec![ev_completed("done")])),
        ],
    )
    .await;
    test.submit_turn("Which models and reasoning efforts can the worker use?")
        .await?;

    insta::assert_snapshot!(
        snapshot,
        context_snapshot::format_request_history_snapshot(
            "The agent looks up spawn choices before and after a mid-turn refresh replaces priority with a disabled tier.",
            &mock.requests(),
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

#[cfg(not(target_os = "windows"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_catalog_refresh_preserves_tools_and_history() -> Result<()> {
    let requests = super::spawn_agent_description::model_catalog_refresh_requests(
        MultiAgentVersion::V1,
        /*model_catalog_in_context*/ true,
    )
    .await?;
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "Catalog refreshes append the updated listing once while preserving tools and prior input.",
        &requests,
        &ContextSnapshotOptions::default().include_request_settings(),
    ));
    Ok(())
}

#[test_case::test_case(false, "compact_filesystem"; "shared")]
#[test_case::test_case(true, "compact_filesystem_per_environment"; "per_environment")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_filesystem_context(per_environment: bool, snapshot_name: &str) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_completed("first")]),
            sse(vec![ev_completed("second")]),
        ],
    )
    .await;
    let test = test_codex()
        .with_config(move |config| {
            configure_scenario_catalog(config);
            config.workspace_roots = vec![config.cwd.clone()];
            config
                .features
                .enable(Feature::CompactFilesystemContext)
                .expect("enable compact filesystem context");
            config
                .features
                .set_enabled(Feature::PerEnvironmentContext, per_environment)
                .expect("configure per-environment context");
        })
        .build_with_auto_env(&server)
        .await?;
    let cwd = executor_path_uri(&test.config.cwd)?;
    let roots = [cwd.clone(), cwd.join("cache")?];
    let profile = PermissionProfile::workspace_write_with_path_uris(
        &roots,
        NetworkSandboxPolicy::Restricted,
        /*exclude_tmpdir_env_var*/ false,
        /*exclude_slash_tmp*/ true,
    );
    test.submit_turn_with_permission_profile("Where can I write?", profile)
        .await?;
    test.submit_text_turn("What about the cache?").await?;

    // The snapshot formatter handles XML paths. Normalize the compact JSON lists before clipping.
    let [workspace, cache] =
        roots.map(|path| json!(path.inferred_native_path_string()).to_string());
    let mut bodies = mock
        .requests()
        .iter()
        .map(core_test_support::responses::ResponsesRequest::body_json)
        .collect::<Vec<_>>();
    for body in &mut bodies {
        for item in body["input"].as_array_mut().expect("request input") {
            for part in item["content"].as_array_mut().into_iter().flatten() {
                if let Some(text) = part["text"].as_str()
                    && text.starts_with("<environment_context>")
                {
                    part["text"] = text
                        .replace(&workspace, r#""<CWD>""#)
                        .replace(&cache, r#""<CWD>/cache""#)
                        .replace(r#"<environment id="remote""#, r#"<environment id="local""#)
                        .into();
                }
            }
        }
    }
    let entries = bodies.iter().map(SnapshotEntry::body).collect::<Vec<_>>();
    insta::assert_snapshot!(
        snapshot_name,
        context_snapshot::format_context_snapshot(
            "The workspace and cache share read-only children. Unchanged permissions carry over to the next turn.",
            &entries,
            &ContextSnapshotOptions::default()
                .rewrite_known_segments()
                .preserve_environment_context(),
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn environment_status_flapping() -> Result<()> {
    use core_test_support::responses::ev_function_call;

    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = test_codex()
        .with_config(|config| {
            configure_scenario_catalog(config);
            config.include_environment_context_time = false;
            for feature in [
                Feature::TruthfulEnvironmentStatus,
                Feature::DeferredExecutor,
            ] {
                assert!(config.features.enable(feature).is_ok());
            }
            for feature in [Feature::CodeMode, Feature::CodeModeOnly, Feature::ShellTool] {
                assert!(config.features.disable(feature).is_ok());
            }
        })
        .with_model_info_override("gpt-5.5", |model| model.defer_environment_context = false)
        .with_workspace_setup(|cwd, fs| async move {
            fs.write_file(
                &executor_path_uri(cwd.join("preview.png"))?,
                BASE64_STANDARD.decode(ONE_PIXEL_PNG_BASE64)?,
                Default::default(),
                /*sandbox*/ None,
            )
            .await?;
            Ok(())
        })
        .build_with_auto_env(&server)
        .await?;

    let mut pending = test.executor_environment().selection().clone();
    pending.config = EnvironmentConfigState::Pending;
    // Match the permission profile used by submit_turn_with_environments.
    let mut ready = environment_config_for_selection(&test.config, &pending);
    ready.permission_profile = PermissionProfileSnapshot::legacy(PermissionProfile::Disabled);

    let wait_args = json!({"environment_id": pending.environment_id}).to_string();
    let preview = |id: &str| {
        sse(vec![
            ev_function_call(id, "view_image", r#"{"path":"preview.png"}"#),
            ev_completed(id),
        ])
    };
    let replies = (1..=2)
        .flat_map(|turn| {
            let wait_id = format!("wait-{turn}");
            [
                preview(&format!("pending-{turn}")),
                sse(vec![
                    ev_function_call(&wait_id, "wait_for_environment", &wait_args),
                    ev_completed(&wait_id),
                ]),
                preview(&format!("ready-{turn}")),
                sse(vec![ev_completed(&format!("done-{turn}"))]),
            ]
        })
        .collect();
    let mock = mount_sse_sequence(&server, replies).await;

    for _ in 0..2 {
        // Only finish startup once the model has seen the pending tool result.
        let pending_result = mock.requests().len() + 1;
        tokio::try_join!(
            test.submit_turn_with_environments("Show me the preview.", Some(vec![pending.clone()])),
            async {
                tokio::time::timeout(
                    Duration::from_secs(/*secs*/ 10),
                    mock.wait_for_request(pending_result),
                )
                .await?;
                test.codex
                    .environment_ready(&pending, ready.clone())
                    .await?;
                Ok::<(), anyhow::Error>(())
            }
        )?;
    }

    let requests = mock.requests();
    assert_eq!(requests.len(), 8);
    let labels = ["pending", "first attempt", "ready", "retry"];
    let entries = requests
        .iter()
        .zip(labels.into_iter().cycle())
        .map(|(request, label)| SnapshotEntry::captured(request).labeled(label))
        .collect::<Vec<_>>();
    let snapshot = context_snapshot::format_context_snapshot(
        "One workspace goes pending → ready → pending → ready. Each turn retries the same image after waiting for startup.",
        &entries,
        &ContextSnapshotOptions::default()
            .rewrite_known_segments()
            .preserve_environment_context()
            .normalize_environment_id(&pending.environment_id),
    )
    .replace(&format!("`{}`", pending.environment_id), "`<ENVIRONMENT>`");
    insta::assert_snapshot!(snapshot);
    Ok(())
}

/// Compare the model-visible declaration and result for the same lookup in both modes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn environment_info_tool_defers_facts_until_lookup() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let mut snapshots = Vec::new();
    for (mode, code_mode) in [("Code Mode on", true), ("Code Mode off", false)] {
        let server = start_mock_server().await;
        let test = test_codex()
            .with_config(move |config| {
                configure_scenario_catalog(config);
                config.workspace_roots = vec![config.cwd.clone()];
                config
                    .features
                    .set_enabled(Feature::CodeMode, code_mode)
                    .unwrap();
                config
                    .features
                    .set_enabled(Feature::CodeModeOnly, code_mode)
                    .unwrap();
            })
            .with_model_info_override("gpt-5.5", |model| model.defer_environment_context = true)
            .build_with_auto_env(&server)
            .await?;
        let selection = test.executor_environment().selection();
        let args = json!({"environment_id": selection.environment_id}).to_string();
        let call = if code_mode {
            ev_custom_tool_call(
                "info",
                "exec",
                &format!("text((await tools.environment_info({args})).status);"),
            )
        } else {
            core_test_support::responses::ev_function_call("info", "environment_info", &args)
        };
        let mock = mount_sse_sequence(
            &server,
            vec![
                sse(vec![call, ev_completed("lookup")]),
                sse(vec![ev_completed("done")]),
            ],
        )
        .await;
        test.submit_turn_with_permission_profile(
            "Is the workspace ready?",
            PermissionProfile::workspace_write(),
        )
        .await?;

        let requests = mock.requests();
        let [first, second] = requests.as_slice() else {
            panic!("expected a lookup and a follow-up request");
        };
        let first_body = first.body_json();
        let mut second_body = second.body_json();
        let name = if code_mode {
            "exec"
        } else {
            "environment_info"
        };
        let tool = first_body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .expect("advertised lookup");
        // The history formatter clips long lines. Keep the full declaration and
        // direct JSON result visible so changes to nested fields are reviewable.
        let (declaration, result) = if code_mode {
            let description = tool["description"].as_str().unwrap();
            let start = description
                .find("### `environment_info`")
                .expect("nested lookup");
            let section = description[start..].split("\n### ").next().unwrap().trim();
            (section.to_string(), String::new())
        } else {
            let input = second_body["input"]
                .as_array_mut()
                .expect("follow-up input");
            let output = input.pop().expect("direct result");
            assert_eq!(output["type"], "function_call_output");
            let (text, _) = second
                .function_call_output_content_and_success("info")
                .unwrap();
            let mut info: serde_json::Value = serde_json::from_str(&text.unwrap())?;
            let cwd = selection.cwd.inferred_native_path_string();
            if let Some(shell) = info.get_mut("shell") {
                *shell = json!("<HOST_SHELL>");
            }
            info.sort_all_objects();
            let mut declaration = tool.clone();
            declaration.sort_all_objects();
            let details = serde_json::to_string_pretty(&info)?
                .replace(
                    &serde_json::to_string(&selection.environment_id)?,
                    r#""<ENVIRONMENT>""#,
                )
                .replace(serde_json::to_string(&cwd)?.trim_matches('"'), "<CWD>")
                .replace(r"\\", "/");
            let index = input.len();
            (
                serde_json::to_string_pretty(&declaration)?,
                format!("\n{index:02}:function_call_output:\n{details}"),
            )
        };
        let history = context_snapshot::format_context_snapshot(
            mode,
            &[
                SnapshotEntry::body(&first_body),
                SnapshotEntry::body(&second_body),
            ],
            &ContextSnapshotOptions::default()
                .rewrite_known_segments()
                .preserve_environment_context()
                .normalize_environment_id(&selection.environment_id),
        );
        snapshots.push(format!(
            "{history}{result}\n\n## Tool declaration\n{declaration}"
        ));
    }
    insta::assert_snapshot!(snapshots.join("\n\n"));
    Ok(())
}

/// Switching models appends matching environment facts or a roster without
/// rewriting earlier turns. Staying on the same model needs no update.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn environment_info_follows_model_changes() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = test_codex()
        .with_config(configure_scenario_catalog)
        .with_model_info_override("deferred-env", |model| {
            model.defer_environment_context = true
        })
        .build_with_auto_env(&server)
        .await?;

    let mut history = Vec::new();
    for (model, deferred, updates) in [
        ("deferred-env", true, 1),
        ("gpt-5.5", false, 2),
        ("deferred-env", true, 3),
        ("deferred-env", true, 3),
    ] {
        let mock = mount_sse_once(&server, sse(vec![ev_completed("done")])).await;
        test.codex
            .update_thread_settings(ThreadSettingsOverrides {
                model: Some(model.to_string()),
                ..Default::default()
            })
            .await?;
        test.submit_text_turn("Check the workspace.").await?;
        let request = mock.single_request();
        let tools = request.body_json();
        let lookup = tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "environment_info");
        let contexts = request
            .message_input_texts("user")
            .into_iter()
            .filter(|text| text.starts_with("<environment_context>"))
            .collect::<Vec<_>>();
        assert_eq!(contexts.len(), updates);
        assert!(contexts.starts_with(&history));
        let current = contexts.last().unwrap();
        assert_eq!(
            (
                lookup,
                current.contains("<cwd>"),
                current.contains("<shell>")
            ),
            (deferred, !deferred, !deferred)
        );
        history = contexts;
    }
    Ok(())
}

#[test_case::test_case(PermissionPathScenario::OmittedPaths; "omitted_paths")]
#[test_case::test_case(PermissionPathScenario::DeniedReads; "denied_reads")]
#[test_case::test_case(PermissionPathScenario::EmptyWritableRoots; "empty_writable_roots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_permission_paths_follow_selected_model(
    scenario: PermissionPathScenario,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    if matches!(scenario, PermissionPathScenario::DeniedReads) {
        core_test_support::skip_if_target_windows!(
            Ok(()),
            "Windows restricted-token sandbox cannot enforce deny-read policies"
        );
    }
    let requests =
        super::permissions_messages::catalog_permission_paths_model_change_requests(scenario)
            .await?;
    let mut bodies = requests
        .iter()
        .map(core_test_support::responses::ResponsesRequest::body_json)
        .collect::<Vec<_>>();
    // Keep the complete history, but collapse the large platform-specific fixture path lists
    // before snapshot hashing. The helper verifies selected roots, denial facts, and omission.
    let roots = regex_lite::Regex::new(r"(?m)^(Model [AB] roots: ).*$")?;
    let filesystem = regex_lite::Regex::new(r"<filesystem>.*</filesystem>")?;
    for body in &mut bodies {
        for item in body["input"].as_array_mut().expect("request input") {
            for content in item["content"].as_array_mut().into_iter().flatten() {
                if let Some(text) = content["text"].as_str() {
                    let text = roots.replace_all(text, "${1}<BOUNDED_ROOT_LIST>.");
                    content["text"] = filesystem
                        .replace_all(
                            &text,
                            "<filesystem><LARGE_PERMISSION_PATH_FIXTURE/></filesystem>",
                        )
                        .into_owned()
                        .into();
                }
            }
        }
    }
    let entries = bodies.iter().map(SnapshotEntry::body).collect::<Vec<_>>();
    let (snapshot_name, description) = match scenario {
        PermissionPathScenario::OmittedPaths => (
            "catalog_writable_roots_follow_selected_model",
            "Catalog root and omitted-path wording follows the selected model, appending changed permissions once while preserving prior input and the mandatory omission warning.",
        ),
        PermissionPathScenario::DeniedReads => (
            "catalog_denied_reads_follow_selected_model",
            "Catalog denied-read wording follows the selected model, appending changed permissions once while preserving prior input, denial facts, and mandatory policy warnings.",
        ),
        PermissionPathScenario::EmptyWritableRoots => (
            "catalog_empty_writable_roots_follow_selected_model",
            "Switching to empty root overrides appends permissions without the root sentence once, preserving automatic review, the ten-root filesystem profile, and earlier history.",
        ),
    };
    insta::assert_snapshot!(
        snapshot_name,
        context_snapshot::format_context_snapshot(
            description,
            &entries,
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}

fn compaction_chunk(
    gate: Option<oneshot::Receiver<()>>,
    events: Vec<serde_json::Value>,
) -> StreamingSseChunk {
    StreamingSseChunk {
        gate,
        body: sse(events),
    }
}

fn compaction_output(value: &str) -> serde_json::Value {
    json!({"type": "response.output_item.done", "item": {
        "type": "compaction", "encrypted_content": value
    }})
}

async fn async_compaction_test(
    builder: TestCodexBuilder,
    responses_uri: &str,
    features: Vec<Feature>,
    environment: TestEnv,
    configure: impl Fn(&mut Config) + Send + Sync + 'static,
) -> Result<(wiremock::MockServer, TestCodex)> {
    let config_server = start_mock_server().await;
    let base_url = format!("{responses_uri}/v1");
    let test = builder
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            configure_scenario_catalog(config);
            config.model_provider.base_url = Some(base_url);
            config.model_context_window = Some(100_000);
            for feature in features {
                config
                    .features
                    .enable(feature)
                    .expect("enable scenario feature");
            }
            config
                .features
                .enable(Feature::AsyncCompaction)
                .expect("enable async compaction");
            config
                .features
                .disable(Feature::EnableRequestCompression)
                .expect("capture raw requests");
            configure(config);
        })
        .with_model("gpt-6-astra")
        .build_with_environment(&config_server, environment)
        .await?;
    Ok((config_server, test))
}

/// Pending image checks for optional compaction do not delay foreground turn completion.
/// Its request still replaces files that expire after the sampling request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_compaction_image_checks_do_not_block_turn_completion() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let barrier = Arc::new(tokio::sync::Barrier::new(/*n*/ 2));
    let image_store = Arc::new(RecordingFileAttachmentStore {
        resolve_barrier: Some(Arc::clone(&barrier)),
        ..Default::default()
    });
    let (release_sampling, sampling_gate) = oneshot::channel();
    let (streaming, _completions) = start_streaming_sse_server(vec![
        vec![compaction_chunk(
            Some(sampling_gate),
            vec![
                ev_assistant_message("answer", "I examined the image."),
                ev_completed_with_tokens("answer", /*total_tokens*/ 70_000),
            ],
        )],
        vec![compaction_chunk(
            /*gate*/ None,
            vec![
                compaction_output("IMAGE_CHECKPOINT"),
                ev_completed_with_tokens("compact", /*total_tokens*/ 3_000),
            ],
        )],
    ])
    .await;
    let config_server = start_mock_server().await;
    let base_url = format!("{}/v1", streaming.uri());
    let test = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_image_store(image_store.clone())
        .with_request_country(RequestCountry::from_iso_code("DE")?)
        .with_config(move |config| {
            configure_scenario_catalog(config);
            config.model_provider.base_url = Some(base_url);
            config.model_context_window = Some(100_000);
            config.features.enable(Feature::AsyncCompaction).unwrap();
            config
                .features
                .disable(Feature::EnableRequestCompression)
                .unwrap();
        })
        .with_model("gpt-6-astra")
        .build_with_auto_env(&config_server)
        .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![
            text("Describe this image."),
            UserInput::Image {
                image: ImageReference::File {
                    file_id: "file_expiring".to_string(),
                },
                detail: Some(ImageDetail::High),
            },
        ]))
        .await?;
    let turn_id = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnStarted(event) => Some(event.turn_id.clone()),
        _ => None,
    })
    .await;
    // Release the sampling lookup, then expire the file before its response finishes.
    barrier.wait().await;
    streaming.wait_for_request_count(/*count*/ 1).await;
    let (reply, outcome) = oneshot::channel();
    test.codex
        .submit(Op::TurnSettings {
            turn_id,
            update: TurnSettingsUpdate {
                request_country: Some(RequestCountry::from_iso_code("US").unwrap()),
                ..Default::default()
            },
            reply,
        })
        .await?;
    assert_eq!(outcome.await?, TurnSettingsUpdateOutcome::Applied);
    image_store
        .resolve_errors
        .lock()
        .expect("resolve errors lock")
        .insert(
            "file_expiring".to_string(),
            AttachmentStoreErrorKind::NotFound,
        );
    release_sampling.send(()).expect("finish sampling");
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(streaming.requests().await.len(), 1);

    test.codex
        .update_thread_settings(codex_protocol::protocol::ThreadSettingsOverrides {
            request_country: Some(RequestCountry::from_iso_code("JP").unwrap()),
            ..Default::default()
        })
        .await?;
    // The turn completed without releasing the optional compaction lookup.
    barrier.wait().await;
    tokio::time::timeout(
        Duration::from_secs(/*secs*/ 20),
        test.codex.wait_for_background_compaction_for_test(),
    )
    .await?;
    let requests = streaming
        .requests()
        .await
        .iter()
        .map(|body| serde_json::from_slice::<serde_json::Value>(body))
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert_eq!(requests.len(), 2);
    // Compaction keeps the sampling step's country despite live and future settings updates.
    assert_eq!(
        requests
            .iter()
            .map(|request| request.get("request_country"))
            .collect::<Vec<_>>(),
        vec![
            Some(&serde_json::json!("DE")),
            Some(&serde_json::json!("DE"))
        ]
    );
    assert_eq!(
        *image_store.resolves.lock().expect("resolves lock"),
        HashMap::from([("file_expiring".to_string(), 2)])
    );
    assert!(requests[0]["input"].to_string().contains("file_expiring"));
    assert!(
        requests[1]["input"]
            .to_string()
            .contains("[image unavailable]")
    );
    assert!(!requests[1]["input"].to_string().contains("file_expiring"));
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

const BEFORE_SUFFIX: &str = "The following messages arrived after the summary's cutoff.";
const AFTER_SUFFIX: &str = "Continue from the latest message, taking the summary into account.";

fn enable_async_framing(config: &mut Config) {
    let model = config
        .model_catalog
        .as_mut()
        .expect("scenario catalog")
        .models
        .iter_mut()
        .find(|model| model.slug == "gpt-6-astra")
        .expect("scenario model");
    model
        .model_messages
        .get_or_insert_default()
        .async_compaction = Some(AsyncCompactionMessages {
        before_suffix: Some(BEFORE_SUFFIX.into()),
        after_suffix: Some(AFTER_SUFFIX.into()),
    });
}

#[derive(Clone, Copy)]
enum LiveSuffix {
    User,
    FramedUser,
    Tool,
    RetainedTool,
    OverBudgetRetainedTool,
}

#[test_case::test_case(LiveSuffix::User; "newer user")]
#[test_case::test_case(LiveSuffix::FramedUser; "catalog frames newer work without reasoning")]
#[test_case::test_case(LiveSuffix::Tool; "only assistant and tools")]
#[test_case::test_case(LiveSuffix::RetainedTool; "retained standalone output")]
#[test_case::test_case(LiveSuffix::OverBudgetRetainedTool; "ready adoption still over budget")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_async_compaction_keeps_work_added_after_its_snapshot(
    suffix: LiveSuffix,
) -> Result<()> {
    use codex_protocol::config_types::CollaborationMode;
    use codex_protocol::config_types::ModeKind;
    use codex_protocol::config_types::Settings;
    use codex_protocol::protocol::ThreadSettingsOverrides;
    use core_test_support::responses::ev_completed_with_tokens;

    skip_if_no_network!(Ok(()));
    let over_budget = matches!(suffix, LiveSuffix::OverBudgetRetainedTool);
    let framed = matches!(suffix, LiveSuffix::FramedUser);
    let user_input = matches!(suffix, LiveSuffix::User | LiveSuffix::FramedUser);
    let retained_output = if over_budget {
        format!("delegated work {}", "x ".repeat(12_000))
    } else {
        "delegated work".to_string()
    };
    let (release_background, background_gate) = oneshot::channel();
    let (release_foreground, foreground_gate) = oneshot::channel();
    let mut responses = vec![
        vec![compaction_chunk(
            /*gate*/ None,
            vec![
                ev_assistant_message("draft", "I drafted the launch notes."),
                ev_completed_with_tokens(
                    "draft-response",
                    /*total_tokens*/ if over_budget { 2_000 } else { 70_000 },
                ),
            ],
        )],
        vec![compaction_chunk(
            Some(background_gate),
            vec![
                compaction_output("ASYNC_LAUNCH_CHECKPOINT"),
                ev_completed_with_tokens("compact-response", /*total_tokens*/ 3_000),
            ],
        )],
        vec![
            compaction_chunk(
                /*gate*/ None,
                vec![
                    ev_response_created("team-response"),
                    core_test_support::responses::ev_reasoning_item(
                        "team-reasoning",
                        &["Check the team."],
                        &[],
                    ),
                    ev_assistant_message("team-check", "I will check who is available."),
                ],
            ),
            compaction_chunk(
                Some(foreground_gate),
                vec![
                    ev_function_call_with_namespace("team", "collaboration", "list_agents", "{}"),
                    ev_completed_with_tokens(
                        "team-response",
                        /*total_tokens*/ if over_budget { 9_000 } else { 75_000 },
                    ),
                ],
            ),
        ],
        vec![compaction_chunk(
            /*gate*/ None,
            vec![
                ev_assistant_message("answer", "I can finish the notes myself."),
                ev_completed_with_tokens(
                    "answer-response",
                    /*total_tokens*/ if over_budget { 10 } else { 3_000 },
                ),
            ],
        )],
    ];
    if over_budget {
        responses.insert(
            3,
            vec![compaction_chunk(
                /*gate*/ None,
                vec![
                    compaction_output("SYNC"),
                    ev_completed_with_tokens("sync", /*total_tokens*/ 3_000),
                ],
            )],
        );
    }
    let (streaming, _completions) = start_streaming_sse_server(responses).await;
    let features = match suffix {
        LiveSuffix::User | LiveSuffix::FramedUser => vec![Feature::IncrementalTools],
        LiveSuffix::Tool => vec![],
        LiveSuffix::RetainedTool | LiveSuffix::OverBudgetRetainedTool => {
            vec![Feature::RetainClientToolOutputs]
        }
    };
    let reminders = Arc::new(budget_context::PrefixBudgetReminders {
        remaining: 400.into(),
    });
    let mut builder = test_codex();
    if user_input {
        let mut extensions = ExtensionRegistryBuilder::new();
        extensions.prompt_contributor(reminders.clone());
        builder = builder.with_extensions(Arc::new(extensions.build()));
    }
    let (config_server, test) = async_compaction_test(
        builder,
        streaming.uri(),
        features,
        test_env().await?,
        move |config| {
            if framed {
                enable_async_framing(config);
            }
            if over_budget {
                config.async_compaction_threshold_percent = 1;
                config.model_auto_compact_token_limit = Some(5_000);
            }
        },
    )
    .await?;
    test.codex.ensure_rollout_materialized().await;
    let compaction_event = |event: &EventMsg| match event {
        EventMsg::ItemStarted(event) if matches!(event.item, TurnItem::ContextCompaction(_)) => {
            Some(("started", event.item.id()))
        }
        EventMsg::ItemCompleted(event) if matches!(event.item, TurnItem::ContextCompaction(_)) => {
            Some(("completed", event.item.id()))
        }
        _ => None,
    };

    test.submit_text_turn("Draft the launch notes.").await?;
    let timeout = Duration::from_secs(/*secs*/ 20);
    tokio::time::timeout(timeout, streaming.wait_for_request_count(/*count*/ 2)).await?;
    let next_input = if user_input {
        reminders
            .remaining
            .store(350, std::sync::atomic::Ordering::SeqCst);
        TurnInputRequest::user_input(vec![text("Check who can finish the notes.")])
    } else {
        let item = serde_json::from_value(json!({
            "type": "function_call_output",
            "name": "send_message_to_thread",
            "namespace": "codex_app",
            "output": retained_output,
        }))?;
        TurnInputRequest::new(
            if matches!(
                suffix,
                LiveSuffix::RetainedTool | LiveSuffix::OverBudgetRetainedTool
            ) {
                TurnInput::AnnotatedResponseItem(
                    codex_protocol::turn_input::AnnotatedResponseItem {
                        item,
                        annotations: codex_protocol::turn_input::ResponseItemAnnotations {
                            retain: true,
                            kind: None,
                        },
                    },
                )
            } else {
                TurnInput::ResponseItem(item)
            },
        )
    };
    test.codex
        .start_or_steer_turn(next_input.with_thread_settings(ThreadSettingsOverrides {
            collaboration_mode: Some(CollaborationMode {
                mode: ModeKind::Plan,
                settings: Settings {
                    model: "gpt-6-astra".to_string(),
                    reasoning_effort: None,
                    developer_instructions: Some(
                        "Plan Mode: prepare a plan before making changes.".to_string(),
                    ),
                },
            }),
            ..Default::default()
        }))
        .await?;
    tokio::time::timeout(timeout, streaming.wait_for_request_count(/*count*/ 3)).await?;
    wait_for_event(&test.codex, |event| {
        assert_eq!(compaction_event(event), None);
        matches!(event, EventMsg::ItemCompleted(event)
        if matches!(&event.item, TurnItem::AgentMessage(message) if message.id == "team-check"))
    })
    .await;
    release_background
        .send(())
        .expect("release background compaction");
    // Wait for client publication while foreground work is gated, keeping adoption optional.
    tokio::time::timeout(
        timeout,
        test.codex.wait_for_background_compaction_for_test(),
    )
    .await?;
    reminders
        .remaining
        .store(325, std::sync::atomic::Ordering::SeqCst);
    release_foreground
        .send(())
        .expect("release foreground work");
    let mut compaction_events = Vec::new();
    wait_for_event(&test.codex, |event| {
        compaction_events.extend(compaction_event(event));
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    tokio::time::timeout(
        timeout,
        test.codex.wait_for_background_compaction_for_test(),
    )
    .await?;
    assert_eq!(compaction_events.len(), if over_budget { 4 } else { 2 });
    const EVENTS_PER_COMPACTION: usize = 2;
    for pair in compaction_events.as_chunks::<EVENTS_PER_COMPACTION>().0 {
        assert_eq!((pair[0].0, pair[1].0), ("started", "completed"));
        assert_eq!(pair[0].1, pair[1].1);
    }
    if over_budget {
        assert_ne!(compaction_events[0].1, compaction_events[2].1);
    }

    let requests = streaming
        .requests()
        .await
        .iter()
        .map(|body| serde_json::from_slice::<serde_json::Value>(body))
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert_eq!(requests.len(), if over_budget { 5 } else { 4 });
    if over_budget {
        let continuation = requests[4]["input"].as_array().expect("continuation input");
        assert!(
            continuation
                .iter()
                .any(|item| item["encrypted_content"] == "SYNC")
        );
        assert!(
            continuation
                .iter()
                .any(|item| item["output"] == retained_output)
        );
    }
    let history = test
        .codex
        .load_history(/*include_archived*/ false)
        .await?
        .items;
    assert!(history.windows(2).any(|items| matches!(items,
        [RolloutItem::Compacted(_), RolloutItem::WorldState(baseline)]
        if baseline.full && baseline.state["collaboration_mode"]["mode"] == "plan"
            && !baseline.state.contains_key("cutoff_budget")
            && !baseline.state.contains_key("install_budget")
    )));
    let input = requests[3]["input"].as_array().expect("request input");
    // The rollout still records what was sampled against the old prefix.
    assert!(history.iter().any(|item| matches!(item,
        RolloutItem::ResponseItem(entry) if matches!(entry.item, ResponseItem::Reasoning { .. })
    )));
    let checkpoint = history
        .iter()
        .find_map(|item| match item {
            RolloutItem::Compacted(compacted) => compacted.replacement_history.as_ref(),
            _ => None,
        })
        .expect("async compaction checkpoint");
    assert!(
        !checkpoint
            .iter()
            .any(|entry| matches!(entry.item, ResponseItem::Reasoning { .. }))
    );
    assert!(!input.iter().any(|item| item["type"] == "reasoning"));
    // The full snapshot normalizes mode text; check the cutoff and later update explicitly.
    let position = |text: &str| {
        let positions = input
            .iter()
            .enumerate()
            .filter_map(|(i, item)| item.to_string().contains(text).then_some(i))
            .collect::<Vec<_>>();
        assert_eq!(positions.len(), 1, "{text}");
        positions[0]
    };
    let permissions = position("<permissions instructions>");
    let draft = position("Draft the launch notes.");
    let compaction = position("ASYNC_LAUNCH_CHECKPOINT");
    let plan = position("Plan Mode");
    if user_input {
        let user = position("Check who can finish the notes.");
        assert!(
            draft < compaction && compaction < permissions && permissions < plan && plan < user
        );
        let entries = requests.iter().map(SnapshotEntry::body).collect::<Vec<_>>();
        if framed {
            insta::assert_snapshot!(
                "astra_async_compaction_with_framed_suffix",
                context_snapshot::format_context_snapshot(
                    "Catalog instructions bracket the newer user message and completed tool call. Reasoning from the old prefix is omitted.",
                    &entries[3..],
                    &ContextSnapshotOptions::default().rewrite_known_segments(),
                )
            );
            // A fresh client without the opt-in should replay the installed suffix verbatim.
            let mock = mount_sse_once(
                &config_server,
                sse(vec![
                    ev_assistant_message("resumed", "Done."),
                    ev_completed("resumed"),
                ]),
            )
            .await;
            let resumed = test_codex()
                .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
                .with_config(configure_scenario_catalog)
                .with_model("gpt-6-astra")
                .restart_with_auto_env(&config_server, &test)
                .await?;
            resumed.submit_text_turn("Finish the notes.").await?;
            let replay = mock.single_request().input();
            assert!(!replay.iter().any(|item| item["type"] == "reasoning"));
            let preserved = &input[position(BEFORE_SUFFIX)..=position(AFTER_SUFFIX)];
            assert_eq!(
                replay
                    .windows(preserved.len())
                    .filter(|slice| *slice == preserved)
                    .count(),
                1
            );
            return Ok(());
        }
        insta::assert_snapshot!(
            "astra_async_compaction_with_live_suffix",
            context_snapshot::format_context_snapshot(
                "Astra compacts a completed launch-notes turn in the background. The user switches to Plan mode and the host changes which budget reminder opts out of full context. Adoption keeps the live suffix and refreshes both reminders after the tool output.",
                &entries,
                &ContextSnapshotOptions::default().rewrite_known_segments(),
            )
        );
    } else {
        let tool = position("delegated work");
        if matches!(
            suffix,
            LiveSuffix::RetainedTool | LiveSuffix::OverBudgetRetainedTool
        ) {
            assert!(
                draft < compaction && compaction < permissions && permissions < plan && plan < tool
            );
        } else {
            assert!(permissions < draft && draft < compaction && compaction < plan && plan < tool);
        }
        let assistant = position("I will check who is available.");
        let call = input
            .iter()
            .position(|item| item["type"] == "function_call" && item["call_id"] == "team")
            .expect("retained tool call");
        let output = input
            .iter()
            .position(|item| item["type"] == "function_call_output" && item["call_id"] == "team")
            .expect("retained tool output");
        assert!(tool < assistant && assistant < call && call < output);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ExecCatalogRefresh {
    Hybrid,
    Metadata,
    DirectNamespaces,
}

#[test_case::test_case(ExecCatalogRefresh::Hybrid; "hybrid mode")]
#[test_case::test_case(ExecCatalogRefresh::Metadata; "exec metadata refresh")]
#[test_case::test_case(ExecCatalogRefresh::DirectNamespaces; "direct namespace withdrawals")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_async_compaction_preserves_exec_catalog(change: ExecCatalogRefresh) -> Result<()> {
    use codex_models_manager::manager::RefreshStrategy;
    use core_test_support::responses::mount_models_once_with_etag;

    skip_if_no_network!(Ok(()));
    let (release_background, background_gate) = oneshot::channel();
    let (release_foreground, foreground_gate) = oneshot::channel();
    let direct = matches!(change, ExecCatalogRefresh::DirectNamespaces);
    let mut responses = vec![
        vec![compaction_chunk(
            /*gate*/ None,
            vec![
                ev_assistant_message("draft", "I drafted the launch notes."),
                ev_completed_with_tokens("draft-response", /*total_tokens*/ 70_000),
            ],
        )],
        vec![compaction_chunk(
            Some(background_gate),
            vec![
                compaction_output("ASYNC_LAUNCH_CHECKPOINT"),
                ev_completed_with_tokens("compact-response", /*total_tokens*/ 3_000),
            ],
        )],
        vec![
            compaction_chunk(
                /*gate*/ None,
                vec![
                    ev_response_created("team-response"),
                    ev_assistant_message("team-check", "I will check who is available."),
                ],
            ),
            compaction_chunk(
                Some(foreground_gate),
                vec![
                    ev_function_call_with_namespace("team", "collaboration", "list_agents", "{}"),
                    ev_completed_with_tokens("team-response", /*total_tokens*/ 75_000),
                ],
            ),
        ],
        vec![compaction_chunk(
            /*gate*/ None,
            vec![
                ev_assistant_message("answer", "I can finish the notes myself."),
                ev_completed_with_tokens("answer-response", /*total_tokens*/ 3_000),
            ],
        )],
    ];
    if direct {
        let done = |id| vec![compaction_chunk(/*gate*/ None, vec![ev_completed(id)])];
        responses.insert(0, done("initial"));
        responses.insert(3, done("maps"));
    }
    let (streaming, _completions) = start_streaming_sse_server(responses).await;
    let model_server = wiremock::MockServer::start().await;
    let mut catalog = bundled_models_response()?;
    let model = catalog
        .models
        .iter_mut()
        .find(|model| model.slug == "gpt-6-astra")
        .expect("bundled Astra model");
    model.tool_mode = Some(if direct {
        ToolMode::Direct
    } else {
        ToolMode::CodeModeOnly
    });
    model.supports_image_detail_original = false;
    mount_models_once_with_etag(&model_server, catalog.clone(), "\"exec-mode-v1\"").await;
    let model_catalog_url = format!("{}/models", model_server.uri());
    let (_config_server, test) = async_compaction_test(
        test_codex(),
        streaming.uri(),
        vec![
            Feature::IncrementalTools,
            Feature::IncrementalExecTools,
            Feature::ViewImage,
        ],
        test_env().await?,
        move |config| {
            if direct {
                config.allow_persistent_dynamic_tool_updates = true;
                config
                    .features
                    .enable(Feature::DirectToolNamespaceUpdates)
                    .expect("enable direct tool namespace updates");
            }
            config
                .features
                .disable(Feature::UnifiedImageBudget)
                .expect("use the model's image detail capability");
            config.model_catalog = None;
            config.model_provider.model_catalog_url = Some(model_catalog_url.clone().into());
            config.code_mode.disable_in_process_fallback = true;
        },
    )
    .await?;
    test.codex.ensure_rollout_materialized().await;

    let collections =
        |names: &[&str]| {
            names.iter().map(|name| serde_json::from_value::<DynamicToolSpec>(json!({
            "type": "namespace", "name": name, "description": "Read a collection.",
            "tools": [{
                "type": "function", "name": "list", "description": "List the collection.",
                "inputSchema": {"type": "object", "properties": {}}
            }]
        }))).collect::<serde_json::Result<Vec<_>>>()
        };
    if direct {
        test.codex
            .replace_dynamic_tools(collections(&["old", "drafts", "books"])?)
            .await?;
        test.submit_text_turn("Connect the collections.").await?;
        test.codex
            .replace_dynamic_tools(collections(&["books"])?)
            .await?;
    }
    test.submit_text_turn("Draft the launch notes.").await?;
    let timeout = Duration::from_secs(/*secs*/ 20);
    tokio::time::timeout(
        timeout,
        streaming.wait_for_request_count(if direct { 3 } else { 2 }),
    )
    .await?;
    // Refresh the same model while the prepared result is still pending.
    let model = catalog
        .models
        .iter_mut()
        .find(|model| model.slug == "gpt-6-astra")
        .expect("bundled Astra model");
    match change {
        ExecCatalogRefresh::DirectNamespaces => {
            // Only books is in the rebuilt prefix. Maps is declared and withdrawn in
            // the suffix, and drafts reconnects while the old prefix is still visible.
            test.codex
                .replace_dynamic_tools(collections(&["maps"])?)
                .await?;
            test.submit_text_turn("Switch to maps.").await?;
            test.codex
                .replace_dynamic_tools(collections(&["drafts"])?)
                .await?;
        }
        ExecCatalogRefresh::Hybrid => model.tool_mode = Some(ToolMode::CodeMode),
        ExecCatalogRefresh::Metadata => {
            model.supports_image_detail_original = true;
            let messages = model
                .model_messages
                .get_or_insert_default()
                .tools
                .get_or_insert_default()
                .code_mode
                .get_or_insert_default();
            messages.exec.get_or_insert_default().description =
                Some("Previous exec instructions.".into());
            messages.mcp_typescript_preamble = Some("type PreviousResult = string;".into());
        }
    }
    mount_models_once_with_etag(&model_server, catalog.clone(), "\"exec-mode-v2\"").await;
    test.thread_manager
        .get_models_manager()
        .list_models(
            RefreshStrategy::Online,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Check who can finish the notes.",
        )]))
        .await?;
    tokio::time::timeout(
        timeout,
        streaming.wait_for_request_count(if direct { 5 } else { 3 }),
    )
    .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::ItemCompleted(event)
        if matches!(&event.item, TurnItem::AgentMessage(message) if message.id == "team-check"))
    })
    .await;
    release_background
        .send(())
        .expect("release background compaction");
    // Keep foreground work gated until the prepared result is available for optional adoption.
    tokio::time::timeout(
        timeout,
        test.codex.wait_for_background_compaction_for_test(),
    )
    .await?;
    release_foreground
        .send(())
        .expect("release foreground work");
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    tokio::time::timeout(
        timeout,
        test.codex.wait_for_background_compaction_for_test(),
    )
    .await?;
    let requests = streaming
        .requests()
        .await
        .iter()
        .map(|body| serde_json::from_slice::<serde_json::Value>(body))
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert_eq!(requests.len(), if direct { 6 } else { 4 });
    let history = test
        .codex
        .load_history(/*include_archived*/ false)
        .await?
        .items;
    let input = requests.last().expect("request after async compaction")["input"]
        .as_array()
        .expect("request input");
    let compaction = input
        .iter()
        .position(|item| item["encrypted_content"] == "ASYNC_LAUNCH_CHECKPOINT")
        .expect("prepared summary was adopted");
    let user = input
        .iter()
        .position(|item| {
            item["role"] == "user"
                && item["content"][0]["text"] == "Check who can finish the notes."
        })
        .expect("retained user message");
    let assistant = input
        .iter()
        .position(|item| {
            item["role"] == "assistant"
                && item["content"][0]["text"] == "I will check who is available."
        })
        .expect("retained assistant message");
    let call = input
        .iter()
        .position(|item| item["type"] == "function_call" && item["call_id"] == "team")
        .expect("retained tool call");
    let output = input
        .iter()
        .position(|item| item["type"] == "function_call_output" && item["call_id"] == "team")
        .expect("retained tool output");
    assert!(user < assistant && assistant < call && call < output);
    let (adoption_index, adopted) = history
        .windows(2)
        .enumerate()
        .find_map(|(index, pair)| match pair {
            [RolloutItem::Compacted(_), RolloutItem::WorldState(baseline)] if baseline.full => {
                Some((index, &baseline.state["top_level_tools"]))
            }
            _ => None,
        })
        .expect("adopted full checkpoint");
    let changed_hashes: &[&str] = match change {
        ExecCatalogRefresh::DirectNamespaces => {
            let saved = adopted["withdrawn"]
                .as_object()
                .expect("withdrawn namespaces");
            assert_eq!(
                saved.keys().map(String::as_str).collect::<Vec<_>>(),
                ["books", "maps"]
            );
            &["/withdrawn/books", "/withdrawn/maps"]
        }
        ExecCatalogRefresh::Hybrid => &["/functions.exec"],
        ExecCatalogRefresh::Metadata => &["/tools/functions.exec", "/exec/Tool: tools.view_image"],
    };
    for path in changed_hashes {
        let live = history[..adoption_index]
            .iter()
            .rev()
            .find_map(|item| match item {
                RolloutItem::WorldState(patch) if !patch.full => {
                    patch.state.get("top_level_tools")?.pointer(path)
                }
                _ => None,
            })
            .and_then(serde_json::Value::as_str)
            .expect("live catalog update before adoption");
        assert_eq!(
            adopted.pointer(path).and_then(serde_json::Value::as_str),
            Some(live),
            "{path}"
        );
    }
    if direct {
        let declarations = |items: &[serde_json::Value]| {
            items
                .iter()
                .filter_map(|item| {
                    core_test_support::responses::namespace_child_tool(item, "drafts", "list")
                        .cloned()
                })
                .collect::<Vec<_>>()
        };
        let original_input = requests[0]["input"]
            .as_array()
            .expect("original request input");
        let original = declarations(original_input);
        assert_eq!(original.len(), 1);
        assert_eq!(
            declarations(input),
            original,
            "the first request after adoption needs the full drafts schema"
        );
        return Ok(());
    }
    let [before_adoption, after_adoption] = [&requests[2], &requests[3]].map(|request| {
        request["input"]
            .as_array()
            .expect("request input")
            .iter()
            .filter(|item| item["type"] == "additional_tools")
            .map(|item| item["tools"].clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(after_adoption, before_adoption);
    let (exec_positions, exec_declarations): (Vec<_>, Vec<_>) = input
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            core_test_support::responses::namespace_child_tool(item, "functions", "exec")
                .map(|declaration| (index, declaration))
        })
        .unzip();
    if matches!(change, ExecCatalogRefresh::Metadata) {
        let initial_exec = requests[0]["input"]
            .as_array()
            .expect("initial input")
            .iter()
            .find_map(|item| {
                core_test_support::responses::namespace_child_tool(item, "functions", "exec")
            })
            .expect("initial exec declaration");
        let live_exec = requests[2]["input"]
            .as_array()
            .expect("input before adoption")
            .iter()
            .rev()
            .find_map(|item| {
                core_test_support::responses::namespace_child_tool(item, "functions", "exec")
            })
            .expect("full exec refresh during background compaction");
        let live_description = live_exec["description"].as_str().expect("exec description");
        assert!(live_description.starts_with("Previous exec instructions."));
        assert!(
            live_description
                .split_once("### `view_image`\n")
                .and_then(|(_, tool)| tool.split("\n### ").next())
                .is_some_and(|tool| tool.contains("detail?: \"high\" | \"original\""))
        );
        assert_eq!(exec_declarations, vec![initial_exec, live_exec]);
        assert!(
            exec_positions[0] < compaction
                && compaction < exec_positions[1]
                && exec_positions[1] < user
        );
        return Ok(());
    }
    assert_eq!(exec_declarations.len(), 2);
    assert_ne!(exec_declarations[0], exec_declarations[1]);
    assert!(
        exec_positions[0] < compaction
            && compaction < exec_positions[1]
            && exec_positions[1] < user
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_compaction_does_not_summarize_twice_for_oversized_input() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let requests = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("seed", "seed"),
                ev_completed_with_tokens("seed", /*total_tokens*/ 2_000),
            ]),
            sse(vec![compaction_output("ASYNC"), ev_completed("background")]),
            sse(vec![
                ev_assistant_message("answer", "Finished."),
                ev_completed_with_tokens("answer", /*total_tokens*/ 100),
            ]),
        ],
    )
    .await;
    let (_config_server, test) = async_compaction_test(
        test_codex(),
        &server.uri(),
        vec![],
        test_env().await?,
        |config| {
            config.async_compaction_threshold_percent = 1;
            config.model_auto_compact_token_limit = Some(30_000);
        },
    )
    .await?;
    test.submit_text_turn("first").await?;
    test.codex.wait_for_background_compaction_for_test().await;
    // 40k tokens exceed the soft threshold even with no history.
    let follow_up = "follow up ".repeat(16_000);
    test.submit_text_turn(&follow_up).await?;
    let requests = requests.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[2]
            .input()
            .iter()
            .any(|item| item["encrypted_content"] == "ASYNC")
    );
    assert!(requests[2].message_input_texts("user").contains(&follow_up));
    Ok(())
}

#[derive(PartialEq)]
enum PendingCompactionOutcome {
    Absent,
    Success,
    SuccessOverBudget,
    StaleSuccess,
    Failure,
    ReadyFailure,
    Interrupted,
    InterruptedBeforeInput,
}

#[test_case::test_case(PendingCompactionOutcome::Success, CompactionTrigger::Auto; "auto uses pending result")]
#[test_case::test_case(PendingCompactionOutcome::Failure, CompactionTrigger::Auto; "auto falls back after failure")]
#[test_case::test_case(PendingCompactionOutcome::ReadyFailure, CompactionTrigger::Auto; "auto falls back after failure before checkpoint")]
#[test_case::test_case(PendingCompactionOutcome::StaleSuccess, CompactionTrigger::Auto; "auto falls back after account changes")]
#[test_case::test_case(PendingCompactionOutcome::Interrupted, CompactionTrigger::Auto; "auto can be interrupted")]
#[test_case::test_case(PendingCompactionOutcome::InterruptedBeforeInput, CompactionTrigger::Auto; "interrupt before sampling preserves prompt")]
#[test_case::test_case(PendingCompactionOutcome::Absent, CompactionTrigger::Manual; "manual without background")]
#[test_case::test_case(PendingCompactionOutcome::Success, CompactionTrigger::Manual; "manual uses pending result")]
#[test_case::test_case(PendingCompactionOutcome::Failure, CompactionTrigger::Manual; "manual falls back after failure")]
#[test_case::test_case(PendingCompactionOutcome::StaleSuccess, CompactionTrigger::Manual; "manual falls back after account changes")]
#[test_case::test_case(PendingCompactionOutcome::Interrupted, CompactionTrigger::Manual; "manual can be interrupted")]
#[test_case::test_case(PendingCompactionOutcome::SuccessOverBudget, CompactionTrigger::Auto; "pending adoption still over budget")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_compaction_reuses_pending_work(
    outcome: PendingCompactionOutcome,
    trigger: CompactionTrigger,
) -> Result<()> {
    use super::rollout_budget::HostAccounting;

    const BACKGROUND_TOKENS: i64 = 3_001;

    skip_if_no_network!(Ok(()));
    let over_budget = match outcome {
        PendingCompactionOutcome::SuccessOverBudget => true,
        _ => false,
    };
    let retained_output = format!("LATE_OUTPUT {}", "x ".repeat(12_000));
    let manual = matches!(trigger, CompactionTrigger::Manual);
    let before_input = outcome == PendingCompactionOutcome::InterruptedBeforeInput;
    let has_background = outcome != PendingCompactionOutcome::Absent;
    let seed_tokens = if over_budget {
        2_000
    } else if has_background {
        70_000
    } else {
        10_000
    };
    let valid_output = !matches!(
        outcome,
        PendingCompactionOutcome::Failure | PendingCompactionOutcome::ReadyFailure
    );
    let succeeds = !matches!(
        outcome,
        PendingCompactionOutcome::Absent
            | PendingCompactionOutcome::SuccessOverBudget
            | PendingCompactionOutcome::Failure
            | PendingCompactionOutcome::ReadyFailure
            | PendingCompactionOutcome::StaleSuccess
    );
    let response = |id, event, tokens| vec![event, ev_completed_with_tokens(id, tokens)];
    let immediate = |events| vec![compaction_chunk(/*gate*/ None, events)];
    let (release_background, background_gate) = oneshot::channel();
    let mut responses = vec![immediate(response(
        "seed",
        ev_assistant_message("seed", "seed"),
        seed_tokens,
    ))];
    if has_background {
        responses.push(vec![compaction_chunk(
            Some(background_gate),
            response(
                "background",
                if valid_output {
                    compaction_output("ASYNC")
                } else {
                    ev_assistant_message("invalid", "missing compaction output")
                },
                BACKGROUND_TOKENS,
            ),
        )]);
    }
    if !manual && !before_input {
        responses.push(immediate(response(
            "second",
            ev_function_call_with_namespace("team", "collaboration", "list_agents", "{}"),
            /*tokens*/ if over_budget { 9_000 } else { 91_000 },
        )));
    }
    if !succeeds {
        responses.push(immediate(response(
            "sync",
            compaction_output("SYNC"),
            /*tokens*/ 3_000,
        )));
    }
    responses.push(immediate(response(
        "continuation",
        ev_assistant_message("continuation", "continuation"),
        /*tokens*/ if over_budget { 10 } else { 3_000 },
    )));
    let (streaming, mut completions) = start_streaming_sse_server(responses).await;
    let accounting =
        (outcome == PendingCompactionOutcome::Success).then(|| Arc::new(HostAccounting::default()));
    let mut builder = test_codex();
    let observe_attempts = outcome == PendingCompactionOutcome::Success && !manual;
    let timeout = Duration::from_secs(/*secs*/ 20);
    let post_started = Arc::new(tokio::sync::Notify::new());
    let (release_post, wait_for_release) = std::sync::mpsc::channel();
    let (record, recorded) = std::sync::mpsc::channel();
    // The harness owns the loopback MCP server. Hook inputs and waits do not
    // depend on a shell or filesystem shared with the tool environment.
    let _hook_server = if observe_attempts {
        let server = start_mock_server().await;
        core_test_support::hooks::mount_hook_mcp(
            &server,
            "compaction-observer",
            &["pre", "post"],
            {
                let started = Arc::clone(&post_started);
                let release = std::sync::Mutex::new(wait_for_release);
                move |params| {
                    record.send(params.clone()).expect("record hook call");
                    if observe_attempts
                        && params["name"] == "post"
                        && params["arguments"]["kind"] == "background_compaction"
                    {
                        started.notify_one();
                        release
                            .lock()
                            .expect("post-hook gate")
                            .recv_timeout(timeout)
                            .expect("release background post-hook");
                    }
                    json!({"content": []})
                }
            },
        )
        .await;
        let url = format!("{}/repl", server.uri());
        builder = builder.with_pre_build_hook(move |home| {
            let hook = |tool, input| json!([{"hooks": [{
                "type": "mcp_tool", "server": "compaction-observer", "tool": tool, "input": input
            }]}]);
            let hooks = json!({
                "PreModelRequest": hook("pre", json!({"kind": "${kind}", "request_id": "${request_id}"})),
                "PostModelRequest": hook("post", json!({"kind": "${kind}", "request_id": "${request_id}", "response_id": "${response_id}", "token_usage": "${token_usage}"})),
            });
            let config = json!({"hooks": hooks, "mcp_servers": {"compaction-observer": {
                "url": url, "environment_id": super::rmcp_client::remote_aware_environment_id()
            }}});
            std::fs::write(home.join("config.toml"), toml::to_string(&config).expect("serialize hook config"))
                .expect("install compaction hooks");
        });
        Some(server)
    } else {
        None
    };
    if let Some(accounting) = &accounting {
        let mut extensions = ExtensionRegistryBuilder::new();
        extensions.thread_lifecycle_contributor(accounting.clone());
        builder = builder.with_extensions(Arc::new(extensions.build()));
    }
    let env = test_env().await?;
    let (config_server, test) = async_compaction_test(
        builder,
        streaming.uri(),
        if over_budget {
            vec![Feature::RetainClientToolOutputs]
        } else {
            vec![]
        },
        env,
        move |config| {
            if manual || !succeeds {
                enable_async_framing(config);
            }
            if observe_attempts {
                config.response_process_mode =
                    codex_config::config_toml::ResponseProcessMode::AfterCompleteResponse;
                core_test_support::hooks::trust_discovered_hooks(config);
            }
            if over_budget {
                config.async_compaction_threshold_percent = 1;
                config.model_auto_compact_token_limit = Some(5_000);
            } else if before_input {
                // Only the two tokens of "newer" bring the turn to the limit.
                config.model_auto_compact_token_limit = Some(seed_tokens + 2);
            }
        },
    )
    .await?;
    test.codex.ensure_rollout_materialized().await;
    test.submit_text_turn("first").await?;
    if has_background {
        tokio::time::timeout(timeout, streaming.wait_for_request_count(/*count*/ 2)).await?;
    }
    let release_background = if outcome == PendingCompactionOutcome::ReadyFailure {
        release_background
            .send(())
            .expect("fail background compaction before the next checkpoint");
        // The client must observe the failure before take_ready polls the closed receiver.
        tokio::time::timeout(
            timeout,
            test.codex.wait_for_background_compaction_for_test(),
        )
        .await?;
        None
    } else {
        Some(release_background)
    };
    if manual {
        test.codex.submit(Op::Compact).await?;
    } else if over_budget {
        test.codex.start_or_steer_turn(TurnInputRequest::new(TurnInput::AnnotatedResponseItem(
            codex_protocol::turn_input::AnnotatedResponseItem {
                item: serde_json::from_value(json!({"type": "function_call_output", "name": "send_message_to_thread", "namespace": "codex_app", "output": retained_output}))?,
                annotations: codex_protocol::turn_input::ResponseItemAnnotations { retain: true, kind: None },
            },
        ))).await?;
    } else {
        test.codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![text("newer")]))
            .await?;
    }
    let started = wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::ItemStarted(event)
            if matches!(event.item, TurnItem::ContextCompaction(_)))
    })
    .await;
    let expected_requests = if manual || before_input { 2 } else { 3 };
    if has_background && outcome != PendingCompactionOutcome::ReadyFailure {
        assert_eq!(streaming.requests().await.len(), expected_requests);
    }
    if outcome == PendingCompactionOutcome::Interrupted || before_input {
        if before_input {
            let steer = TurnInputRequest::user_input(vec![text("pending steer")]);
            assert!(matches!(
                test.codex.start_or_steer_turn(steer).await?,
                codex_core::TurnInputSubmission::Steered { .. }
            ));
        }
        test.codex.submit(Op::Interrupt).await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnAborted(_))
        })
        .await;
        release_background
            .expect("pending background compaction")
            .send(())
            .expect("release unused result");
        completions.remove(1).await?;
        if before_input {
            let response = mount_sse_once(&config_server, sse(vec![ev_completed("resumed")])).await;
            let resumed = test_codex()
                .with_model("gpt-6-astra")
                .restart_with_auto_env(&config_server, &test)
                .await?;
            resumed.submit_text_turn("after restart").await?;
            let messages = response.single_request().message_input_texts("user");
            assert_eq!(messages.iter().filter(|text| *text == "newer").count(), 1);
            // The client retries unacknowledged steers after the interrupt.
            assert!(!messages.iter().any(|text| text == "pending steer"));
        } else {
            test.codex.shutdown_and_wait().await?;
        }
        assert_eq!(streaming.requests().await.len(), expected_requests);
        return Ok(());
    }
    if outcome == PendingCompactionOutcome::StaleSuccess {
        let auth = test.thread_manager.auth_manager();
        let mut tokens = auth.auth_cached().expect("test auth").get_token_data()?;
        tokens.id_token.raw_jwt = "e30.e30.signature".to_string();
        tokens.account_id = Some("second-account".to_string());
        tokens.access_token = "second-account-token".to_string();
        std::fs::write(
            test.home.path().join("auth.json"),
            serde_json::to_vec(
                &json!({"auth_mode":"chatgpt", "tokens":tokens, "last_refresh":chrono::Utc::now()}),
            )?,
        )?;
        auth.reload().await;
    }
    if has_background && let Some(release_background) = release_background {
        release_background.send(()).expect("release pending result");
    }
    if observe_attempts {
        tokio::time::timeout(timeout, post_started.notified()).await?;
        // The collector bills a background terminal event before returning its
        // candidate. A blocked post-hook must still hold that event.
        let billed_while_held = accounting
            .as_ref()
            .expect("successful background attempt")
            .reports
            .lock()
            .expect("usage reports")
            .iter()
            .any(|report| {
                report
                    .usage
                    .as_ref()
                    .is_some_and(|usage| usage.total_tokens == BACKGROUND_TOKENS)
            });
        release_post.send(()).expect("release the compaction hook");
        assert!(
            !billed_while_held,
            "background usage reached the collector before its post-hook finished"
        );
    }
    let EventMsg::ItemStarted(started) = started else {
        unreachable!();
    };
    let mut starts = vec![started.item.id()];
    let mut completed = Vec::new();
    wait_for_event(&test.codex, |event| {
        if let EventMsg::ItemStarted(event) = event
            && matches!(event.item, TurnItem::ContextCompaction(_))
        {
            starts.push(event.item.id());
        }
        if let EventMsg::ItemCompleted(event) = event
            && matches!(event.item, TurnItem::ContextCompaction(_))
        {
            completed.push(event.item.id());
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(completed, starts);
    assert_eq!(starts.len(), if over_budget { 2 } else { 1 });
    assert_eq!(starts.iter().collect::<HashSet<_>>().len(), starts.len());
    tokio::time::timeout(
        timeout,
        test.codex.wait_for_background_compaction_for_test(),
    )
    .await?;
    if manual {
        test.submit_text_turn("after manual compaction").await?;
    }

    let history = test.codex.load_history(/*include_archived*/ false).await?;
    let usage = |id| {
        history
            .items
            .iter()
            .find_map(|item| match item {
                RolloutItem::TokenUsageRecord(record) if record.response_id == id => Some(record),
                _ => None,
            })
            .expect("persisted usage")
    };
    assert!(history.items.iter().all(|item| !matches!(item,
        RolloutItem::TokenUsageRecord(record) if record.response_id == "background"
    )));
    if let Some(accounting) = accounting {
        let reports = accounting.reports.lock().expect("usage reports");
        let charged_turns: Vec<_> = reports
            .iter()
            .filter(|report| {
                report
                    .usage
                    .as_ref()
                    .is_some_and(|usage| usage.total_tokens == BACKGROUND_TOKENS)
            })
            .map(|report| &report.turn_id)
            .collect();
        assert_eq!(charged_turns, [&usage("seed").turn_id]);
    }
    let continuation = usage("continuation");
    if observe_attempts {
        let calls: Vec<_> = recorded.try_iter().collect();
        let compactions = |tool: &str| {
            calls
                .iter()
                .filter(|call| call["name"] == tool)
                .map(|call| &call["arguments"])
                .filter(|input| input["kind"] != "sampling")
                .collect::<Vec<_>>()
        };
        let pre = compactions("pre");
        let post = compactions("post");
        assert_eq!(
            (pre.len(), post.len()),
            (1, 1),
            "adopting the candidate must not run a second attempt"
        );
        let background_id = post[0]["request_id"]
            .as_str()
            .expect("background request ID");
        assert_eq!(pre[0]["request_id"], background_id);
        assert_eq!(pre[0]["kind"], "background_compaction");
        assert_eq!(post[0]["kind"], pre[0]["kind"]);
        assert_eq!(post[0]["response_id"], "background");
        assert_eq!(post[0]["token_usage"]["total_tokens"], BACKGROUND_TOKENS);
        let seed_id = calls
            .iter()
            .map(|call| &call["arguments"])
            .find(|input| input["response_id"] == "seed")
            .and_then(|input| input["request_id"].as_str())
            .expect("ordinary seed request ID");
        assert_ne!(seed_id, background_id);
    }
    assert_eq!(
        (
            continuation.turn_token_usage.total_tokens,
            continuation.thread_token_usage.total_tokens,
        ),
        if over_budget {
            (12_010, 14_010)
        } else if manual {
            (3_000, seed_tokens + if succeeds { 3_000 } else { 6_000 })
        } else if succeeds {
            (94_000, 164_000)
        } else {
            (97_000, 167_000)
        },
    );

    let requests = streaming
        .requests()
        .await
        .iter()
        .map(|body| serde_json::from_slice::<serde_json::Value>(body))
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert_eq!(
        requests.len(),
        (if manual { 2 } else { 3 }) + usize::from(has_background) + usize::from(!succeeds)
    );
    if over_budget {
        for request in &requests[3..] {
            assert!(
                request["input"]
                    .as_array()
                    .expect("compaction or continuation input")
                    .iter()
                    .any(|item| item["output"] == retained_output)
            );
        }
    }
    if manual && !succeeds {
        let foreground = &requests[requests.len() - 2];
        let metadata: serde_json::Value = serde_json::from_str(
            foreground["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .expect("manual foreground metadata"),
        )?;
        assert_eq!(metadata["compaction"]["trigger"], "manual");
        assert_eq!(metadata["compaction"]["reason"], "user_requested");
        assert_eq!(metadata["compaction"]["phase"], "standalone_turn");
    }
    let continuation = &requests.last().expect("continuation")["input"];
    // An empty suffix and a foreground fallback must leave no framing behind.
    if manual || !succeeds {
        let text = continuation.to_string();
        assert!(!text.contains(BEFORE_SUFFIX) && !text.contains(AFTER_SUFFIX));
    }
    let summaries: Vec<_> = continuation
        .as_array()
        .expect("foreground input")
        .iter()
        .filter(|item| item["type"] == "compaction")
        .map(|item| &item["encrypted_content"])
        .collect();
    assert_eq!(summaries, [&json!(if succeeds { "ASYNC" } else { "SYNC" })]);
    Ok(())
}

#[tokio::test]
async fn unshared_apps_catalog_across_turns() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let requests =
        super::mcp_tool_cache::apps_requests_during_peer_discovery(/*share*/ false).await?;
    let snapshot = context_snapshot::format_request_history_snapshot(
        "A peer finishes Apps discovery during submit. The thread uses its own catalog on its first and second model requests.",
        &requests,
        &ContextSnapshotOptions::default()
            .rewrite_known_segments()
            .include_request_settings(),
    );
    insta::assert_snapshot!("unshared_apps_catalog_across_turns", snapshot);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn realtime_handoff_preserves_accepted_context() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let requests = super::realtime_conversation::realtime_handoff_history_scenario(
        /*block_prompt*/ false,
    )
    .await?;
    insta::assert_snapshot!(
        "realtime_turn_input_accepted_context",
        context_snapshot::format_request_history_snapshot(
            "A realtime handoff consumes the exact sealed transcript referenced by its durable acceptance.",
            &requests,
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_plugin_guidance_follows_model_and_survives_resume() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    write_scenario_capabilities(&home)?;
    let configure = |config: &mut Config| {
        configure_catalog_plugin_scenario(config);
        let catalog = config.model_catalog.as_mut().unwrap();
        let base = catalog
            .models
            .iter()
            .find(|model| model.slug == "gpt-5.5")
            .unwrap()
            .clone();
        for (slug, generic, enabled) in [
            ("plugins-default", json!({}), true),
            (
                "plugins-a",
                json!({"intro": "Catalog intro A: {{literal}}.", "usage_instructions": "Catalog usage A.\nKeep this line."}),
                true,
            ),
            (
                "plugins-b",
                json!({"intro": "Catalog intro B.", "usage_instructions": "Catalog usage B."}),
                true,
            ),
            (
                "plugins-empty",
                json!({"intro": "", "usage_instructions": " \n"}),
                true,
            ),
            (
                "plugins-invalid",
                json!({"intro": "x".repeat(501), "usage_instructions": "y".repeat(2001)}),
                true,
            ),
            (
                "plugins-null",
                json!({"intro": null, "usage_instructions": null}),
                true,
            ),
            (
                "plugins-off",
                json!({"intro": "Disabled catalog intro.", "usage_instructions": "Disabled catalog usage."}),
                false,
            ),
        ] {
            let mut model = base.clone();
            model.slug = slug.to_string();
            model.include_plugin_usage_instructions = enabled;
            model.model_messages =
                Some(serde_json::from_value(json!({"plugins": {"generic": generic}})).unwrap());
            catalog.models.push(model);
        }
    };
    let mut builder = test_codex()
        .with_model("plugins-default")
        .with_home(home)
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_extensions(skills_extensions())
        .with_config(configure);
    let test = builder.build_with_auto_env(&server).await?;
    let mock = mount_sse_sequence(
        &server,
        (0..10)
            .map(|i| sse(vec![ev_completed(&format!("plugins-{i}"))]))
            .collect(),
    )
    .await;
    test.submit_text_turn("Use the bundled plugin guidance.")
        .await?;
    for model in ["plugins-a", "plugins-a", "plugins-b"] {
        test.codex
            .start_or_steer_turn(
                TurnInputRequest::user_input(vec![text("Continue with the selected model.")])
                    .with_thread_settings(codex_protocol::protocol::ThreadSettingsOverrides {
                        model: Some(model.to_string()),
                        ..Default::default()
                    }),
            )
            .await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
    }
    builder = builder.with_config(configure).with_model("plugins-b");
    let resumed = builder.restart_with_auto_env(&server, &test).await?;
    resumed
        .submit_text_turn("Continue after restarting with the same guidance.")
        .await?;
    for model in [
        "plugins-empty",
        "plugins-invalid",
        "plugins-null",
        "plugins-off",
        "plugins-a",
    ] {
        resumed
            .codex
            .start_or_steer_turn(
                TurnInputRequest::user_input(vec![text("Continue with the selected model.")])
                    .with_thread_settings(codex_protocol::protocol::ThreadSettingsOverrides {
                        model: Some(model.to_string()),
                        ..Default::default()
                    }),
            )
            .await?;
        wait_for_event(&resumed.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
    }
    let requests = mock.requests();
    assert_eq!(requests.len(), 10);
    assert_eq!(
        requests
            .iter()
            .map(|request| request.body_json()["model"].clone())
            .collect::<Vec<_>>(),
        vec![
            json!("plugins-default"),
            json!("plugins-a"),
            json!("plugins-a"),
            json!("plugins-b"),
            json!("plugins-b"),
            json!("plugins-empty"),
            json!("plugins-invalid"),
            json!("plugins-null"),
            json!("plugins-off"),
            json!("plugins-a"),
        ]
    );
    let guidance = requests
        .iter()
        .map(|request| {
            request
                .message_input_texts("developer")
                .into_iter()
                .filter(|text| text.starts_with("<plugins_instructions>"))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let bundled = concat!(
        "<plugins_instructions>\n## Plugins\n",
        "A plugin is a local bundle of skills, MCP servers, and apps.\n",
        "### How to use plugins\n",
        "- Skill naming: If a plugin contributes skills, those skill entries are prefixed with `plugin_name:` in the Skills list.\n",
        "- MCP naming: Plugin-provided MCP tools keep standard MCP identifiers such as `mcp__server__tool`; use tool provenance to tell which plugin they come from.\n",
        "- Trigger rules: If the user explicitly names a plugin, prefer capabilities associated with that plugin for that turn.\n",
        "- Relationship to capabilities: Plugins are not invoked directly. Use their underlying skills, MCP tools, and app tools to help solve the task.\n",
        "- Relevance: Determine what a plugin can help with from explicit user mention or from the plugin-associated skills, MCP tools, and apps exposed elsewhere in this turn.\n",
        "- Missing/blocked: If the user requests a plugin that does not have relevant callable capabilities for the task, say so briefly and continue with the best fallback.\n",
        "</plugins_instructions>",
    );
    let catalog_a = "<plugins_instructions>\n## Plugins\nCatalog intro A: {{literal}}.\n### How to use plugins\nCatalog usage A.\nKeep this line.\n</plugins_instructions>";
    let replacement_prefix = "<plugins_instructions>\nThese plugin usage instructions replace all previously provided plugin usage instructions.\n\n\n";
    let replaced_a = catalog_a.replacen("<plugins_instructions>\n", replacement_prefix, 1);
    let replaced_bundled = bundled.replacen("<plugins_instructions>\n", replacement_prefix, 1);
    assert_eq!(guidance[0], vec![bundled]);
    assert_eq!(guidance[1].last(), Some(&replaced_a));
    assert_eq!(guidance[2], guidance[1]);
    assert_eq!(
        guidance[3].last().map(String::as_str),
        Some(concat!(
            "<plugins_instructions>\n",
            "These plugin usage instructions replace all previously provided plugin usage instructions.\n\n\n",
            "## Plugins\nCatalog intro B.\n### How to use plugins\nCatalog usage B.\n</plugins_instructions>",
        ))
    );
    assert_eq!(
        guidance[4], guidance[3],
        "resume must not duplicate retained custom guidance"
    );
    assert_eq!(guidance[5].last(), Some(&replaced_bundled));
    assert_eq!(
        guidance[6], guidance[5],
        "oversized fields fall back without appending unchanged guidance"
    );
    assert_eq!(
        guidance[7], guidance[5],
        "null fields preserve bundled guidance"
    );
    assert_eq!(
        guidance[8].last().map(String::as_str),
        Some(
            "<plugins_instructions>\nThe previously provided plugin usage instructions no longer apply.\n</plugins_instructions>"
        )
    );
    assert_eq!(guidance[9].last().map(String::as_str), Some(catalog_a));
    for pair in guidance.windows(2) {
        assert!(
            pair[1].starts_with(&pair[0]),
            "prior plugin guidance must remain verbatim in history"
        );
    }
    assert_eq!(
        guidance[9]
            .iter()
            .filter(|text| text.contains("Catalog intro A: {{literal}}."))
            .count(),
        2
    );
    assert!(guidance.iter().flatten().all(|text| text.len() <= 4096));
    for request in &requests {
        assert!(!request.body_contains_text("Disabled catalog intro."));
        assert!(
            !request
                .message_input_texts("user")
                .iter()
                .any(|text| text.contains("<plugins_instructions>"))
        );
    }
    insta::assert_snapshot!(
        "catalog_plugin_guidance_follows_model_and_survives_resume",
        context_snapshot::format_labeled_requests_snapshot(
            "First and final requests show generic plugin guidance and the complete append-only history. All ten intermediate model, wording, fallback, availability and resume states are asserted in the test.",
            &[
                ("Initial bundled guidance", &requests[0]),
                ("Final retained history", &requests[9])
            ],
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}

#[test_case::test_case(true, false; "apps_enabled")]
#[test_case::test_case(false, false; "apps_disabled")]
#[test_case::test_case(true, true; "simplified_selection")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_selected_plugin_wording_preserves_capability_policy(
    apps_enabled: bool,
    simplified_selection: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    core_test_support::skip_if_remote!(Ok(()), "plugin MCP fixture uses a host-local executable");
    let server = start_mock_server().await;
    let apps = core_test_support::apps_test_server::AppsTestServer::mount(&server).await?;
    let home = Arc::new(TempDir::new()?);
    write_scenario_capabilities(&home)?;
    let plugin_root = home.path().join("plugins/cache/test/notes/local");
    fs::write(
        plugin_root.join(".mcp.json"),
        json!({"mcpServers": {"notes": {"command": stdio_server_bin()?, "cwd": "."}}}).to_string(),
    )?;
    fs::write(
        plugin_root.join(".app.json"),
        json!({"apps": {"notes_app": {"id": "calendar"}}}).to_string(),
    )?;
    let config_path = home.path().join("config.toml");
    fs::write(
        &config_path,
        format!(
            "{}\n[apps.calendar]\nenabled = {apps_enabled}\n",
            fs::read_to_string(&config_path)?
        ),
    )?;
    let test = test_codex()
        .with_model("selected-custom")
        .with_home(home)
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_extensions(skills_extensions())
        .with_config(move |config| {
            configure_catalog_plugin_scenario(config);
            config.chatgpt_base_url = apps.chatgpt_base_url;
            config
                .features
                .enable(Feature::Apps)
                .expect("enable Apps for selected-plugin scenario");
            config
                .features
                .set_enabled(Feature::SimplifiedSelectionHints, simplified_selection)
                .expect("configure selected-plugin hint mode");
            let catalog = config
                .model_catalog
                .as_mut()
                .expect("scenario model catalog");
            let base = catalog
                .models
                .iter()
                .find(|model| model.slug == "gpt-5.5")
                .expect("bundled scenario base model")
                .clone();
            for (slug, selected) in [
                (
                    "selected-custom",
                    json!({
                        "intro": "Catalog selected {{ plugin_name }}.",
                        "search_tools": "Catalog search for this explicit request.",
                        "skill_namespace": "Catalog skills {{ skill_namespace }}.",
                        "apps": "Catalog apps {{ apps }}.",
                        "mcp_servers": "Catalog MCP {{ mcp_servers }}.",
                        "closing": "Catalog closing.",
                        "omitted": "Catalog omitted.",
                    }),
                ),
                (
                    "selected-fallback",
                    json!({
                        "intro": "Invalid intro without the required name.",
                        "search_tools": "Catalog search from the receiving model.",
                        "skill_namespace": "Invalid {{ unknown }}.",
                        "apps": " \n",
                        "mcp_servers": "{{ mcp_servers }} and {{ mcp_servers }}",
                        "closing": "x".repeat(501),
                        "omitted": null,
                    }),
                ),
            ] {
                let mut model = base.clone();
                model.slug = slug.to_string();
                model.include_plugin_usage_instructions = false;
                model.supports_search_tool = false;
                model.model_messages = Some(
                    serde_json::from_value(json!({"plugins": {"selected": selected}}))
                        .expect("selected-plugin model messages"),
                );
                catalog.models.push(model);
            }
        })
        .build_with_auto_env(&server)
        .await?;
    wait_for_mcp_server(&test.codex, "notes").await?;
    let mock = mount_sse_sequence(
        &server,
        (0..4)
            .map(|i| sse(vec![ev_completed(&format!("selected-{i}"))]))
            .collect(),
    )
    .await;
    test.submit_text_turn("List the available capabilities.")
        .await?;
    for (model, input) in [
        (
            "selected-custom",
            vec![text("Use the selected plugin."), plugin("notes")],
        ),
        (
            "selected-custom",
            vec![text("Continue without a plugin selection.")],
        ),
        (
            "selected-fallback",
            vec![text("Use the selected plugin again."), plugin("notes")],
        ),
    ] {
        test.codex
            .start_or_steer_turn(TurnInputRequest::user_input(input).with_thread_settings(
                codex_protocol::protocol::ThreadSettingsOverrides {
                    model: Some(model.to_string()),
                    ..Default::default()
                },
            ))
            .await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
    }
    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[3].body_json()["model"], json!("selected-fallback"));
    let selected = requests
        .iter()
        .map(|request| {
            request
                .message_input_texts("developer")
                .into_iter()
                .filter(|text| {
                    text.starts_with("Catalog selected ")
                        || text.starts_with("Capabilities from ")
                        || text.starts_with("The user selected ")
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let custom = if simplified_selection {
        "The user selected the `notes` plugin. Use its available skills and tools to complete this request."
    } else if apps_enabled {
        "Catalog selected notes.\nCatalog search for this explicit request.\nCatalog skills notes.\nCatalog apps `Calendar`.\nCatalog MCP `notes`.\nCatalog closing."
    } else {
        "Catalog selected notes.\nCatalog skills notes.\nCatalog MCP `notes`.\nCatalog closing."
    };
    let fallback = if simplified_selection {
        custom
    } else if apps_enabled {
        concat!(
            "Capabilities from the `notes` plugin:\n",
            "Catalog search from the receiving model.\n",
            "- Skills from this plugin are prefixed with `notes:`.\n",
            "- Apps from this plugin available in this session: `Calendar`.\n",
            "- MCP servers from this plugin available in this session: `notes`.\n",
            "Use these plugin-associated capabilities to help solve the task.",
        )
    } else {
        concat!(
            "Capabilities from the `notes` plugin:\n",
            "- Skills from this plugin are prefixed with `notes:`.\n",
            "- MCP servers from this plugin available in this session: `notes`.\n",
            "Use these plugin-associated capabilities to help solve the task.",
        )
    };
    assert!(
        selected[0].is_empty(),
        "catalog wording must not imply an explicit selection"
    );
    assert_eq!(selected[1], vec![custom]);
    assert_eq!(
        selected[2], selected[1],
        "an implicit follow-up must not repeat the selected-plugin hint"
    );
    assert_eq!(selected[3], vec![custom, fallback]);
    assert!(
        requests[1].body_contains_text("This tool is part of plugin `notes`."),
        "catalog wording must preserve tool provenance"
    );
    for request in &requests {
        assert!(
            !request
                .message_input_texts("user")
                .iter()
                .any(|text| text.contains("Catalog selected notes."))
        );
    }
    insta::assert_snapshot!(
        format!(
            "catalog_selected_plugin_wording_apps_{apps_enabled}_simplified_{simplified_selection}"
        ),
        context_snapshot::format_request_history_snapshot(
            "Selected-plugin wording follows the receiving model while live skills, MCP, App policy, explicit selection eligibility and simplified selection dispatch remain authoritative.",
            &requests,
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_selected_plugin_omission_bounds_runtime_capabilities() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let apps = core_test_support::apps_test_server::AppsTestServer::mount_with_connector_name(
        &server,
        &"Calendar café ".repeat(400),
    )
    .await?;
    let home = Arc::new(TempDir::new()?);
    write_scenario_capabilities(&home)?;
    fs::write(
        home.path().join("plugins/cache/test/notes/local/.app.json"),
        json!({"apps": {"notes_app": {"id": "calendar"}}}).to_string(),
    )?;
    let test = test_codex()
        .with_model("gpt-5.5")
        .with_home(home)
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_extensions(skills_extensions())
        .with_config(move |config| {
            configure_catalog_plugin_scenario(config);
            config.chatgpt_base_url = apps.chatgpt_base_url;
            config.features.enable(Feature::Apps).unwrap();
            config
                .features
                .disable(Feature::SimplifiedSelectionHints)
                .unwrap();
            let model = config
                .model_catalog
                .as_mut()
                .unwrap()
                .models
                .iter_mut()
                .find(|model| model.slug == "gpt-5.5")
                .unwrap();
            model.include_plugin_usage_instructions = false;
            model.model_messages = Some(
                serde_json::from_value(json!({"plugins": {"selected": {
                    "intro": "Catalog selected {{ plugin_name }}.",
                    "apps": "Catalog apps {{ apps }}.",
                    "omitted": "Catalog capability list omitted here.",
                }}}))
                .unwrap(),
            );
        })
        .build_with_auto_env(&server)
        .await?;
    let mock = mount_sse_sequence(&server, vec![sse(vec![ev_completed("bounded-plugin")])]).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![
            text("Use the selected plugin."),
            plugin("notes"),
        ]))
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let request = mock.single_request();
    let selected = request
        .message_input_texts("developer")
        .into_iter()
        .filter(|text| text.starts_with("Catalog selected notes."))
        .collect::<Vec<_>>();
    assert_eq!(selected.len(), 1);
    assert!(selected[0].contains("Catalog apps `Calendar café "));
    assert!(selected[0].ends_with("\nCatalog capability list omitted here."));
    assert!(
        selected[0].len() <= 4096,
        "the bound applies after runtime capability substitution"
    );
    insta::assert_snapshot!(
        "catalog_selected_plugin_omission_bounds_runtime_capabilities",
        context_snapshot::format_request_history_snapshot(
            "A catalog omission suffix is reserved within the final selected-plugin bound after substituting a long Unicode runtime capability name.",
            &mock.requests(),
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}
