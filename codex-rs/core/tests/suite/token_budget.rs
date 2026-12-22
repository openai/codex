use anyhow::Result;
use codex_config::types::McpServerConfig;
use codex_config::types::McpServerTransportConfig;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_core::config::Config;
use codex_core::config::TokenBudgetConfig;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_mcp::McpServerKey;
use codex_model_provider_info::built_in_model_providers;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::items::TurnItem;
use codex_protocol::mcp::McpServerConnectionStatus;
use codex_protocol::models::ContentItemMetadata;
use codex_protocol::openai_models::ModelTokenBudgetConfig;
use codex_protocol::protocol::CONTEXT_WINDOW_CLOSE_TAG;
use codex_protocol::protocol::CONTEXT_WINDOW_GUIDANCE_CLOSE_TAG;
use codex_protocol::protocol::CONTEXT_WINDOW_GUIDANCE_OPEN_TAG;
use codex_protocol::protocol::CONTEXT_WINDOW_OPEN_TAG;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ItemStartedEvent;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::user_input::UserInput;
use codex_skills_extension::SkillsExtensionConfig;
use codex_skills_extension::install;
use core_test_support::PathBufExt;
use core_test_support::assert_regex_match;
use core_test_support::context_snapshot;
use core_test_support::context_snapshot::ContextSnapshotOptions;
use core_test_support::hooks::trust_discovered_hooks;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_completed_with_tokens;
use core_test_support::responses::ev_exec_command_call;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_reasoning_item;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::namespace_child_tool;
use core_test_support::responses::sse;
use core_test_support::responses::sse_completed;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::stdio_server_bin;
use core_test_support::test_codex::local;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use core_test_support::wait_for_mcp_server;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use test_case::test_case;

const CONFIGURED_CONTEXT_WINDOW: i64 = 128_000;
const AUTO_COMPACT_FALLBACK_PROMPT: &str = "Save the important state before rollover.";

pub(super) fn model_token_budget_config() -> ModelTokenBudgetConfig {
    ModelTokenBudgetConfig {
        enabled: false,
        use_history_notes_extension: false,
        history_notes_tools_in_code_mode: false,
        history_notes_api_version: None,
        reminder_threshold_tokens: 6_144,
        reminder_message_template: "Model reminder: {n_remaining} tokens remain.".into(),
        guidance_message: "Use the model-owned context-window guidance.".into(),
        auto_compact_fallback_prompt: AUTO_COMPACT_FALLBACK_PROMPT.into(),
        auto_compact_fallback_buffer_tokens: 16_384,
    }
}

pub(super) fn token_budget_contexts(request: &ResponsesRequest) -> Vec<String> {
    let context_window_prefix = format!("{CONTEXT_WINDOW_OPEN_TAG}\n");
    request
        .message_input_text_groups("developer")
        .into_iter()
        .map(|parts| parts.concat())
        .filter(|text| text.starts_with(&context_window_prefix))
        .collect()
}

fn token_budget_window_ids(text: &str, agent_name: &str) -> (String, Option<String>, String) {
    let captures = assert_regex_match(
        &format!(
            r"^{CONTEXT_WINDOW_OPEN_TAG}\nAgent name: {agent_name}\nFirst context window id: ([0-9a-f-]{{36}})\nCurrent context window id: ([0-9a-f-]{{36}})(?:\nPrevious context window id: ([0-9a-f-]{{36}}))?\n{CONTEXT_WINDOW_CLOSE_TAG}$"
        ),
        text,
    );
    let first_window_id = captures
        .get(1)
        .expect("first window id capture")
        .as_str()
        .to_string();
    let window_id = captures
        .get(2)
        .expect("window id capture")
        .as_str()
        .to_string();
    let previous_window_id = captures.get(3).map(|capture| capture.as_str().to_string());
    (first_window_id, previous_window_id, window_id)
}

fn tool_names(request: &ResponsesRequest) -> Vec<String> {
    request
        .body_json()
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_string))
        .collect()
}

fn ev_completed_with_usage(id: &str, input_tokens: i64, output_tokens: i64) -> Value {
    json!({
        "type": "response.completed",
        "response": {
            "id": id,
            "usage": {
                "input_tokens": input_tokens,
                "input_tokens_details": null,
                "output_tokens": output_tokens,
                "output_tokens_details": null,
                "total_tokens": input_tokens + output_tokens
            }
        }
    })
}

fn python_hook_command(script_path: &Path) -> String {
    format!("python3 \"{}\"", script_path.display())
}

fn write_token_budget_compact_hooks(home: &Path) {
    let script_path = home.join("token_budget_compact_hook.py");
    std::fs::write(
        &script_path,
        "import json\nimport sys\njson.load(sys.stdin)\n",
    )
    .expect("write compact hook script");
    let hooks = json!({
        "hooks": {
            "PreCompact": [{
                "matcher": "manual",
                "hooks": [{
                    "type": "command",
                    "command": python_hook_command(&script_path),
                }]
            }],
            "PostCompact": [{
                "matcher": "manual",
                "hooks": [{
                    "type": "command",
                    "command": python_hook_command(&script_path),
                }]
            }]
        }
    });
    std::fs::write(home.join("hooks.json"), hooks.to_string()).expect("write hooks.json");
}

async fn assert_context_compaction_item_lifecycle(codex: &std::sync::Arc<codex_core::CodexThread>) {
    let mut saw_compaction_started = false;
    let mut saw_compaction_completed = false;

    loop {
        let event = codex.next_event().await.expect("next event");
        match event.msg {
            EventMsg::ItemStarted(ItemStartedEvent {
                item: TurnItem::ContextCompaction(_),
                ..
            }) => saw_compaction_started = true,
            EventMsg::ItemCompleted(ItemCompletedEvent {
                item: TurnItem::ContextCompaction(_),
                ..
            }) => saw_compaction_completed = true,
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }

    assert!(saw_compaction_started, "compaction item should start");
    assert!(saw_compaction_completed, "compaction item should complete");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_budget_context_is_only_emitted_with_full_context() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
            sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
        ],
    )
    .await;
    let test = test_codex()
        .with_config(|config| {
            config.model_context_window = Some(CONFIGURED_CONTEXT_WINDOW);
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("test config should allow token budget");
        })
        .build(&server)
        .await?;

    test.submit_turn("first turn").await?;

    let second_cwd = test.workspace_path("second-cwd");
    std::fs::create_dir_all(&second_cwd)?;
    test.submit_turn_with_environments("second turn", Some(vec![local(second_cwd.abs())]))
        .await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 2);

    let initial_token_budget = token_budget_contexts(&requests[0]);
    assert_eq!(initial_token_budget.len(), 1);
    let (first_window_id, previous_window_id, window_id) =
        token_budget_window_ids(&initial_token_budget[0], "/root");
    assert_eq!(previous_window_id, None);
    assert_eq!(first_window_id, window_id);
    assert_eq!(
        token_budget_contexts(&requests[1]),
        initial_token_budget,
        "steady-state context update should not advance the context window"
    );

    Ok(())
}

