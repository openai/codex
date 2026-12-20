use anyhow::Result;
use codex_core::RestrictRootCapabilities;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_features::Feature;
use codex_history::RetainedContextEntry;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::AgentMessageDelivery;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::AsyncUserInputQuestion;
use codex_protocol::items::MessageFileEnvironment;
use codex_protocol::items::TurnItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use codex_protocol::openai_models::ToolMessage;
use codex_protocol::openai_models::ToolMessages;
use codex_protocol::openai_models::ToolMode;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::user_input::UserInput;
use codex_utils_path_uri::LegacyAppPathString;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_custom_tool_call;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::ev_tool_search_call;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::namespace_child_tool;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use pretty_assertions::assert_eq;
use serde_json::json;
use test_case::test_case;

fn expected_file_environment(test: &TestCodex) -> Option<MessageFileEnvironment> {
    let executor = test.executor_environment();
    executor.environment().is_remote().then(|| {
        let selection = executor.selection();
        MessageFileEnvironment {
            environment_id: selection.environment_id.clone(),
            cwd: Some(LegacyAppPathString::from(selection.cwd.clone())),
            workspace_roots: selection
                .workspace_roots
                .iter()
                .cloned()
                .map(LegacyAppPathString::from)
                .collect(),
        }
    })
}

enum ThreadKind {
    Root,
    NativeChild,
    HostRestricted,
}

#[test_case(ThreadKind::Root, None, true, false; "root_without_capability")]
#[test_case(ThreadKind::Root, Some("send_user_message_async"), true, true; "legacy_capability_enabled")]
#[test_case(ThreadKind::Root, Some("send_user_message_async"), false, false; "legacy_capability_disabled")]
#[test_case(ThreadKind::Root, Some("request_user_input_async"), true, true; "current_capability_enabled")]
#[test_case(ThreadKind::Root, Some("request_user_input_async"), false, false; "current_capability_disabled")]
#[test_case(ThreadKind::NativeChild, Some("request_user_input_async"), true, false; "subagent")]
#[test_case(ThreadKind::HostRestricted, Some("request_user_input_async"), true, false; "host_restricted")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_question_registration_respects_user_input_setting(
    thread_kind: ThreadKind,
    catalog_tool: Option<&'static str>,
    enabled: bool,
    expect_question_tool: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let test = test_codex()
        .with_model_info_override("gpt-5.2", move |model| {
            model.supports_search_tool = false;
            model.deferred_message_user_tools = true;
            model.tool_mode = Some(ToolMode::CodeModeOnly);
            model.experimental_supported_tools = catalog_tool
                .into_iter()
                .chain(["send_message_to_user_async"])
                .map(str::to_string)
                .collect();
        })
        .with_config(move |config| {
            config.experimental_request_user_input_enabled = enabled;
        })
        .build_with_auto_env(&server)
        .await?;
    let session_source = match thread_kind {
        ThreadKind::Root => SessionSource::Exec,
        ThreadKind::NativeChild => SessionSource::SubAgent(SubAgentSource::Other("test".into())),
        ThreadKind::HostRestricted => SessionSource::Custom("host".into()),
    };
    let mut options = StartThreadOptions {
        session_source: Some(session_source),
        ..StartThreadOptions::new(test.config.clone())
    };
    if matches!(thread_kind, ThreadKind::HostRestricted) {
        options
            .thread_extension_init
            .insert(RestrictRootCapabilities);
    }
    let thread = test.thread_manager.start_thread(options).await?.thread;
    thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Report progress.".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&thread, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let body = responses.single_request().body_json();
    assert_eq!(
        namespace_child_tool(&body, "message_user", "request_user_input_async").is_some(),
        expect_question_tool,
    );
    assert_eq!(
        namespace_child_tool(&body, "message_user", "send_message_to_user_async").is_some(),
        matches!(thread_kind, ThreadKind::Root),
    );
    Ok(())
}

#[test_case(SessionSource::Exec, None, false; "root_without_tool")]
#[test_case(SessionSource::Exec, Some("send_message_to_user_async"), true; "root_with_tool")]
#[test_case(SessionSource::Exec, Some("send_user_message_async"), false; "root_with_legacy_question_capability")]
#[test_case(SessionSource::SubAgent(SubAgentSource::Other("test".to_string())), Some("send_message_to_user_async"), false; "subagent")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persistent_async_message_guidance_follows_tool_availability(
    session_source: SessionSource,
    catalog_tool: Option<&'static str>,
    expect_tool_guidance: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let test = test_codex()
        .with_model_info_override("gpt-5.2", move |model| {
            model.supports_search_tool = false;
            model.deferred_message_user_tools = true;
            model.tool_mode = Some(ToolMode::CodeModeOnly);
            model
                .experimental_supported_tools
                .retain(|tool| tool != "send_message_to_user_async");
            model
                .experimental_supported_tools
                .extend(catalog_tool.map(str::to_owned));
            model
                .supported_reasoning_levels
                .push(ReasoningEffortPreset {
                    effort: ReasoningEffort::Persistent,
                    description: ReasoningEffort::Persistent.to_string(),
                });
            let messages = model
                .model_messages
                .as_mut()
                .expect("model instruction metadata");
            messages.persistent_instructions = None;
            messages.tools = Some(ToolMessages {
                send_user_message_async: Some(ToolMessage {
                    description: Some("Catalog async message description.".into()),
                    ..Default::default()
                }),
                ..Default::default()
            });
        })
        .with_config(|config| {
            config.model_reasoning_effort = Some(ReasoningEffort::Persistent);
        })
        .build_with_auto_env(&server)
        .await?;
    let thread = test
        .thread_manager
        .start_thread(StartThreadOptions {
            session_source: Some(session_source),
            ..StartThreadOptions::new(test.config.clone())
        })
        .await?
        .thread;
    thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Report progress.".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&thread, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let request = responses.single_request();
    let persistent_instructions = request
        .message_input_texts("developer")
        .into_iter()
        .find(|text| text.starts_with("<persistent_mode>"))
        .expect("persistent guidance should remain available to every agent");
    assert_eq!(
        persistent_instructions.contains("via message_user.send_message_to_user_async"),
        expect_tool_guidance,
    );
    assert_eq!(
        namespace_child_tool(
            &request.body_json(),
            "message_user",
            "send_message_to_user_async",
        )
        .is_some(),
        expect_tool_guidance,
    );

    Ok(())
}

const ROOT_MESSAGES: &str = "[features]\nsend_message_to_user_async = true";
const EXPLICIT_ROOT_MESSAGES: &str =
    "[features.send_message_to_user_async]\nroot_agent = true\nsubagents = false";
const SUBAGENT_MESSAGES: &str =
    "[features.send_message_to_user_async]\nroot_agent = false\nsubagents = true";