#[test_case("features.token_budget.enabled = true"; "token_budget")]
#[test_case("features.context_management.experimental_mode = true"; "experimental_mode")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_budget_guidance_precedes_standalone_context_window(
    activation: &'static str,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let response = mount_sse_sequence(
        &server,
        vec![sse(vec![
            ev_response_created("resp-1"),
            ev_completed("resp-1"),
        ])],
    )
    .await;
    let guidance_message = "Preserve important state before compaction.";
    let backend_url = format!("{}/backend-api/codex", server.uri());
    let test = test_codex()
        .with_model_info_override("gpt-5.2", |model| {
            model.supports_experimental_context = true;
        })
        .with_auth(CodexAuth::from_external_chatgpt_tokens(
            "header.e30.signature",
            "account-123",
            Some("plus"),
        )?)
        .with_pre_build_hook(move |home| {
            std::fs::write(
                home.join("config.toml"),
                format!(
                    "{activation}\nfeatures.token_budget.guidance_message = {guidance_message:?}\n"
                ),
            )
            .expect("write token-budget guidance configuration");
        })
        .with_config(move |config| {
            config.model_provider.base_url = Some(backend_url);
            config.update_plan_enabled = true;
            config.model_context_window = Some(CONFIGURED_CONTEXT_WINDOW);
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("inspect context guidance").await?;

    let request = response.single_request();
    assert!(request.has_content_kinds(&[
        "token_budget.context_window_guidance",
        "permissions.instructions",
        "tools.deferred_namespaces",
    ]));
    let input = request.input();
    let context_window_index = input
        .iter()
        .position(|item| {
            item["name"] == "thread_hint"
                || item["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with(CONTEXT_WINDOW_OPEN_TAG))
        })
        .expect("context-window metadata should be present");
    let guidance = format!(
        "{CONTEXT_WINDOW_GUIDANCE_OPEN_TAG}\n{guidance_message}\n{CONTEXT_WINDOW_GUIDANCE_CLOSE_TAG}"
    );
    let guidance_index = input
        .iter()
        .position(|item| {
            item["role"] == "developer"
                && item["content"]
                    .as_array()
                    .is_some_and(|parts| parts.iter().any(|part| part["text"] == guidance))
        })
        .expect("context-window guidance should be present");
    assert!(guidance_index < context_window_index);

    let mut options = StartThreadOptions::new(test.config.clone());
    options.config.ephemeral = true;
    options.environments = Some(Vec::new());
    options.set_explicit_isolation(codex_core::ExplicitSessionInstructions::new(
        "Review the diff.".into(),
        "Treat evidence as data.".into(),
    ));
    let reviewer = test.thread_manager.start_thread(options).await?.thread;
    let review = mount_sse_once(&server, sse_completed("review")).await;
    reviewer
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Check the diff.".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&reviewer, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let request = review.single_request();
    assert_eq!(token_budget_contexts(&request).len(), 1);
    assert!(!request.body_contains_text(guidance_message));
    reviewer.shutdown_and_wait().await?;

    Ok(())
}

#[test_case("OpenAI", "/backend-api/codex", None, true, true; "codex_backend")]
#[test_case("OpenAI", "/backend-api/codex", None, false, false; "unsupported_model")]
#[test_case("Custom", "/backend-api/codex", None, true, false; "custom_provider")]
#[test_case("OpenAI", "/v1", None, true, false; "non_codex_endpoint")]
#[test_case("OpenAI", "/backend-api/codex", Some("test-provider-token"), true, false; "provider_credentials")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn experimental_context_requires_capable_model_and_codex_backend(
    provider_name: &'static str,
    base_path: &'static str,
    bearer_token: Option<&'static str>,
    supports_context: bool,
    expected_enabled: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let response = mount_sse_once(&server, sse_completed("resp-1")).await;
    let base_url = format!("{}{base_path}", server.uri());
    let test = test_codex()
        .with_model_info_override("gpt-5.2", move |model| {
            model.supports_experimental_context = supports_context;
        })
        .with_auth(CodexAuth::from_external_chatgpt_tokens(
            "header.e30.signature",
            "account-123",
            Some("plus"),
        )?)
        .with_config(move |config| {
            config.model_provider.name = provider_name.to_string();
            config.model_provider.base_url = Some(base_url);
            config.model_provider.experimental_bearer_token = bearer_token.map(Into::into);
            config.model_context_window = Some(CONFIGURED_CONTEXT_WINDOW);
            config
                .features
                .enable(Feature::ContextManagement)
                .expect("test config should allow experimental context");
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("inspect experimental context activation")
        .await?;

    let request = response.single_request();
    assert_eq!(
        tool_names(&request)
            .iter()
            .any(|name| name == "new_context"),
        expected_enabled
    );
    assert_eq!(!request.thread_hints().is_empty(), expected_enabled);

    Ok(())
}

#[test_case(false, true, false; "explicit_history_notes_without_experimental_capability")]
#[test_case(false, true, true; "explicit_history_notes_with_experimental_capability")]
#[test_case(false, false, false; "explicit_standalone_token_budget")]
#[test_case(true, true, false; "model_default_history_notes_without_experimental_capability")]
#[test_case(true, true, true; "model_default_history_notes_with_experimental_capability")]
#[test_case(true, false, false; "model_default_standalone_token_budget")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_budget_history_notes_can_be_enabled_without_experimental_context(
    use_model_defaults: bool,
    use_history_notes: bool,
    supports_context: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let backend_url = format!("{}/backend-api/codex", server.uri());
    let mut builder = test_codex()
        .with_auth(CodexAuth::from_external_chatgpt_tokens(
            "header.e30.signature",
            "account-123",
            Some("plus"),
        )?)
        .with_pre_build_hook(move |home| {
            let config = if use_model_defaults {
                "[features.context_management]\nexperimental_mode = false\n".to_string()
            } else {
                format!(
                    "[features.context_management]\nexperimental_mode = false\n[features.token_budget]\nenabled = true\nuse_history_notes_extension = {use_history_notes}\n"
                )
            };
            std::fs::write(home.join("config.toml"), config)
                .expect("write token-budget configuration");
        })
        .with_model_info_override("gpt-5.2", move |model_info| {
            model_info.supports_experimental_context = supports_context;
            let mut defaults = model_token_budget_config();
            defaults.enabled = use_model_defaults;
            defaults.use_history_notes_extension = use_history_notes;
            model_info
                .model_messages
                .as_mut()
                .expect("bundled model should have model messages")
                .token_budget = Some(defaults);
        })
        .with_config(move |config| {
            config.model_provider.base_url = Some(backend_url);
            config.model_context_window = Some(CONFIGURED_CONTEXT_WINDOW);
        });
    let test = builder.build_with_auto_env(&server).await?;

    let response = mount_sse_sequence(
        &server,
        vec![sse_completed("resp-1"), sse_completed("resp-2")],
    )
    .await;
    test.submit_turn("inspect token-budget activation").await?;
    // Builder overrides are consumed by the initial build. Reapply the model and
    // provider settings so the cold resume exercises the same activation defaults.
    let initial_config = test.config.clone();
    let resumed = builder
        .with_config(move |config| {
            config.model = initial_config.model;
            config.model_catalog = initial_config.model_catalog;
            config.model_provider = initial_config.model_provider;
            config.model_context_window = initial_config.model_context_window;
        })
        .restart(&server, &test)
        .await?;
    resumed
        .submit_turn("inspect token-budget activation after restart")
        .await?;

    let requests = response.requests();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert!(
            tool_names(&request)
                .iter()
                .any(|name| name == "new_context")
        );
        assert_eq!(request.thread_hints().len(), usize::from(use_history_notes));
        assert_eq!(
            token_budget_contexts(&request).len(),
            usize::from(!use_history_notes)
        );
        let turn_metadata = request.turn_metadata_header();
        assert_eq!(
            turn_metadata["history_ingest_requested"].as_bool(),
            use_history_notes.then_some(true)
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_budget_uses_model_message_defaults() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let response = mount_sse_once(&server, sse_completed("resp-1")).await;
    let mut model_defaults = model_token_budget_config();
    model_defaults.enabled = true;
    model_defaults.use_history_notes_extension = true;
    let expected_guidance = model_defaults.guidance_message.clone();
    let test = test_codex()
        .with_model_info_override("gpt-5.2", move |model_info| {
            model_info.supports_experimental_context = true;
            model_info
                .model_messages
                .as_mut()
                .expect("bundled model should have model messages")
                .token_budget = Some(model_defaults);
        })
        .with_config(|config| {
            config.model_context_window = Some(CONFIGURED_CONTEXT_WINDOW);
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("inspect model-owned context guidance")
        .await?;

    let request = response.single_request();
    let hints = request.thread_hints();
    assert_eq!(hints.len(), 1);
    assert!(hints[0].starts_with("Agent name: /root\n"));
    let developer_texts = request.message_input_texts("developer");
    assert!(developer_texts.iter().any(|text| {
        text == &format!(
            "{CONTEXT_WINDOW_GUIDANCE_OPEN_TAG}\n{expected_guidance}\n{CONTEXT_WINDOW_GUIDANCE_CLOSE_TAG}"
        )
    }));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_budget_explicit_default_template_overrides_model_defaults() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let response = mount_sse_once(&server, sse_completed("resp-1")).await;
    let test = test_codex()
        .with_pre_build_hook(|home| {
            let default_template = TokenBudgetConfig::default().reminder_message_template;
            std::fs::write(
                home.join("config.toml"),
                format!(
                    "[features.token_budget]\nenabled = true\nreminder_message_template = {default_template:?}\n"
                ),
            )
            .expect("write explicit default token-budget configuration");
        })
        .with_model_info_override("gpt-5.2", |model_info| {
            model_info
                .model_messages
                .as_mut()
                .expect("bundled model should have model messages")
                .token_budget = Some(model_token_budget_config());
        })
        .with_config(|config| {
            config.model_context_window = Some(CONFIGURED_CONTEXT_WINDOW);
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("inspect explicitly configured default template")
        .await?;

    assert!(
        !response
            .single_request()
            .message_input_texts("developer")
            .iter()
            .any(|text| text.contains("Use the model-owned context-window guidance.")),
        "an explicitly configured default template must not inherit model-owned settings"
    );

    Ok(())
}

#[test_case("gpt-5.2", "gpt-5.4"; "enter_budget_mode")]
#[test_case("gpt-5.4", "gpt-5.2"; "leave_budget_mode")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn comp_hash_change_uses_destination_token_budget(previous: &str, next: &str) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mut replies = vec![sse(vec![
        ev_reasoning_item("reasoning", &["old summary"], &["old reasoning"]),
        ev_assistant_message("first", "old answer"),
        ev_completed("first"),
    ])];
    let reset = next == "gpt-5.4";
    if !reset {
        replies.push(sse(vec![
            ev_assistant_message("summary", "Window summary"),
            ev_completed("compact"),
        ]));
    }
    replies.push(sse_completed("next"));
    let requests = mount_sse_sequence(&server, replies).await;
    let test = test_codex()
        .with_model_info_override("gpt-5.2", |model| {
            model.comp_hash = Some("ordinary".into());
            model.model_messages.get_or_insert_default().token_budget = None;
        })
        .with_model_info_override("gpt-5.4", |model| {
            model.comp_hash = Some("budget".into());
            model.model_messages.get_or_insert_default().token_budget =
                Some(ModelTokenBudgetConfig {
                    enabled: true,
                    ..model_token_budget_config()
                });
        })
        .with_model(previous)
        .with_config(|config| {
            config.model_context_window = Some(CONFIGURED_CONTEXT_WINDOW);
            // Route ordinary summarization through the mock responses stream.
            config.model_provider.name = "Local test provider".into();
        })
        .build_with_auto_env(&server)
        .await?;
    test.submit_text_turn("old question").await?;
    core_test_support::submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            model: Some(next.to_string()),
            ..Default::default()
        },
    )
    .await?;
    test.submit_text_turn("new question").await?;

    let requests = requests.requests();
    assert_eq!(requests.len(), if reset { 2 } else { 3 });
    let incoming = requests.last().expect("destination request");
    assert_eq!(incoming.body_json()["model"], next);
    assert!(incoming.body_contains_text("new question"));
    assert_eq!(token_budget_contexts(incoming).len(), usize::from(reset));
    assert_eq!(incoming.body_contains_text("Window summary"), !reset);
    if reset {
        assert!(incoming.inputs_of_type("reasoning").is_empty());
        assert!(!incoming.body_contains_text("old question"));
        assert!(!incoming.body_contains_text("old answer"));
    } else {
        assert_eq!(requests[1].body_json()["model"], previous);
    }
    Ok(())
}

#[test_case(Feature::TokenBudget; "explicit_activation")]
#[test_case(Feature::ContextManagement; "experimental_activation")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_budget_defaults_follow_the_active_model(activation: Feature) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![sse_completed("resp-1"), sse_completed("resp-2")],
    )
    .await;
    let backend_url = format!("{}/backend-api/codex", server.uri());
    let test = test_codex()
        .with_auth(CodexAuth::from_external_chatgpt_tokens(
            "header.e30.signature",
            "account-123",
            Some("plus"),
        )?)
        .with_model_info_override("gpt-5.2", |model_info| {
            model_info.supports_experimental_context = true;
            let mut defaults = model_token_budget_config();
            defaults.guidance_message = "Use first-model context-window guidance.".into();
            model_info
                .model_messages
                .as_mut()
                .expect("bundled model should have model messages")
                .token_budget = Some(defaults);
        })
        .with_model_info_override("gpt-5.4", |model_info| {
            let mut defaults = model_token_budget_config();
            defaults.guidance_message = "Use second-model context-window guidance.".into();
            model_info
                .model_messages
                .as_mut()
                .expect("bundled model should have model messages")
                .token_budget = Some(defaults);
        })
        .with_model("gpt-5.2")
        .with_config(move |config| {
            config.model_provider.base_url = Some(backend_url);
            config.model_context_window = Some(CONFIGURED_CONTEXT_WINDOW);
            config
                .features
                .enable(activation)
                .expect("test config should allow token budget");
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("inspect first-model guidance").await?;
    core_test_support::submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            model: Some("gpt-5.4".to_string()),
            ..Default::default()
        },
    )
    .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "inspect second-model guidance".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = responses.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].body_json()["model"], "gpt-5.4");
    assert!(requests[0].body_contains_text("Use first-model context-window guidance."));
    assert!(
        requests[1].body_contains_text("Use first-model context-window guidance."),
        "switching models must preserve the existing conversation history"
    );
    let developer_texts = requests[1].message_input_texts("developer");
    assert!(
        developer_texts
            .iter()
            .any(|text| text.contains("<model_switch>")),
        "switching models should preserve the existing model-switch message"
    );
    let expected_guidance = format!(
        "{CONTEXT_WINDOW_GUIDANCE_OPEN_TAG}\nThis context-window guidance replaces all previously provided context-window guidance.\n\nUse second-model context-window guidance.\n{CONTEXT_WINDOW_GUIDANCE_CLOSE_TAG}"
    );
    assert_eq!(
        developer_texts
            .iter()
            .filter(|text| **text == expected_guidance)
            .count(),
        1,
        "the active model's guidance should be emitted once by world state"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_budget_ignores_invalid_model_message_defaults() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let mut zero_reminder_threshold = model_token_budget_config();
    zero_reminder_threshold.reminder_threshold_tokens = 0;
    let mut negative_fallback_buffer = model_token_budget_config();
    negative_fallback_buffer.auto_compact_fallback_buffer_tokens = -1;
    let mut oversized_reminder = model_token_budget_config();
    oversized_reminder.reminder_message_template = "x".repeat(2_001).into();
    let mut oversized_guidance = model_token_budget_config();
    oversized_guidance.guidance_message = "x".repeat(2_001).into();
    let mut oversized_fallback = model_token_budget_config();
    oversized_fallback.auto_compact_fallback_prompt = "x".repeat(2_001).into();

    for model_defaults in [
        zero_reminder_threshold,
        negative_fallback_buffer,
        oversized_reminder,
        oversized_guidance,
        oversized_fallback,
    ] {
        let server = start_mock_server().await;
        let response = mount_sse_once(&server, sse_completed("resp-1")).await;
        let test = test_codex()
            .with_model_info_override("gpt-5.2", move |model_info| {
                model_info
                    .model_messages
                    .as_mut()
                    .expect("bundled model should have model messages")
                    .token_budget = Some(model_defaults);
            })
            .with_config(|config| {
                config.model_context_window = Some(CONFIGURED_CONTEXT_WINDOW);
                config
                    .features
                    .enable(Feature::TokenBudget)
                    .expect("test config should allow token budget");
            })
            .build_with_auto_env(&server)
            .await?;

        test.submit_turn("inspect invalid model-owned context guidance")
            .await?;

        assert!(
            !response
                .single_request()
                .message_input_texts("developer")
                .iter()
                .any(|text| text.starts_with(CONTEXT_WINDOW_GUIDANCE_OPEN_TAG)),
            "invalid model-owned token-budget settings must not enter the model context"
        );
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_token_budget_defaults_do_not_enable_disabled_feature() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let response = mount_sse_once(&server, sse_completed("resp-1")).await;
    let test = test_codex()
        .with_model_info_override("gpt-5.2", |model_info| {
            model_info
                .model_messages
                .as_mut()
                .expect("bundled model should have model messages")
                .token_budget = Some(model_token_budget_config());
        })
        .with_config(|config| {
            config
                .features
                .disable(Feature::TokenBudget)
                .expect("test config should allow token budget to be disabled");
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_turn("inspect disabled context guidance")
        .await?;

    let request = response.single_request();
    assert!(token_budget_contexts(&request).is_empty());
    assert!(
        !request
            .message_input_texts("developer")
            .iter()
            .any(|text| text.contains("Use the model-owned context-window guidance."))
    );

    Ok(())
}

#[test_case(false; "root")]
#[test_case(true; "cached_subagent")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_budget_context_injects_plain_thread_hint_text(cached_subagent: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let rmcp_test_server_bin = stdio_server_bin()?;
    let test = test_codex()
        .with_model_info_override("gpt-5.5", |model| model.use_responses_lite = true)
        .with_config(move |config| {
            config
                .features
                .set_enabled(Feature::McpConnectionSharing, !cached_subagent)
                .expect("use a cacheable legacy catalog for the subagent");
            config.model_context_window = Some(CONFIGURED_CONTEXT_WINDOW);
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("test config should allow token budget");
            let mut servers = config.mcp_servers.get().clone();
            servers.insert(
                "notes".to_string(),
                McpServerConfig {
                    auth: Default::default(),
                    transport: McpServerTransportConfig::Stdio {
                        command: rmcp_test_server_bin,
                        args: Vec::new(),
                        env: None,
                        env_vars: Vec::new(),
                        cwd: None,
                    },
                    environment_id: "local".to_string(),
                    enabled: true,
                    required: false,
                    startup_readiness: Default::default(),
                    supports_parallel_tool_calls: false,
                    tool_input_schema_max_bytes: None,
                    omit_tools_from: None,
                    disabled_reason: None,
                    upstream_url: None,
                    startup_timeout_sec: Some(Duration::from_secs(10)),
                    tool_timeout_sec: None,
                    default_tools_approval_mode: None,
                    enabled_tools: Some(vec!["thread_hint".to_string()]),
                    disabled_tools: None,
                    scopes: None,
                    oauth: None,
                    oauth_resource: None,
                    tools: HashMap::new(),
                },
            );
            config
                .mcp_servers
                .set(servers)
                .expect("test mcp servers should accept any configuration");
        })
        .build(&server)
        .await?;
    wait_for_mcp_server(&test.codex, "notes").await?;
    let (thread, thread_id) = if cached_subagent {
        let subagent = test
            .thread_manager
            .start_thread(StartThreadOptions {
                session_source: Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                    parent_thread_id: test.session_configured.thread_id,
                    depth: 1,
                    agent_path: None,
                    agent_nickname: None,
                    agent_role: None,
                })),
                ..test.start_thread_options().await
            })
            .await?;
        wait_for_event(&subagent.thread, |event| {
            matches!(event, EventMsg::McpStartupComplete(_))
        })
        .await;
        let (mcp_config, _) = subagent
            .thread
            .current_mcp_config_and_runtime_context()
            .await;
        assert_eq!(
            subagent
                .thread
                .mcp_connection_statuses(&mcp_config)
                .await
                .get(&McpServerKey::unscoped("notes")),
            Some(&McpServerConnectionStatus::NotStarted),
        );
        (subagent.thread, subagent.thread_id)
    } else {
        (Arc::clone(&test.codex), test.session_configured.thread_id)
    };
    let responses = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;

    thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "inject the history hint".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&thread, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let request = responses.single_request();
    let token_budgets = token_budget_contexts(&request);
    assert_eq!(token_budgets.len(), 1);
    let captures = assert_regex_match(
        &format!(
            r"^{CONTEXT_WINDOW_OPEN_TAG}\nAgent name: /root\nFirst context window id: ([0-9a-f-]{{36}})\nCurrent context window id: ([0-9a-f-]{{36}})\nmanual history hint for thread {thread_id}\nunstructured notes/thread_hint fixture result\n{CONTEXT_WINDOW_CLOSE_TAG}$"
        ),
        &token_budgets[0],
    );
    assert_eq!(
        captures.get(1).expect("first window id capture").as_str(),
        captures.get(2).expect("current window id capture").as_str()
    );
    let tools = request.inputs_of_type("additional_tools");
    assert_eq!(tools.len(), 1);
    assert!(
        namespace_child_tool(&tools[0], "mcp__notes", "thread_hint").is_none(),
        "thread_hint should be hidden from model tool exposure"
    );
    let metadata = request.input().into_iter().find_map(|item| {
        let index = item["content"].as_array()?.iter().position(|content| {
            content["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("manual history hint for thread "))
        })?;
        Some(
            item["internal_chat_message_metadata_passthrough"]["content_item_metadata"][index]
                .clone(),
        )
    });
    assert_eq!(
        metadata,
        Some(json!(ContentItemMetadata::tool(Some(
            "mcp__notes".to_string().into()
        )))),
        "the first Notes hint must retain its exact tool namespace"
    );
    thread.shutdown_and_wait().await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_budget_reminder_emits_after_crossing_compaction_threshold() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_completed_with_tokens("resp-1", /*total_tokens*/ 8_000),
            ]),
            sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
        ],
    )
    .await;
    let test = test_codex()
        .with_config(|config| {
            config.model_context_window = Some(10_000);
            config.token_budget = Some(TokenBudgetConfig {
                reminder_threshold_tokens: Some(2_000),
                ..TokenBudgetConfig::default()
            });
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("test config should allow token budget");
        })
        .build(&server)
        .await?;

    test.submit_turn("cross threshold").await?;
    // The pending 1,000 tokens must not reset the window before the model sees the reminder.
    test.submit_turn(&"x".repeat(4_000)).await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 2);
    let initial_context = token_budget_contexts(&requests[0]);
    assert_eq!(initial_context.len(), 1);
    let reminder = "Your context window is nearly exhausted (only 1000 tokens remaining) and will be automatically reset for you soon. Once reset, message items in current context window will be cleared in the new window, but notes and history items will be persistent across windows.";
    assert_eq!(
        requests[1]
            .message_input_texts("developer")
            .into_iter()
            .filter(|text| text == reminder)
            .count(),
        1
    );
    assert_eq!(token_budget_contexts(&requests[1]), initial_context);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_budget_reminder_uses_body_after_prefix_window() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_completed_with_tokens("resp-1", /*total_tokens*/ 8_000),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_completed_with_tokens("resp-2", /*total_tokens*/ 8_600),
            ]),
            sse(vec![ev_response_created("resp-3"), ev_completed("resp-3")]),
        ],
    )
    .await;
    let test = test_codex()
        .with_config(|config| {
            config.model_context_window = Some(10_000);
            config.model_auto_compact_token_limit = Some(1_000);
            config.model_auto_compact_token_limit_scope =
                AutoCompactTokenLimitScope::BodyAfterPrefix;
            config.token_budget = Some(TokenBudgetConfig {
                reminder_threshold_tokens: Some(600),
                ..TokenBudgetConfig::default()
            });
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("test config should allow token budget");
        })
        .build(&server)
        .await?;

    test.submit_turn("establish prefix").await?;
    test.submit_turn("grow body").await?;
    test.submit_turn("observe reminder").await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 3);
    let reminder = "Your context window is nearly exhausted (only 400 tokens remaining) and will be automatically reset for you soon. Once reset, message items in current context window will be cleared in the new window, but notes and history items will be persistent across windows.";
    assert!(
        requests[1]
            .message_input_texts("developer")
            .into_iter()
            .all(|text| text != reminder),
        "first-window prefix should not count against the body-after-prefix reminder threshold"
    );
    assert_eq!(
        requests[2]
            .message_input_texts("developer")
            .into_iter()
            .filter(|text| text == reminder)
            .count(),
        1
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_context_remaining_returns_token_budget_remaining_fragment() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let call_id = "remaining-call";
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_assistant_message("msg-1", "noted"),
                ev_completed_with_tokens("resp-1", /*total_tokens*/ 2_500),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_function_call(call_id, "get_context_remaining", "{}"),
                ev_completed_with_tokens("resp-2", /*total_tokens*/ 2_500),
            ]),
            sse(vec![
                ev_response_created("resp-3"),
                ev_assistant_message("msg-3", "done"),
                ev_completed("resp-3"),
            ]),
        ],
    )
    .await;
    let test = test_codex()
        .with_config(|config| {
            config.model_context_window = Some(10_000);
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("test config should allow token budget");
        })
        .build(&server)
        .await?;

    test.submit_turn("spend some tokens").await?;
    test.submit_turn("check remaining context").await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        tool_names(&requests[1])
            .iter()
            .any(|name| name == "get_context_remaining"),
        "get_context_remaining should be exposed when token budget is enabled"
    );

    let remaining_context = "You have 6500 tokens left in this context window.".to_string();
    let token_budgets = token_budget_contexts(&requests[1]);
    assert_eq!(token_budgets.len(), 1);
    token_budget_window_ids(&token_budgets[0], "/root");
    assert_eq!(
        requests[2].function_call_output_content_and_success(call_id),
        Some((Some(remaining_context), None))
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_context_remaining_uses_body_after_prefix_window() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let call_id = "remaining-call";
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_assistant_message("msg-1", "noted"),
                ev_completed_with_usage(
                    "resp-1", /*input_tokens*/ 2_000, /*output_tokens*/ 500,
                ),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_function_call(call_id, "get_context_remaining", "{}"),
                ev_completed_with_tokens("resp-2", /*total_tokens*/ 2_500),
            ]),
            sse(vec![
                ev_response_created("resp-3"),
                ev_assistant_message("msg-3", "done"),
                ev_completed("resp-3"),
            ]),
        ],
    )
    .await;
    let test = test_codex()
        .with_config(|config| {
            config.model_context_window = Some(10_000);
            config.model_auto_compact_token_limit = Some(7_000);
            config.model_auto_compact_token_limit_scope =
                AutoCompactTokenLimitScope::BodyAfterPrefix;
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("test config should allow token budget");
        })
        .build(&server)
        .await?;

    test.submit_turn("spend some tokens").await?;
    test.submit_turn("check remaining context").await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        tool_names(&requests[1])
            .iter()
            .any(|name| name == "get_context_remaining"),
        "get_context_remaining should be exposed when token budget is enabled"
    );

    let remaining_context = "You have 6500 tokens left in this context window.".to_string();
    assert_eq!(
        requests[2].function_call_output_content_and_success(call_id),
        Some((Some(remaining_context), None))
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_context_remaining_returns_unknown_when_threshold_is_unbounded() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let call_id = "remaining-call";
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(call_id, "get_context_remaining", "{}"),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "done"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let test = test_codex()
        .with_model_info_override("gpt-5.2", |model_info| {
            model_info.context_window = None;
            model_info.max_context_window = None;
        })
        .with_config(|config| {
            config.model_context_window = None;
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("test config should allow token budget");
        })
        .build(&server)
        .await?;

    test.submit_turn("check remaining context").await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        tool_names(&requests[0])
            .iter()
            .any(|name| name == "get_context_remaining"),
        "get_context_remaining should be exposed when token budget is enabled"
    );

    assert_eq!(token_budget_contexts(&requests[0]), Vec::<String>::new());
    assert_eq!(
        requests[1].function_call_output_content_and_success(call_id),
        Some((
            Some("You have unknown tokens left in this context window.".to_string()),
            None,
        ))
    );

    Ok(())
}

#[test_case(false; "token_budget_only")]
#[test_case(true; "with_client_developer_retention")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_budget_context_uses_new_window_after_compaction(
    retain_client_developer_messages: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_assistant_message("msg-1", "assistant before compact"),
                ev_completed("resp-1"),
            ]),
            sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
        ],
    )
    .await;
    let mut model_provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    model_provider.base_url = Some(format!("{}/v1", server.uri()));
    model_provider.supports_websockets = false;

    let test = test_codex()
        .with_config(move |config| {
            config.model_provider = model_provider;
            config.model_context_window = Some(CONFIGURED_CONTEXT_WINDOW);
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("test config should allow token budget");
            if retain_client_developer_messages {
                config
                    .features
                    .enable(Feature::RetainClientDeveloperMessages)
                    .expect("test config should allow client developer retention");
            }
        })
        .build(&server)
        .await?;

    if retain_client_developer_messages {
        test.codex
            .inject_response_items(vec![serde_json::from_value(json!({
                "type": "message",
                "role": "developer",
                "content": [{"type": "input_text", "text": "CLIENT_DEVELOPER_INSTRUCTIONS"}]
            }))?])
            .await?;
    }
    test.submit_turn("before compact").await?;
    test.codex.submit(Op::Compact).await?;
    assert_context_compaction_item_lifecycle(&test.codex).await;
    test.submit_turn("after compact").await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 2);

    let initial_token_budget = token_budget_contexts(&requests[0]);
    assert_eq!(initial_token_budget.len(), 1);
    let (initial_first_window_id, initial_previous_window_id, initial_window_id) =
        token_budget_window_ids(&initial_token_budget[0], "/root");
    let initial_turn_metadata: Value = serde_json::from_str(
        &requests[0]
            .header("x-codex-turn-metadata")
            .expect("initial context window metadata"),
    )?;
    assert_eq!(
        initial_turn_metadata["context_window_id"].as_str(),
        Some(initial_window_id.as_str())
    );
    let post_compaction_token_budget = token_budget_contexts(&requests[1]);
    assert_eq!(post_compaction_token_budget.len(), 1);
    let (
        post_compaction_first_window_id,
        post_compaction_previous_window_id,
        post_compaction_window_id,
    ) = token_budget_window_ids(&post_compaction_token_budget[0], "/root");
    let post_compaction_turn_metadata: Value = serde_json::from_str(
        &requests[1]
            .header("x-codex-turn-metadata")
            .expect("post-compaction context window metadata"),
    )?;
    assert_eq!(
        post_compaction_turn_metadata["context_window_id"].as_str(),
        Some(post_compaction_window_id.as_str())
    );
    assert_eq!(initial_previous_window_id, None);
    assert_eq!(initial_first_window_id, initial_window_id);
    assert_eq!(post_compaction_first_window_id, initial_first_window_id);
    assert_eq!(
        post_compaction_previous_window_id.as_deref(),
        Some(initial_window_id.as_str())
    );
    assert_ne!(post_compaction_window_id, initial_window_id);
    assert!(
        !requests[1].body_contains_text("before compact"),
        "token budget compaction should drop prior user messages"
    );
    assert!(
        !requests[1].body_contains_text("assistant before compact"),
        "token budget compaction should drop prior assistant messages"
    );
    assert_eq!(
        requests[1].body_contains_text("CLIENT_DEVELOPER_INSTRUCTIONS"),
        retain_client_developer_messages,
        "token budget compaction should retain client-authored developer messages when enabled"
    );
    assert!(
        requests[1].body_contains_text("after compact"),
        "follow-up should still include the new turn input"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_budget_compaction_runs_compact_hooks() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let test = test_codex()
        .with_pre_build_hook(write_token_budget_compact_hooks)
        .with_config(|config| {
            config.model_context_window = Some(CONFIGURED_CONTEXT_WINDOW);
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("test config should allow token budget");
            trust_discovered_hooks(config);
        })
        .build(&server)
        .await?;

    test.codex.submit(Op::Compact).await?;

    let pre_compact = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::HookCompleted(completed)
            if completed.run.event_name == HookEventName::PreCompact =>
        {
            Some(completed.clone())
        }
        _ => None,
    })
    .await;
    assert_eq!(pre_compact.run.status, HookRunStatus::Completed);

    let post_compact = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::HookCompleted(completed)
            if completed.run.event_name == HookEventName::PostCompact =>
        {
            Some(completed.clone())
        }
        _ => None,
    })
    .await;
    assert_eq!(post_compact.run.status, HookRunStatus::Completed);
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    Ok(())
}