#[test_case(SessionSource::Exec, None, "", false; "root_without_opt_in")]
#[test_case(SessionSource::Exec, None, "[features]\nsend_async_message = true", false; "root_with_retired_feature")]
#[test_case(SessionSource::Exec, Some("send_user_message_async"), "", false; "root_with_legacy_question_tool")]
#[test_case(SessionSource::Exec, Some("request_user_input_async"), "", false; "root_with_question_tool")]
#[test_case(SessionSource::Exec, Some("send_message_to_user_async"), SUBAGENT_MESSAGES, true; "root_with_catalog_opt_in")]
#[test_case(SessionSource::Exec, None, ROOT_MESSAGES, true; "root_with_feature_opt_in")]
#[test_case(SessionSource::Exec, None, EXPLICIT_ROOT_MESSAGES, true; "root_with_named_opt_in")]
#[test_case(SessionSource::Exec, Some("send_message_to_user_async"), ROOT_MESSAGES, true; "root_with_both_opt_ins")]
#[test_case(SessionSource::Exec, None, SUBAGENT_MESSAGES, false; "child_opt_in_does_not_enable_root")]
#[test_case(SessionSource::SubAgent(SubAgentSource::Other("test".to_string())), Some("send_message_to_user_async"), "", false; "subagent_with_catalog_opt_in")]
#[test_case(SessionSource::SubAgent(SubAgentSource::Other("test".to_string())), None, ROOT_MESSAGES, false; "subagent_with_feature_opt_in")]
#[test_case(SessionSource::SubAgent(SubAgentSource::Other("test".to_string())), Some("send_message_to_user_async"), ROOT_MESSAGES, false; "subagent_with_both_opt_ins")]
#[test_case(SessionSource::SubAgent(SubAgentSource::Compact), None, SUBAGENT_MESSAGES, false; "compaction_helper_cannot_message_user")]
#[test_case(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
    parent_thread_id: codex_protocol::ThreadId::new(), depth: 1, agent_path: None,
    agent_nickname: None, agent_role: None,
}), Some("send_message_to_user_async"), ROOT_MESSAGES, false; "spawned_child_requires_opt_in")]
#[test_case(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
    parent_thread_id: codex_protocol::ThreadId::new(), depth: 1, agent_path: None,
    agent_nickname: None, agent_role: None,
}), Some("send_message_to_user_async"), EXPLICIT_ROOT_MESSAGES, false; "explicitly_disabled_child_with_catalog_opt_in")]
#[test_case(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
    parent_thread_id: codex_protocol::ThreadId::new(), depth: 1, agent_path: None,
    agent_nickname: None, agent_role: None,
}), None, SUBAGENT_MESSAGES, true; "spawned_child_with_root_disabled")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn freeform_async_message_respects_independent_agent_opt_ins(
    session_source: SessionSource,
    catalog_tool: Option<&'static str>,
    feature_config: &'static str,
    expected: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let test = test_codex()
        .with_model_info_override("gpt-5.2", move |model| {
            model.supports_search_tool = false;
            model.deferred_message_user_tools = true;
            model.tool_mode = Some(ToolMode::CodeModeOnly);
            model.experimental_supported_tools =
                catalog_tool.map(str::to_string).into_iter().collect();
        })
        .with_pre_build_hook(move |home| {
            std::fs::write(home.join("config.toml"), feature_config)
                .expect("write async messaging config");
        })
        .build_with_auto_env(&server)
        .await?;
    let thread = test
        .thread_manager
        .start_thread(StartThreadOptions {
            session_source: Some(session_source),
            ..StartThreadOptions::new(test.config.clone())
        })
        .await?
        .thread;
    thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Report progress.".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&thread, |event| matches!(event, EventMsg::TurnComplete(_))).await;

    let body = responses.single_request().body_json();
    assert_eq!(
        namespace_child_tool(&body, "message_user", "send_message_to_user_async").is_some(),
        expected,
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum AsyncMessageDeferral {
    Default,
    Disabled,
    CatalogDoesNotOptIn,
}

#[test_case(ToolMode::Direct, true, None, AsyncMessageDeferral::Default; "direct_with_direct_only")]
#[test_case(ToolMode::Direct, false, None, AsyncMessageDeferral::Default; "direct_with_code_mode_opt_in")]
#[test_case(ToolMode::CodeMode, true, None, AsyncMessageDeferral::Default; "mixed_with_direct_only")]
#[test_case(ToolMode::CodeMode, false, None, AsyncMessageDeferral::Default; "mixed_with_code_mode_opt_in")]
#[test_case(ToolMode::CodeModeOnly, true, None, AsyncMessageDeferral::Default; "code_mode_only_with_direct_only")]
#[test_case(ToolMode::CodeModeOnly, false, None, AsyncMessageDeferral::Default; "code_mode_only_with_code_mode_opt_in")]
#[test_case(ToolMode::CodeModeOnly, false, Some("message_user"), AsyncMessageDeferral::Default; "message_namespace_override")]
#[test_case(ToolMode::CodeModeOnly, false, Some("user_message"), AsyncMessageDeferral::Default; "history_namespace_override")]
#[test_case(ToolMode::Direct, true, None, AsyncMessageDeferral::CatalogDoesNotOptIn; "legacy_catalog_with_native_search")]
#[test_case(ToolMode::Direct, true, None, AsyncMessageDeferral::Disabled; "direct_with_deferral_disabled")]
#[test_case(ToolMode::CodeMode, false, None, AsyncMessageDeferral::Disabled; "mixed_with_deferral_disabled")]
#[test_case(ToolMode::CodeModeOnly, false, None, AsyncMessageDeferral::Disabled; "code_mode_only_with_deferral_disabled")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn freeform_async_message_follows_tool_mode(
    mode: ToolMode,
    direct_only: bool,
    direct_only_namespace: Option<&'static str>,
    deferral: AsyncMessageDeferral,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    const TOOL: &str = "send_message_to_user_async";
    const ACCEPTED: &str = r#"{"accepted":true}"#;
    let direct_namespace = direct_only_namespace == Some("message_user");
    let deferral_disabled = matches!(deferral, AsyncMessageDeferral::Disabled);
    let catalog_opt_in = !matches!(deferral, AsyncMessageDeferral::CatalogDoesNotOptIn);
    let deferred = catalog_opt_in && !deferral_disabled && !direct_namespace;
    let server = start_mock_server().await;
    let test = test_codex()
        .with_model_info_override("gpt-5.2", move |model| {
            model.supports_search_tool = true;
            model.deferred_message_user_tools = catalog_opt_in;
            model.tool_mode = Some(mode);
            model.experimental_supported_tools = vec![
                "test_sync_tool".to_string(),
                "send_user_message_async".to_string(),
            ];
        })
        .with_pre_build_hook(move |home| {
            let deferral_config = if deferral_disabled {
                "[features]\ndefer_async_user_messaging = false\n"
            } else {
                ""
            };
            let config =
                format!("{deferral_config}{EXPLICIT_ROOT_MESSAGES}\ndirect_only = {direct_only}");
            std::fs::write(home.join("config.toml"), config).expect("write config");
        })
        .with_config(move |config| {
            config.experimental_request_user_input_enabled = true;
            config
                .features
                .enable(Feature::CodeModeToolSearch)
                .expect("enable nested search");
            config.code_mode.direct_only_tool_namespaces = direct_only_namespace
                .into_iter()
                .map(str::to_owned)
                .collect();
        })
        .build_with_auto_env(&server)
        .await?;
    // Attempt the direct send even when it is absent from the model's tool list.
    let args = r#"{"message":"  direct  "}"#;
    let mut calls = vec![
        ev_function_call_with_namespace("direct", "functions", TOOL, args),
        // Other tools remain callable directly even when CodeModeOnly hides them.
        ev_function_call_with_namespace("other", "functions", "test_sync_tool", "{}"),
    ];
    if mode != ToolMode::Direct {
        let js = r#"
            const { tools: matches } = await tools.tool_search?.({query: "send message to user async request user input async"}) ?? {tools: []};
            const match = matches.find(({name}) => name === 'message_user__send_message_to_user_async');
            const send = tools.message_user__send_message_to_user_async ?? (match && tools[match.name]);
            const question = matches.some(({name}) => name === 'message_user__request_user_input_async');
            const result = send && await send({message: '  nested  '});
            text((result ?? 'unavailable') + '\n' + question + '\n' + typeof tools.message_user__request_user_input_async);
        "#;
        calls.push(ev_custom_tool_call("nested", "exec", js));
    }
    calls.push(ev_completed("resp-1"));
    let done = sse(vec![ev_completed("resp-2")]);
    let search = sse(vec![
        ev_tool_search_call(
            "discover",
            &json!({"query": "send message to user async request user input async"}),
        ),
        ev_completed("search-response"),
    ]);
    let responses = mount_sse_sequence(
        &server,
        deferred
            .then_some(search)
            .into_iter()
            .chain([sse(calls), done])
            .collect(),
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Report progress.".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let mut started = Vec::new();
    let mut completed = Vec::new();
    wait_for_event(&test.codex, |event| {
        match event {
            EventMsg::ItemStarted(event) => {
                if let TurnItem::AgentMessage(message) = &event.item {
                    started.push(message.clone());
                }
            }
            EventMsg::ItemCompleted(event) => {
                if let TurnItem::AgentMessage(message) = &event.item {
                    completed.push(message.clone());
                }
            }
            _ => {}
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = responses.requests();
    let body = requests[0].body_json();
    let nested_send_available = !direct_only && !direct_namespace;
    let direct = !nested_send_available || mode != ToolMode::CodeModeOnly;
    let eager_tool_exists = |name: &str| {
        if catalog_opt_in {
            namespace_child_tool(&body, "message_user", name).is_some()
        } else {
            body["tools"]
                .as_array()
                .expect("request tools")
                .iter()
                .any(|tool| tool["type"] == "function" && tool["name"] == name)
        }
    };
    assert_eq!(eager_tool_exists(TOOL), !deferred && direct);
    assert_eq!(eager_tool_exists("request_user_input_async"), !deferred,);
    if deferred {
        let search = body["tools"]
            .as_array()
            .expect("request tools")
            .iter()
            .find(|tool| tool["type"] == "tool_search")
            .expect("native tool search");
        let description = search["description"]
            .as_str()
            .expect("tool search description");
        if mode == ToolMode::CodeModeOnly {
            assert!(description.contains("Use `exec` to discover tools available in Code Mode"));
            assert!(!description.contains("For MCP tool discovery, always use `tool_search`"));
        } else {
            assert!(description.contains("For MCP tool discovery, always use `tool_search`"));
        }
        let discovered = requests[1].tool_search_output("discover");
        let question =
            namespace_child_tool(&discovered, "message_user", "request_user_input_async")
                .expect("async questions are searchable");
        assert_eq!(question["defer_loading"], true);
        let send = namespace_child_tool(&discovered, "message_user", TOOL);
        assert_eq!(
            send.map(|tool| &tool["defer_loading"]),
            direct.then_some(&json!(true))
        );
    } else if deferral_disabled && mode == ToolMode::CodeModeOnly {
        assert!(
            !body["tools"]
                .as_array()
                .expect("request tools")
                .iter()
                .any(|tool| tool["type"] == "tool_search")
        );
    }
    let outputs = requests.last().expect("tool call outputs");
    let expected = if direct {
        ACCEPTED
    } else {
        "message_user__send_message_to_user_async requires code mode"
    };
    assert_eq!(outputs.function_call_output("direct")["output"], expected);
    assert_eq!(outputs.function_call_output("other")["output"], "ok");
    if mode != ToolMode::Direct {
        let nested = outputs.custom_tool_call_output("nested");
        let expected = if nested_send_available {
            ACCEPTED
        } else {
            "unavailable"
        };
        assert_eq!(
            nested["output"][1]["text"],
            format!("{expected}\nfalse\nundefined"),
            "{nested}"
        );
    }
    started.sort_by(|left, right| left.id.cmp(&right.id));
    completed.sort_by(|left, right| left.id.cmp(&right.id));
    assert_eq!(
        serde_json::to_value(&started)?,
        serde_json::to_value(&completed)?,
    );
    let expected_messages = [
        direct.then_some("direct"),
        (mode != ToolMode::Direct && nested_send_available).then_some("nested"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    let mut actual_messages = completed
        .iter()
        .map(|message| match message.content.as_slice() {
            [AgentMessageContent::Text { text }] => text.as_str(),
            content => panic!("unexpected message content: {content:?}"),
        })
        .collect::<Vec<_>>();
    actual_messages.sort_unstable();
    assert_eq!(actual_messages, expected_messages);

    let history = test.codex.conversation_history_snapshot().await;
    let retained_messages = history
        .retained_context()
        .expect("retained context")
        .ordered_entries()
        .filter_map(|(_, entry)| match entry {
            RetainedContextEntry::AssistantMessage(message) => Some(message.text.as_str()),
            RetainedContextEntry::UserMessage(_) | RetainedContextEntry::VerifiedAnswer(_) => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(retained_messages, expected_messages);
    Ok(())
}

const FREEFORM_PARAMETERS: &str = r#"{
    "type": "object",
    "properties": {"message": {"type": "string", "description": "Update text."}},
    "required": ["message"],
    "additionalProperties": false
}"#;

#[test_case(Some("send_message_to_user_async"), &[], None; "catalog_opt_in")]
#[test_case(None, &[Feature::SendMessageToUserAsync], Some(("Updates only.", FREEFORM_PARAMETERS)); "feature_opt_in_with_overrides")]
#[test_case(Some("send_message_to_user_async"), &[], Some(("", "invalid JSON")); "empty_description_and_invalid_parameters")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn freeform_async_message_emits_an_item_without_ending_the_turn(
    catalog_tool: Option<&'static str>,
    enabled_features: &'static [Feature],
    overrides: Option<(&'static str, &'static str)>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    const CALL_ID: &str = "freeform-message";
    const MESSAGE: &str = "I found a blocker that changes the plan.";
    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call_with_namespace(
                    CALL_ID,
                    "message_user",
                    "send_message_to_user_async",
                    &json!({ "message": format!("  {MESSAGE}  ") }).to_string(),
                ),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_function_call_with_namespace(
                    "blank-message",
                    "message_user",
                    "send_message_to_user_async",
                    &json!({ "message": "  " }).to_string(),
                ),
                ev_completed("resp-2"),
            ]),
            sse(vec![
                ev_response_created("resp-3"),
                ev_assistant_message("final-message", "Finished."),
                ev_completed("resp-3"),
            ]),
        ],
    )
    .await;
    let test = test_codex()
        .with_model_info_override("gpt-5.2", move |model| {
            model.supports_search_tool = false;
            model.deferred_message_user_tools = true;
            model.tool_mode = Some(ToolMode::CodeModeOnly);
            model.experimental_supported_tools = vec!["request_user_input_async".to_string()];
            model
                .experimental_supported_tools
                .extend(catalog_tool.map(str::to_string));
            model
                .model_messages
                .as_mut()
                .expect("model instruction metadata")
                .tools = Some(ToolMessages {
                send_message_to_user_async: overrides.map(|(description, parameters)| {
                    ToolMessage {
                        description: Some(description.into()),
                        parameters: Some(parameters.into()),
                    }
                }),
                send_user_message_async: Some(ToolMessage {
                    description: Some("Questions only.".into()),
                    ..Default::default()
                }),
                ..Default::default()
            });
        })
        .with_config(move |config| {
            for &feature in enabled_features {
                config
                    .features
                    .enable(feature)
                    .expect("enable async messaging test feature");
            }
        })
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Keep me updated.".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;

    let started = wait_for_event_match(test.codex.as_ref(), |event| match event {
        EventMsg::ItemStarted(event) if event.item.id() == CALL_ID => Some(event.item.clone()),
        _ => None,
    })
    .await;
    let completed = wait_for_event_match(test.codex.as_ref(), |event| match event {
        EventMsg::ItemCompleted(event) if event.item.id() == CALL_ID => Some(event.item.clone()),
        _ => None,
    })
    .await;
    let expected = serde_json::to_value(TurnItem::AgentMessage(AgentMessageItem {
        file_environment: expected_file_environment(&test),
        moderation: None,
        id: CALL_ID.to_string(),
        content: vec![AgentMessageContent::Text {
            text: MESSAGE.to_string(),
        }],
        phase: Some(MessagePhase::FinalAnswer),
        memory_citation: None,
        delivery: Some(AgentMessageDelivery::Async),
        questions: None,
        content_format: None,
        rendering: None,
    }))?;
    assert_eq!(serde_json::to_value(started)?, expected);
    assert_eq!(serde_json::to_value(completed)?, expected);
    wait_for_event(test.codex.as_ref(), |event| {
        let item = match event {
            EventMsg::ItemStarted(event) => Some(&event.item),
            EventMsg::ItemCompleted(event) => Some(&event.item),
            _ => None,
        };
        assert!(!matches!(item, Some(TurnItem::AgentMessage(message)) if message.delivery == Some(AgentMessageDelivery::Async)));
        matches!(event, EventMsg::TurnComplete(_))
    }).await;

    let requests = responses.requests();
    assert_eq!(requests.len(), 3);
    let body = requests[0].body_json();
    let freeform_tool = namespace_child_tool(&body, "message_user", "send_message_to_user_async")
        .expect("freeform tool is directly available");
    if let Some((description, _)) = overrides {
        assert_eq!(freeform_tool["description"], description);
    } else {
        assert!(
            freeform_tool["description"]
                .as_str()
                .expect("description")
                .contains("report a critical blocker")
        );
    }
    let expected_parameters = if matches!(overrides, Some((_, FREEFORM_PARAMETERS))) {
        serde_json::from_str(FREEFORM_PARAMETERS)?
    } else {
        json!({
            "type": "object",
            "properties": {"message": {
                "type": "string",
                "description": "The concise question or update to send to the user."
            }},
            "required": ["message"],
            "additionalProperties": false
        })
    };
    assert_eq!(freeform_tool["parameters"], expected_parameters);
    let question_tool = namespace_child_tool(&body, "message_user", "request_user_input_async")
        .expect("question tool is still directly available");
    assert_eq!(question_tool["description"], "Questions only.");
    assert_eq!(
        requests[1].function_call_output_text(CALL_ID),
        Some(r#"{"accepted":true}"#.to_string())
    );
    assert_eq!(
        requests[2].function_call_output_text("blank-message"),
        Some("message must not be empty".to_string())
    );
    assert!(
        !requests[1]
            .input()
            .into_iter()
            .any(|item| item["type"] == "message"
                && item["role"] == "assistant"
                && item.to_string().contains(MESSAGE))
    );
    Ok(())
}

const CATALOG_ASYNC_PARAMETERS: &str = r#"{
    "type": "object",
    "properties": {
        "questions": {
            "type": "array",
            "description": "Catalog questions for the user.",
            "items": {
                "type": "object",
                "properties": {
                    "title": {"type": "string"},
                    "options": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["title"]
            }
        }
    },
    "required": ["questions"],
    "additionalProperties": false
}"#;

#[test_case(None, "send_user_message_async", None; "fallback_description")]
#[test_case(None, "request_user_input_async", None; "current_catalog_name")]
#[test_case(Some(ToolMessages::default()), "send_user_message_async", None; "missing_tool")]
#[test_case(Some(ToolMessages { send_user_message_async: Some(ToolMessage::default()), ..Default::default() }), "send_user_message_async", None; "missing_description")]
#[test_case(Some(ToolMessages { send_user_message_async: Some(ToolMessage { description: Some("Catalog async message description.".into()), ..Default::default() }), ..Default::default() }), "send_user_message_async", None; "catalog_description")]
#[test_case(Some(ToolMessages { send_user_message_async: Some(ToolMessage { description: Some("".into()), ..Default::default() }), ..Default::default() }), "send_user_message_async", None; "empty_description")]
#[test_case(Some(ToolMessages { send_user_message_async: Some(ToolMessage { parameters: Some(CATALOG_ASYNC_PARAMETERS.into()), ..Default::default() }), ..Default::default() }), "send_user_message_async", Some(CATALOG_ASYNC_PARAMETERS); "catalog_parameters")]
#[test_case(Some(ToolMessages { send_user_message_async: Some(ToolMessage { description: Some("Catalog async message description.".into()), parameters: Some(CATALOG_ASYNC_PARAMETERS.into()) }), ..Default::default() }), "request_user_input_async", Some(CATALOG_ASYNC_PARAMETERS); "catalog_description_and_parameters")]
#[test_case(Some(ToolMessages { send_user_message_async: Some(ToolMessage { parameters: Some("".into()), ..Default::default() }), ..Default::default() }), "send_user_message_async", None; "empty_parameters_fallback")]
#[test_case(Some(ToolMessages { send_user_message_async: Some(ToolMessage { description: Some("Catalog async message description.".into()), parameters: Some(r#"{"type":"object","properties":{"questions":{"type":"unsupported"}}}"#.into()) }), ..Default::default() }), "send_user_message_async", None; "invalid_parameters_preserve_description")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_user_input_async_emits_item_and_does_not_end_the_turn(
    tool_messages: Option<ToolMessages>,
    catalog_tool_name: &'static str,
    expected_parameters: Option<&'static str>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    const CALL_ID: &str = "async-message-call";
    const TITLE: &str = "Which environment should I use?";
    const MESSAGE: &str =
        "Which environment should I use?\n- Staging\n- Production\n\nWhat deadline should I use?";
    let questions = vec![
        AsyncUserInputQuestion {
            title: TITLE.to_string(),
            options: Some(vec!["Staging".to_string(), "Production".to_string()]),
        },
        AsyncUserInputQuestion {
            title: "What deadline should I use?".to_string(),
            options: None,
        },
    ];

    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call_with_namespace(
                    CALL_ID,
                    "message_user",
                    "request_user_input_async",
                    &json!({ "questions": [
                        {"title": TITLE, "options": ["Staging", "Production"]},
                        {"title": "What deadline should I use?"}
                    ] })
                    .to_string(),
                ),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("final-message", "Finished."),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let expected_description = tool_messages
        .as_ref()
        .and_then(|tools| tools.send_user_message_async.as_ref())
        .and_then(|tool| tool.description.as_deref())
        .unwrap_or(
            "Ask the user one or more questions during ongoing work. Use this tool only to request missing information, preferences, constraints, clarification, or approval. The tool returns immediately without ending the turn or waiting for a reply; any reply arrives asynchronously as a new user message. Keep questions concise, self-contained, and easy to understand, using a level of detail appropriate to the user and task. The UI always allows a free-text answer, including when suggested options are provided. A preselected option is not submitted automatically.",
        )
        .to_string();
    let test = test_codex()
        .with_model_info_override("gpt-5.2", move |model| {
            model.supports_search_tool = false;
            model.deferred_message_user_tools = true;
            model.tool_mode = Some(ToolMode::CodeModeOnly);
            model.experimental_supported_tools.retain(|tool| {
                tool != "send_user_message_async" && tool != "request_user_input_async"
            });
            model
                .experimental_supported_tools
                .push(catalog_tool_name.to_string());
            model
                .model_messages
                .as_mut()
                .expect("model instruction metadata")
                .tools = tool_messages;
        })
        .build_with_auto_env(&server)
        .await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Keep me updated.".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;

    let started = wait_for_event_match(test.codex.as_ref(), |event| {
        let EventMsg::ItemStarted(event) = event else {
            return None;
        };
        let TurnItem::AgentMessage(message) = &event.item else {
            return None;
        };
        if message.delivery != Some(AgentMessageDelivery::Async) {
            return None;
        }
        Some(message.clone())
    })
    .await;
    assert_eq!(
        serde_json::to_value(&started)?,
        serde_json::to_value(AgentMessageItem {
            file_environment: expected_file_environment(&test),
            moderation: None,
            id: CALL_ID.to_string(),
            content: vec![AgentMessageContent::Text {
                text: MESSAGE.to_string(),
            }],
            phase: Some(MessagePhase::FinalAnswer),
            memory_citation: None,
            delivery: Some(AgentMessageDelivery::Async),
            questions: Some(questions),
            content_format: None,
            rendering: None,
        })?
    );

    let completed = wait_for_event_match(test.codex.as_ref(), |event| {
        let EventMsg::ItemCompleted(event) = event else {
            return None;
        };
        let TurnItem::AgentMessage(message) = &event.item else {
            return None;
        };
        if message.delivery != Some(AgentMessageDelivery::Async) {
            return None;
        }
        Some(message.clone())
    })
    .await;
    assert_eq!(
        serde_json::to_value(completed)?,
        serde_json::to_value(started)?
    );

    wait_for_event(test.codex.as_ref(), |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = responses.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        let body = request.body_json();
        let tools = body["tools"].as_array().expect("request tools");
        let tool = namespace_child_tool(&body, "message_user", "request_user_input_async")
            .expect("the async message tool should be directly visible to the model");
        assert_eq!(tool["description"], expected_description);
        assert_eq!(tool["strict"], false);
        if let Some(expected_parameters) = expected_parameters {
            assert_eq!(
                tool["parameters"],
                serde_json::from_str::<serde_json::Value>(expected_parameters)?
            );
        } else {
            assert_eq!(tool["parameters"]["required"], json!(["questions"]));
            assert_eq!(tool["parameters"]["additionalProperties"], false);
            let schema = &tool["parameters"]["properties"]["questions"];
            assert_eq!(schema["minItems"], 1);
            assert_eq!(schema["items"]["required"], json!(["title"]));
            assert_eq!(schema["items"]["additionalProperties"], false);
            assert_eq!(schema["items"]["properties"]["options"]["minItems"], 1);
            assert_eq!(
                schema["items"]["properties"]["options"]["items"]["type"],
                "string"
            );
        }
        assert!(
            tools
                .iter()
                .all(|tool| tool["name"] != "send_user_message_async"
                    && tool["name"] != "request_user_input_async")
        );
        assert!(namespace_child_tool(&body, "message_user", "send_user_message_async").is_none());
    }
    assert_eq!(
        requests[1].function_call_output_text(CALL_ID),
        Some(r#"{"accepted":true}"#.to_string())
    );
    let has_synthetic_assistant_message = requests[1].input().into_iter().any(|item| {
        item["type"] == "message" && item["role"] == "assistant" && item.to_string().contains(TITLE)
    });
    assert!(
        !has_synthetic_assistant_message,
        "the user-visible item should not inject a synthetic assistant message into model context"
    );

    Ok(())
}

#[test_case(json!({"questions": []}), "questions must not be empty"; "no_questions")]
#[test_case(json!({"questions": [{"title": " "}]}), "question titles must not be empty"; "blank_title")]
#[test_case(json!({"questions": [{"title": "Which?", "options": []}]}), "options must contain at least one non-empty answer"; "empty_options")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_async_questions_do_not_emit_an_item(
    arguments: serde_json::Value,
    expected_error: &str,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call_with_namespace(
                    "invalid",
                    "message_user",
                    "request_user_input_async",
                    &arguments.to_string(),
                ),
                ev_completed("resp-1"),
            ]),
            sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
        ],
    )
    .await;
    let test = test_codex()
        .with_model_info_override("gpt-5.2", |model| {
            model.deferred_message_user_tools = true;
            model.tool_mode = Some(ToolMode::CodeModeOnly);
            model
                .experimental_supported_tools
                .push("request_user_input_async".to_string());
        })
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Get clarification.".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(test.codex.as_ref(), |event| {
        let item = match event {
            EventMsg::ItemStarted(event) => Some(&event.item),
            EventMsg::ItemCompleted(event) => Some(&event.item),
            _ => None,
        };
        assert!(!matches!(item, Some(TurnItem::AgentMessage(message)) if message.delivery == Some(AgentMessageDelivery::Async)));
        matches!(event, EventMsg::TurnComplete(_))
    }).await;
    assert_eq!(
        responses.requests()[1].function_call_output_text("invalid"),
        Some(expected_error.to_string())
    );
    Ok(())
}