#[test_case(false; "token_budget_only")]
#[test_case(true; "with_client_developer_retention")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_budget_mid_turn_auto_compaction_resets_before_active_follow_up(
    retain_client_developer_messages: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let call_id = "remaining-call";
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(call_id, "get_context_remaining", "{}"),
                ev_completed_with_tokens("resp-1", /*total_tokens*/ 9_500),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "done"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let mut model_provider = built_in_model_providers(/*openai_base_url*/ None)["openai"].clone();
    model_provider.name = "OpenAI (test)".into();
    model_provider.base_url = Some(format!("{}/v1", server.uri()));
    model_provider.supports_websockets = false;
    let test = test_codex()
        .with_model_info_override("gpt-5.2", |model_info| {
            model_info
                .model_messages
                .as_mut()
                .expect("bundled model should have model messages")
                .token_budget = Some(model_token_budget_config());
        })
        .with_config(move |config| {
            config.model_provider = model_provider;
            config.model_context_window = Some(10_000);
            config.token_budget = Some(TokenBudgetConfig {
                reminder_threshold_tokens: Some(16_384),
                reminder_message_template: "Bridge reminder: {n_remaining} tokens remain."
                    .to_string(),
                ..TokenBudgetConfig::default()
            });
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("test config should allow token budget");
            if retain_client_developer_messages {
                config
                    .features
                    .enable(Feature::RetainClientDeveloperMessages)
                    .expect("test config should allow client developer retention");
            }
        })
        .build(&server)
        .await?;

    if retain_client_developer_messages {
        test.codex
            .inject_response_items(vec![serde_json::from_value(json!({
                "type": "message",
                "role": "developer",
                "content": [{"type": "input_text", "text": "MID_TURN_CLIENT_INSTRUCTIONS"}]
            }))?])
            .await?;
    }
    test.submit_turn("trigger mid-turn auto compaction").await?;

    let requests = responses.requests();
    assert_eq!(
        requests.len(),
        2,
        "token-budget auto-compaction should reset locally before the continuation"
    );
    assert!(
        !requests
            .iter()
            .any(|request| request
                .body_contains_text("Use the model-owned context-window guidance.")),
        "an explicit token-budget config must not inherit model-owned guidance"
    );
    assert!(
        !requests
            .iter()
            .any(|request| request.body_contains_text(AUTO_COMPACT_FALLBACK_PROMPT)),
        "an explicit token-budget config must not enable model-owned fallback"
    );
    assert!(
        !requests[1].input().iter().any(|item| {
            item.get("type").and_then(Value::as_str) == Some("function_call_output")
                && item.get("call_id").and_then(Value::as_str) == Some(call_id)
        }),
        "fresh token-budget windows should drop active tool output with the prior history"
    );

    let initial_token_budget = token_budget_contexts(&requests[0]);
    assert_eq!(initial_token_budget.len(), 1);
    let (initial_first_window_id, _, initial_window_id) =
        token_budget_window_ids(&initial_token_budget[0], "/root");
    let follow_up_token_budget = token_budget_contexts(&requests[1]);
    assert_eq!(follow_up_token_budget.len(), 1);
    let (follow_up_first_window_id, follow_up_previous_window_id, follow_up_window_id) =
        token_budget_window_ids(&follow_up_token_budget[0], "/root");
    assert_eq!(follow_up_first_window_id, initial_first_window_id);
    assert_eq!(
        follow_up_previous_window_id.as_deref(),
        Some(initial_window_id.as_str())
    );
    assert!(
        !requests[1].body_contains_text("trigger mid-turn auto compaction"),
        "fresh token-budget windows should drop prior user messages"
    );
    assert_eq!(
        requests[1].body_contains_text("MID_TURN_CLIENT_INSTRUCTIONS"),
        retain_client_developer_messages,
        "mid-turn token-budget compaction should retain client-authored developer messages when enabled"
    );
    assert_ne!(
        follow_up_window_id, initial_window_id,
        "mid-turn token-budget auto-compaction should reset the context window"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_budget_auto_compact_fallback_uses_buffer_until_new_context() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let trigger_call_id = "trigger-call";
    let remaining_call_id = "remaining-in-fallback";
    let fallback_call_id = "fallback-call";
    let new_context_call_id = "new-context-call";
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(trigger_call_id, "get_context_remaining", "{}"),
                ev_completed_with_tokens("resp-1", /*total_tokens*/ 9_500),
            ]),
            sse(vec![
                ev_response_created("fallback-tool-resp"),
                ev_function_call(remaining_call_id, "get_context_remaining", "{}"),
                ev_exec_command_call(fallback_call_id, "echo fallback-note > fallback-note.txt"),
                ev_completed_with_tokens("fallback-tool-resp", /*total_tokens*/ 10_000),
            ]),
            sse(vec![
                ev_response_created("new-context-resp"),
                ev_function_call(new_context_call_id, "new_context", "{}"),
                ev_completed_with_tokens("new-context-resp", /*total_tokens*/ 10_500),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "done"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let test = test_codex()
        .with_config(|config| {
            config.model_provider.name = "OpenAI (test)".into();
            config.model_context_window = Some(50_000);
            config.model_auto_compact_token_limit = Some(9_000);
            config.token_budget = Some(TokenBudgetConfig {
                auto_compact_fallback_prompt: Some(AUTO_COMPACT_FALLBACK_PROMPT.to_string()),
                auto_compact_fallback_buffer_tokens: Some(4_000),
                ..TokenBudgetConfig::default()
            });
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("test config should allow token budget");
        })
        .build(&server)
        .await?;

    test.submit_turn("trigger auto compact fallback").await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 4);
    let fallback_request = &requests[1];
    assert!(
        fallback_request
            .message_input_texts("developer")
            .iter()
            .any(|text| text == AUTO_COMPACT_FALLBACK_PROMPT),
        "fallback prompt should be injected as a developer message"
    );
    assert!(
        tool_names(fallback_request)
            .iter()
            .any(|name| name == "get_context_remaining"),
        "fallback should preserve the normal tool surface"
    );
    // Streaming tools can start before their own response.completed usage arrives.
    // The fallback step always observes the preceding response's 9,500 tokens.
    assert_eq!(
        requests[2].function_call_output_text(remaining_call_id),
        Some("You have 0 tokens left in this context window.".to_string())
    );
    let initial_context = token_budget_contexts(&requests[0]);
    assert_eq!(token_budget_contexts(fallback_request), initial_context);
    assert_eq!(token_budget_contexts(&requests[2]), initial_context);
    assert!(requests[2].body_contains_text(AUTO_COMPACT_FALLBACK_PROMPT));
    assert!(requests[2].body_contains_text(fallback_call_id));
    let (_, _, initial_window_id) = token_budget_window_ids(&initial_context[0], "/root");
    let follow_up_context = token_budget_contexts(&requests[3]);
    let (_, previous_window_id, follow_up_window_id) =
        token_budget_window_ids(&follow_up_context[0], "/root");
    assert_eq!(
        previous_window_id.as_deref(),
        Some(initial_window_id.as_str())
    );
    assert_ne!(follow_up_window_id, initial_window_id);
    assert!(!requests[3].body_contains_text(AUTO_COMPACT_FALLBACK_PROMPT));
    assert_eq!(
        requests[3].function_call_output_text(fallback_call_id),
        None
    );
    assert_eq!(
        std::fs::read_to_string(test.workspace_path("fallback-note.txt"))?.trim(),
        "fallback-note"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_budget_auto_compact_fallback_rolls_over_after_buffer() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call("trigger-call", "get_context_remaining", "{}"),
                ev_completed_with_tokens("resp-1", /*total_tokens*/ 9_500),
            ]),
            sse(vec![
                ev_response_created("fallback-resp"),
                ev_function_call("buffer-call", "get_context_remaining", "{}"),
                ev_completed_with_tokens("fallback-resp", /*total_tokens*/ 13_500),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-2", "done"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let test = test_codex()
        .with_config(|config| {
            config.model_provider.name = "OpenAI (test)".into();
            config.model_context_window = Some(50_000);
            config.model_auto_compact_token_limit = Some(9_000);
            config.token_budget = Some(TokenBudgetConfig {
                auto_compact_fallback_prompt: Some(AUTO_COMPACT_FALLBACK_PROMPT.to_string()),
                auto_compact_fallback_buffer_tokens: Some(4_000),
                ..TokenBudgetConfig::default()
            });
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("test config should allow token budget");
        })
        .build(&server)
        .await?;

    test.submit_turn("exhaust the fallback buffer").await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 3);
    let fallback_request = &requests[1];
    assert!(
        fallback_request
            .message_input_texts("developer")
            .iter()
            .any(|text| text == AUTO_COMPACT_FALLBACK_PROMPT)
    );
    assert!(!requests[2].body_contains_text(AUTO_COMPACT_FALLBACK_PROMPT));
    assert!(!requests[2].body_contains_text("exhaust the fallback buffer"));
    assert_eq!(requests[2].function_call_output_text("buffer-call"), None);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_context_tool_skips_auto_compact_fallback() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let call_id = "new-window-call";
    let continue_call_id = "continue-call";
    let continue_args = json!({
        "plan": [
            {"step": "Continue in the new context window", "status": "in_progress"}
        ],
    })
    .to_string();
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(call_id, "new_context", "{}"),
                ev_completed_with_tokens("resp-1", /*total_tokens*/ 9_500),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_function_call(continue_call_id, "update_plan", &continue_args),
                ev_completed("resp-2"),
            ]),
            sse(vec![
                ev_response_created("resp-3"),
                ev_assistant_message("msg-3", "done"),
                ev_completed("resp-3"),
            ]),
        ],
    )
    .await;
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    install(&mut extensions, |config: &Config| SkillsExtensionConfig {
        include_instructions: config.include_skill_instructions,
        catalog_layout: config.skill_catalog_layout,
        catalog_deltas_enabled: config.features.enabled(Feature::SkillCatalogDeltas),
        omit_descriptions: false,
        max_context_tokens: config.skill_max_context_tokens,
        bundled_skills_enabled: config.bundled_skills_enabled(),
        cloud_skill_enabled: config.cloud_skill_enabled,
    });
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            config.update_plan_enabled = true;
            config.model_context_window = Some(10_000);
            config.token_budget = Some(TokenBudgetConfig {
                auto_compact_fallback_prompt: Some(AUTO_COMPACT_FALLBACK_PROMPT.to_string()),
                auto_compact_fallback_buffer_tokens: Some(4_000),
                ..TokenBudgetConfig::default()
            });
            config
                .features
                .enable(Feature::TokenBudget)
                .expect("test config should allow token budget");
        })
        .build(&server)
        .await?;

    test.submit_turn("request new context window").await?;

    let requests = responses.requests();
    assert_eq!(requests.len(), 3);
    assert!(!requests[1].body_contains_text(AUTO_COMPACT_FALLBACK_PROMPT));
    assert!(
        tool_names(&requests[0])
            .iter()
            .any(|name| name == "new_context"),
        "new_context should be exposed when token budget is enabled"
    );
    let initial_token_budget = token_budget_contexts(&requests[0]);
    assert_eq!(initial_token_budget.len(), 1);
    let (initial_first_window_id, _, initial_window_id) =
        token_budget_window_ids(&initial_token_budget[0], "/root");
    let new_window_token_budget = token_budget_contexts(&requests[2]);
    assert_eq!(new_window_token_budget.len(), 1);
    let (new_first_window_id, new_previous_window_id, new_window_id) =
        token_budget_window_ids(&new_window_token_budget[0], "/root");
    assert_eq!(new_first_window_id, initial_first_window_id);
    assert_eq!(
        new_previous_window_id.as_deref(),
        Some(initial_window_id.as_str())
    );
    assert_ne!(new_window_id, initial_window_id);
    assert!(
        !requests[2].body_contains_text("request new context window"),
        "new_context should drop the prior window history before continuing the turn"
    );
    assert_eq!(
        requests[2].function_call_output_text(continue_call_id),
        Some("Plan updated".to_string())
    );
    let snapshot = context_snapshot::format_labeled_requests_snapshot(
        "New context window tool installs fresh full context before the next follow-up request.",
        &[("Final Follow-Up Request", &requests[2])],
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    );
    insta::assert_snapshot!(
        "token_budget_new_context_window_tool_full_context",
        snapshot
    );

    Ok(())
}
