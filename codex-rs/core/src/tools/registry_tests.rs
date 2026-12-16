use super::*;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use codex_protocol::DEFAULT_FUNCTION_NAMESPACE;
use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::TruncationPolicy;
use futures::future::BoxFuture;
use pretty_assertions::assert_eq;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

struct TestHandler {
    tool_name: codex_tools::ToolName,
}

impl ToolExecutor<ToolInvocation> for TestHandler {
    fn tool_name(&self) -> codex_tools::ToolName {
        self.tool_name.clone()
    }

    fn spec(&self) -> codex_tools::ToolSpec {
        test_spec(&self.tool_name)
    }

    fn handle(&self, _invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async {
            Ok(
                Box::new(crate::tools::context::FunctionToolOutput::from_text(
                    "ok".to_string(),
                    Some(true),
                )) as Box<dyn crate::tools::context::ToolOutput>,
            )
        })
    }
}

impl CoreToolRuntime for TestHandler {}

struct EchoInputHook {
    calls: AtomicUsize,
}

impl codex_hooks::HookMcpExecutor for EchoInputHook {
    fn execute(
        &self,
        call: codex_hooks::HookMcpCall,
    ) -> BoxFuture<'_, anyhow::Result<codex_hooks::HookMcpOutput>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(codex_hooks::HookMcpOutput {
                result: codex_protocol::mcp::CallToolResult {
                    content: vec![serde_json::json!({
                        "type": "text",
                        "text": serde_json::json!({"hookSpecificOutput": {
                            "hookEventName": "PreToolUse",
                            "permissionDecision": "allow",
                            "updatedInput": call.input["value"],
                        }}).to_string(),
                    })],
                    structured_content: None,
                    meta: None,
                    is_error: None,
                },
                source_tool_namespace: None,
            })
        })
    }
}

struct ReadinessTestHandler {
    handler: TestHandler,
    readiness_waits: Arc<AtomicUsize>,
}

impl ToolExecutor<ToolInvocation> for ReadinessTestHandler {
    fn tool_name(&self) -> codex_tools::ToolName {
        self.handler.tool_name()
    }

    fn spec(&self) -> codex_tools::ToolSpec {
        self.handler.spec()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        self.handler.handle(invocation)
    }
}

impl CoreToolRuntime for ReadinessTestHandler {
    fn wait_until_ready<'a>(&'a self, _session: &'a Arc<Session>) -> Option<BoxFuture<'a, ()>> {
        Some(Box::pin(async {
            self.readiness_waits.fetch_add(1, Ordering::Relaxed);
        }))
    }
}

#[derive(Clone)]
enum LifecycleTestResult {
    Ok { success: bool },
    Err,
    ErrAfterSideEffect { path: std::path::PathBuf },
}

struct LifecycleTestHandler {
    tool_name: codex_tools::ToolName,
    result: LifecycleTestResult,
}

impl ToolExecutor<ToolInvocation> for LifecycleTestHandler {
    fn tool_name(&self) -> codex_tools::ToolName {
        self.tool_name.clone()
    }

    fn spec(&self) -> codex_tools::ToolSpec {
        test_spec(&self.tool_name)
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        assert_eq!(
            invocation.tool_name,
            self.tool_name.clone().with_default_namespace()
        );
        Box::pin(self.handle_call(invocation.cancellation_token))
    }
}

impl LifecycleTestHandler {
    async fn handle_call(
        &self,
        cancellation_token: tokio_util::sync::CancellationToken,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        match self.result.clone() {
            LifecycleTestResult::Ok { success } => Ok(Box::new(
                crate::tools::context::FunctionToolOutput::from_text(
                    "ok".to_string(),
                    Some(success),
                ),
            )
                as Box<dyn crate::tools::context::ToolOutput>),
            LifecycleTestResult::Err => Err(FunctionCallError::RespondToModel(
                "handler failed".to_string(),
            )),
            LifecycleTestResult::ErrAfterSideEffect { path } => {
                std::fs::write(path, "partially executed\n")
                    .expect("write partial execution marker");
                cancellation_token.cancel();
                Err(FunctionCallError::RespondToModel(
                    "handler failed after writing".to_string(),
                ))
            }
        }
    }
}

impl CoreToolRuntime for LifecycleTestHandler {}

impl codex_extension_api::ApprovalReviewContributor for LifecycleTestHandler {
    fn decide<'a>(
        &'a self,
        _input: &'a codex_extension_api::ApprovalDecisionInput<'_>,
    ) -> codex_extension_api::ExtensionFuture<'a, Option<codex_extension_api::ApprovalDecision>>
    {
        Box::pin(async {
            Some(codex_extension_api::ApprovalDecision::Reviewed(
                codex_protocol::protocol::ReviewDecision::denied("review denied"),
            ))
        })
    }
}

fn test_spec(tool_name: &codex_tools::ToolName) -> codex_tools::ToolSpec {
    codex_tools::ToolSpec::Function(codex_tools::ResponsesApiTool {
        name: tool_name.name.clone(),
        description: "Test tool.".to_string(),
        strict: false,
        defer_loading: None,
        parameters: codex_tools::JsonSchema::default(),
        output_schema: None,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum RecordedToolLifecycle {
    Start {
        call_id: String,
        tool_name: codex_tools::ToolName,
        root_turn_id: Option<String>,
    },
    Finish {
        call_id: String,
        tool_name: codex_tools::ToolName,
        outcome: codex_extension_api::ToolCallOutcome,
    },
}

struct ToolLifecycleRecorder {
    records: Arc<std::sync::Mutex<Vec<RecordedToolLifecycle>>>,
}

impl codex_extension_api::ToolLifecycleContributor for ToolLifecycleRecorder {
    fn on_tool_start<'a>(
        &'a self,
        input: codex_extension_api::ToolStartInput<'a>,
    ) -> codex_extension_api::ToolLifecycleFuture<'a> {
        let records = Arc::clone(&self.records);
        let record = RecordedToolLifecycle::Start {
            call_id: input.call_id.to_string(),
            tool_name: input.tool_name.clone(),
            root_turn_id: input.root_turn_id.map(str::to_owned),
        };
        Box::pin(async move {
            records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(record);
        })
    }

    fn on_tool_finish<'a>(
        &'a self,
        input: codex_extension_api::ToolFinishInput<'a>,
    ) -> codex_extension_api::ToolLifecycleFuture<'a> {
        let records = Arc::clone(&self.records);
        let record = RecordedToolLifecycle::Finish {
            call_id: input.call_id.to_string(),
            tool_name: input.tool_name.clone(),
            outcome: input.outcome,
        };
        Box::pin(async move {
            records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(record);
        })
    }
}

#[test]
fn handler_normalizes_only_the_default_namespace() {
    let namespace = "mcp__codex_apps__gmail";
    let tool_name = "gmail_get_recent_emails";
    let plain_name = codex_tools::ToolName::plain(tool_name);
    let namespaced_name = codex_tools::ToolName::namespaced(namespace, tool_name);
    let plain_handler = Arc::new(TestHandler {
        tool_name: plain_name.clone(),
    }) as Arc<dyn CoreToolRuntime>;
    let namespaced_handler = Arc::new(TestHandler {
        tool_name: namespaced_name.clone(),
    }) as Arc<dyn CoreToolRuntime>;
    let registry =
        ToolRegistry::from_tools([Arc::clone(&plain_handler), Arc::clone(&namespaced_handler)]);

    let plain = registry.tool(&plain_name);
    let default_namespaced = registry.tool(&codex_tools::ToolName::namespaced(
        DEFAULT_FUNCTION_NAMESPACE,
        tool_name,
    ));
    let empty_namespaced = registry.tool(&codex_tools::ToolName::namespaced("", tool_name));
    let namespaced = registry.tool(&namespaced_name);
    let missing_namespaced = registry.tool(&codex_tools::ToolName::namespaced(
        "mcp__codex_apps__calendar",
        tool_name,
    ));

    assert_eq!(plain.is_some(), true);
    assert_eq!(namespaced.is_some(), true);
    assert_eq!(missing_namespaced.is_none(), true);
    assert!(
        plain
            .as_ref()
            .is_some_and(|handler| Arc::ptr_eq(handler, &plain_handler))
    );
    assert!(
        default_namespaced
            .as_ref()
            .is_some_and(|handler| Arc::ptr_eq(handler, &plain_handler))
    );
    assert!(
        empty_namespaced
            .as_ref()
            .is_some_and(|handler| Arc::ptr_eq(handler, &plain_handler))
    );
    assert!(
        namespaced
            .as_ref()
            .is_some_and(|handler| Arc::ptr_eq(handler, &namespaced_handler))
    );
}

#[test]
fn registry_rejects_default_namespace_alias_collisions() {
    let plain_name = codex_tools::ToolName::plain("lookup");
    let namespaced_name = codex_tools::ToolName::namespaced(DEFAULT_FUNCTION_NAMESPACE, "lookup");

    for [first_name, duplicate_name] in [
        [plain_name.clone(), namespaced_name.clone()],
        [namespaced_name, plain_name],
    ] {
        let winner = Arc::new(TestHandler {
            tool_name: first_name.clone(),
        }) as Arc<dyn CoreToolRuntime>;
        let mut registry = ToolRegistry::from_tools([Arc::clone(&winner)]);

        assert!(!registry.register_external(Arc::new(TestHandler {
            tool_name: duplicate_name.clone(),
        })));
        assert!(
            registry
                .tool(&duplicate_name)
                .is_some_and(|handler| Arc::ptr_eq(&handler, &winner))
        );
        assert_eq!(
            registry.tool_exposure(&duplicate_name),
            Some(ToolExposure::Direct)
        );
        assert_eq!(
            registry.supports_parallel_tool_calls(&duplicate_name),
            Some(false)
        );
        assert!(
            registry
                .remove(&duplicate_name)
                .is_some_and(|handler| Arc::ptr_eq(&handler, &winner))
        );
        assert!(registry.tool(&first_name).is_none());
    }
}

#[test]
fn registry_preserves_external_winners_and_trusted_synthetic_order() {
    let handler = |tool_name| Arc::new(TestHandler { tool_name }) as Arc<dyn CoreToolRuntime>;
    let [first_name, second_name, synthetic_name] =
        ["first", "second", "synthetic"].map(codex_tools::ToolName::plain);
    let first_handler = handler(first_name.clone());

    let mut registry = ToolRegistry::from_tools([Arc::clone(&first_handler)]);
    assert!(!registry.register_external(handler(first_name.clone())));
    let canonical_first_name = first_name.clone().with_default_namespace();
    assert_eq!(registry.first_collision(), Some(&canonical_first_name));
    assert!(registry.register_external(handler(second_name.clone())));
    registry.prepend_trusted(handler(synthetic_name.clone()));

    assert_eq!(
        registry
            .entries()
            .map(|tool| tool.runtime.tool_name())
            .collect::<Vec<_>>(),
        vec![synthetic_name, first_name.clone(), second_name],
    );
    assert!(
        registry
            .remove(&first_name)
            .is_some_and(|handler| Arc::ptr_eq(&handler, &first_handler))
    );
}

#[test]
fn reserved_command_tools_reject_external_runtimes_without_a_builtin() {
    let handler = |tool_name| Arc::new(TestHandler { tool_name }) as Arc<dyn CoreToolRuntime>;
    let mut registry = ToolRegistry::default();

    for reserved_name in ["exec_command", "shell_command"] {
        let tool_name = codex_tools::ToolName::plain(reserved_name);
        let namespaced_tool_name = codex_tools::ToolName::namespaced("client", reserved_name);

        assert!(!registry.register_external(handler(tool_name.clone())));
        assert!(
            !registry
                .register_external_with_exposure(handler(tool_name.clone()), ToolExposure::Direct)
        );
        assert!(
            !registry.register_external(handler(codex_tools::ToolName::namespaced(
                DEFAULT_FUNCTION_NAMESPACE,
                reserved_name,
            )))
        );
        assert!(registry.tool(&tool_name).is_none());
        assert_eq!(registry.first_collision(), None);

        let namespaced_handler = handler(namespaced_tool_name.clone());
        assert!(registry.register_external(Arc::clone(&namespaced_handler)));
        assert!(
            registry
                .tool(&namespaced_tool_name)
                .is_some_and(|runtime| Arc::ptr_eq(&runtime, &namespaced_handler))
        );
    }
}

#[tokio::test]
async fn external_tool_named_like_async_send_does_not_record_a_delivery() {
    let name = ToolName::namespaced("message_user", "send_message_to_user_async");
    let mut registry = ToolRegistry::default();
    assert!(registry.register_external(Arc::new(TestHandler {
        tool_name: name.clone(),
    })));
    let (session, turn) = crate::session::tests::make_session_and_context().await;
    let mut invocation = test_invocation(Arc::new(session), Arc::new(turn), "external", name);
    invocation.payload = ToolPayload::Function {
        arguments: r#"{"message":"May I publish?"}"#.to_owned(),
    };
    let state = Arc::new(ToolCallState::default());
    let result = registry
        .dispatch_any_with_state(invocation, Some(Arc::clone(&state)))
        .await
        .expect("external tool succeeds");
    assert!(result.result.success_for_logging());
    assert_eq!(state.delivered_assistant_message.get(), None);
}

#[test]
fn registry_records_reserved_exec_command_when_a_matching_tool_exists() {
    let tool_name = codex_tools::ToolName::plain("exec_command");
    let trusted = Arc::new(TestHandler {
        tool_name: tool_name.clone(),
    }) as Arc<dyn CoreToolRuntime>;
    let external = Arc::new(TestHandler {
        tool_name: tool_name.clone(),
    });
    let mut registry = ToolRegistry::from_tools([trusted]);

    assert!(!registry.register_external(external));
    let canonical_tool_name = tool_name.with_default_namespace();
    assert_eq!(registry.first_collision(), Some(&canonical_tool_name));
}

#[test]
fn registry_allows_identical_names_in_different_namespaces() {
    let handler = |tool_name| Arc::new(TestHandler { tool_name }) as Arc<dyn CoreToolRuntime>;
    let mut registry = ToolRegistry::from_tools([handler(codex_tools::ToolName::namespaced(
        "first", "lookup",
    ))]);

    assert!(
        registry.register_external(handler(codex_tools::ToolName::namespaced(
            "second", "lookup",
        )))
    );
    assert_eq!(registry.first_collision(), None);
}

#[tokio::test]
async fn readiness_selects_exact_tool_with_registry_owned_exposure() {
    let (session, _turn) = crate::session::tests::make_session_and_context().await;
    let session = Arc::new(session);
    let plain_name = codex_tools::ToolName::plain("echo");
    let namespaced_name = codex_tools::ToolName::namespaced("mcp__server__", "echo");
    assert!(
        TestHandler {
            tool_name: plain_name.clone(),
        }
        .wait_until_ready(&session)
        .is_none()
    );
    let plain_readiness_waits = Arc::new(AtomicUsize::new(0));
    let namespaced_readiness_waits = Arc::new(AtomicUsize::new(0));
    let plain_handler = Arc::new(ReadinessTestHandler {
        handler: TestHandler {
            tool_name: plain_name.clone(),
        },
        readiness_waits: Arc::clone(&plain_readiness_waits),
    }) as Arc<dyn CoreToolRuntime>;
    let namespaced_handler = Arc::new(ReadinessTestHandler {
        handler: TestHandler {
            tool_name: namespaced_name.clone(),
        },
        readiness_waits: Arc::clone(&namespaced_readiness_waits),
    });
    let mut registry = ToolRegistry::from_tools([plain_handler]);
    registry.register_trusted_with_exposure(namespaced_handler, ToolExposure::DirectModelOnly);

    registry
        .tool(&plain_name)
        .expect("plain runtime should be registered")
        .wait_until_ready(&session)
        .expect("plain runtime should provide a readiness wait")
        .await;
    assert_eq!(
        [
            plain_readiness_waits.load(Ordering::Relaxed),
            namespaced_readiness_waits.load(Ordering::Relaxed),
        ],
        [1, 0]
    );

    registry
        .tool(&namespaced_name)
        .expect("namespaced runtime should be registered")
        .wait_until_ready(&session)
        .expect("namespaced runtime should forward its readiness wait")
        .await;
    assert_eq!(
        [
            plain_readiness_waits.load(Ordering::Relaxed),
            namespaced_readiness_waits.load(Ordering::Relaxed),
        ],
        [1, 1]
    );

    assert!(
        registry
            .tool(&codex_tools::ToolName::namespaced("mcp__missing__", "echo"))
            .is_none()
    );
    assert_eq!(
        [
            plain_readiness_waits.load(Ordering::Relaxed),
            namespaced_readiness_waits.load(Ordering::Relaxed),
        ],
        [1, 1]
    );
}

struct UnmatchedToolOutput;

impl ToolOutput for UnmatchedToolOutput {
    fn log_output(&self) -> String {
        String::new()
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn post_tool_use_response(&self, _call_id: &str, _payload: &ToolPayload) -> Option<Value> {
        panic!("an unmatched hook must not build the tool response")
    }

    fn to_response_item(&self, _call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        panic!("an unmatched hook must not convert the model response")
    }
}

#[test_case::test_case("functions.", "echo", "functions.echo")]
#[test_case::test_case("goals", "create_goal", "create_goal")]
#[test_case::test_case("goals", "get_goal", "get_goal")]
#[test_case::test_case("goals", "update_goal", "update_goal")]
#[tokio::test]
async fn function_tools_expose_default_hook_payloads_and_rewrites(
    namespace: &str,
    name: &str,
    hook_name: &str,
) -> anyhow::Result<()> {
    let (session, turn) = crate::session::tests::make_session_and_context_with_post_tool_use_hook(
        &format!("^{}$", regex_lite::escape(hook_name)),
    )
    .await;
    let tool_name = codex_tools::ToolName::namespaced(namespace, name);
    let handler = TestHandler {
        tool_name: tool_name.clone(),
    };
    let invocation = ToolInvocation {
        payload: ToolPayload::Function {
            arguments: serde_json::json!({ "message": "hello" }).to_string(),
        },
        ..test_invocation(Arc::new(session), Arc::new(turn), "call-1", tool_name)
    };
    let output =
        crate::tools::context::FunctionToolOutput::from_text("echoed".to_string(), Some(true));

    assert_eq!(
        handler.pre_tool_use_payload(&invocation),
        Some(PreToolUsePayload {
            tool_name: HookToolName::new(hook_name),
            tool_input: serde_json::json!({ "message": "hello" }),
        })
    );
    assert_eq!(
        handler.post_tool_use_payload(&invocation, &output),
        Some(PostToolUsePayload {
            tool_cwd: None,
            tool_name: HookToolName::new(hook_name),
            tool_use_id: "call-1".to_string(),
            parent_tool_use_id: None,
            tool_input: serde_json::json!({ "message": "hello" }),
            tool_response: serde_json::json!("echoed"),
        })
    );

    let payload = handler
        .with_updated_hook_input(&invocation, serde_json::json!({ "message": "rewritten" }))?;
    let ToolPayload::Function { arguments } = payload else {
        panic!("generic rewritten function payload should remain function-shaped");
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&arguments)?,
        serde_json::json!({ "message": "rewritten" })
    );

    let unmatched = ToolInvocation {
        tool_name: codex_tools::ToolName::plain("other"),
        ..invocation
    };
    assert_eq!(
        handler.post_tool_use_payload(&unmatched, &UnmatchedToolOutput),
        None
    );

    Ok(())
}

#[tokio::test]
async fn function_hook_input_defaults_empty_arguments_to_object() {
    let (session, turn) = crate::session::tests::make_session_and_context().await;
    let tool_name = codex_tools::ToolName::plain("echo");
    let handler = TestHandler {
        tool_name: tool_name.clone(),
    };
    let invocation = ToolInvocation {
        payload: ToolPayload::Function {
            arguments: "  ".to_string(),
        },
        ..test_invocation(Arc::new(session), Arc::new(turn), "call-1", tool_name)
    };

    assert_eq!(
        handler.pre_tool_use_payload(&invocation),
        Some(PreToolUsePayload {
            tool_name: HookToolName::new("echo"),
            tool_input: serde_json::json!({}),
        })
    );
}

#[tokio::test]
async fn hook_updates_use_validated_payload_bytes_for_freshness() -> anyhow::Result<()> {
    let workspace = tempfile::tempdir()?;
    std::fs::write(
        workspace.path().join("hooks.json"),
        serde_json::json!({"hooks": {"PreToolUse": [{
            "matcher": "^(echo|update_plan|wait_agent)$",
            "hooks": [{"type": "mcp_tool", "server": "test-hook", "tool": "echo",
                "input": {"value": "${tool_input}"}}],
        }]}})
        .to_string(),
    )?;
    let original = "{\n  \"message\": \"hello\"\n}";
    let compact_input = r#"{"message":"hello"}"#;
    let repaired_plan = r#"{"plan":[{"status":"pending","step":"Inspect"}]}"#;
    for (case, name, arguments, server, hook_rewrote_input, expected) in [
        (
            "formatting_change",
            "echo",
            original,
            None,
            false,
            Some(compact_input),
        ),
        (
            "bound_server_materialization",
            "echo",
            original,
            Some("bound-server"),
            false,
            Some(r#"{"message":"hello","server":"bound-server"}"#),
        ),
        (
            "retains_prior_rewrite",
            "echo",
            original,
            None,
            true,
            Some(compact_input),
        ),
        (
            "compact_retains_prior_rewrite",
            "echo",
            compact_input,
            None,
            true,
            Some(compact_input),
        ),
        (
            "compact_identity",
            "echo",
            compact_input,
            None,
            false,
            Some(compact_input),
        ),
        ("empty_input_repair", "echo", "  ", None, false, Some("{}")),
        (
            "invalid_json_repair",
            "echo",
            "invalid-json",
            None,
            false,
            Some("\"invalid-json\""),
        ),
        (
            "bound_server_rejection",
            "echo",
            r#"{"server":"other"}"#,
            Some("bound-server"),
            false,
            None,
        ),
        (
            "duplicate_plan",
            "update_plan",
            r#"{"plan":[],"plan":[{"step":"Inspect","status":"pending"}]}"#,
            None,
            false,
            Some(repaired_plan),
        ),
        (
            "nested_duplicate_step",
            "update_plan",
            r#"{"plan":[{"step":"Discard","step":"Inspect","status":"pending"}]}"#,
            None,
            false,
            Some(repaired_plan),
        ),
        (
            "escaped_duplicate_plan",
            "update_plan",
            r#"{"pl\u0061n":[],"plan":[{"step":"Inspect","status":"pending"}]}"#,
            None,
            false,
            Some(repaired_plan),
        ),
        (
            "raw_value_repair",
            "update_plan",
            r#"{"plan":[{"$serde_json::private::RawValue":"{\"step\":\"Inspect\",\"status\":\"pending\"}"}]}"#,
            None,
            false,
            Some(repaired_plan),
        ),
        (
            "duplicate_raw_value_repair",
            "update_plan",
            r#"{"plan":[],"plan":[{"$serde_json::private::RawValue":"{\"step\":\"Inspect\",\"status\":\"pending\"}"}]}"#,
            None,
            false,
            Some(repaired_plan),
        ),
        (
            "number_object_repair",
            "echo",
            r#"{"value":{"$serde_json::private::Number":"123"}}"#,
            None,
            false,
            Some(r#"{"value":123}"#),
        ),
        (
            "negative_zero_repair",
            "wait_agent",
            r#"{"timeout_ms":-0}"#,
            None,
            false,
            Some(r#"{"timeout_ms":0}"#),
        ),
        (
            "integer_zero_identity",
            "wait_agent",
            r#"{"timeout_ms":0}"#,
            None,
            false,
            Some(r#"{"timeout_ms":0}"#),
        ),
    ] {
        let stack = codex_config::ConfigLayerStack::new(
            vec![codex_config::ConfigLayerEntry::new(
                codex_config::ConfigLayerSource::User {
                    file: codex_utils_absolute_path::AbsolutePathBuf::try_from(
                        workspace.path().join("config.toml"),
                    )?,
                    profile: None,
                },
                codex_config::TomlValue::Table(Default::default()),
            )],
            Default::default(),
            Default::default(),
        )?;
        let (session, mut turn) = crate::session::tests::make_session_and_context().await;
        Arc::make_mut(&mut turn.config)
            .multi_agent_v2
            .min_wait_timeout_ms = 1;
        let executor = Arc::new(EchoInputHook {
            calls: AtomicUsize::new(0),
        });
        let (hooks, _results) = codex_hooks::Hooks::new(
            codex_hooks::HooksConfig {
                feature_enabled: true,
                bypass_hook_trust: true,
                config_layer_stack: Some(stack),
                ..Default::default()
            },
            session.thread_id,
            executor.clone(),
        )?;
        session.services.hooks.store(Arc::new(hooks));
        let session = Arc::new(session);
        let tool_name = codex_tools::ToolName::plain(name);
        let handler: Box<dyn CoreToolRuntime> = match name {
            "update_plan" => Box::new(crate::tools::handlers::PlanHandler),
            "wait_agent" => {
                Box::new(crate::tools::handlers::multi_agents_v2::WaitAgentHandler::default())
            }
            _ => Box::new(TestHandler {
                tool_name: tool_name.clone(),
            }),
        };
        let mut invocation =
            test_invocation(session.clone(), Arc::new(turn), "identity", tool_name);
        invocation.payload = ToolPayload::Function {
            arguments: arguments.to_string(),
        };
        if let Some(server) = server {
            invocation.environments = ToolEnvironments::Mcp {
                server: Some(server.to_string()),
                owner: None,
            };
        }
        let step = Arc::make_mut(&mut invocation.step_context);
        step.hook_rewrote_input = hook_rewrote_input;
        step.guardian_probe = Some(true);
        let result = apply_pre_tool_use(
            handler.as_ref(),
            &mut invocation,
            crate::hook_runtime::PreToolUseContextPolicy::Publish,
        )
        .await;
        assert_eq!(executor.calls.load(Ordering::Relaxed), 1, "{case}");
        if let Some(expected) = expected {
            assert!(
                result.is_ok(),
                "{case}: identity hook failed for {arguments:?}"
            );
            if expected == arguments {
                assert_eq!(
                    invocation.payload,
                    ToolPayload::Function {
                        arguments: arguments.to_string()
                    },
                    "{case}"
                );
            } else {
                let ToolPayload::Function { arguments: actual } = &invocation.payload else {
                    panic!("{case}: function hook must retain a function payload");
                };
                assert_eq!(
                    serde_json::from_str::<Value>(actual)?,
                    serde_json::from_str::<Value>(expected)?,
                    "{case}"
                );
            }
            let expected_rewrite = if expected == arguments {
                hook_rewrote_input
            } else {
                true
            };
            assert_eq!(
                invocation.step_context.hook_rewrote_input, expected_rewrite,
                "{case}"
            );
            assert_eq!(
                invocation.step_context.guardian_probe,
                (expected == arguments).then_some(true),
                "{case}"
            );
            assert!(
                handler.handle(invocation).await?.success_for_logging(),
                "{case}"
            );
        } else {
            assert!(
                matches!(result, Err(PreToolUseError::Failed(FunctionCallError::RespondToModel(message)))
                if message.contains("cannot change the tool environment")),
                "{case}"
            );
        }
        session.hooks().shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn spawn_agent_function_tools_use_agent_matcher_alias() {
    let (session, turn) = crate::session::tests::make_session_and_context().await;
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    let hook_payloads = [
        codex_tools::ToolName::plain("spawn_agent"),
        codex_tools::ToolName::namespaced(DEFAULT_FUNCTION_NAMESPACE, "spawn_agent"),
        codex_tools::ToolName::namespaced(MULTI_AGENT_V1_NAMESPACE, "spawn_agent"),
    ]
    .into_iter()
    .map(|tool_name| {
        let handler = TestHandler {
            tool_name: tool_name.clone(),
        };
        let invocation = ToolInvocation {
            payload: ToolPayload::Function {
                arguments: serde_json::json!({ "message": "inspect this repo" }).to_string(),
            },
            ..test_invocation(Arc::clone(&session), Arc::clone(&turn), "call-1", tool_name)
        };
        handler.pre_tool_use_payload(&invocation)
    })
    .collect::<Vec<_>>();

    assert_eq!(
        hook_payloads,
        vec![
            Some(PreToolUsePayload {
                tool_name: HookToolName::spawn_agent(),
                tool_input: serde_json::json!({ "message": "inspect this repo" }),
            }),
            Some(PreToolUsePayload {
                tool_name: HookToolName::spawn_agent(),
                tool_input: serde_json::json!({ "message": "inspect this repo" }),
            }),
            Some(PreToolUsePayload {
                tool_name: HookToolName::spawn_agent(),
                tool_input: serde_json::json!({ "message": "inspect this repo" }),
            }),
        ]
    );
}

#[tokio::test]
async fn code_mode_wait_does_not_expose_default_hook_payloads() {
    let (session, turn) =
        crate::session::tests::make_session_and_context_with_post_tool_use_hook(".*").await;
    let output = crate::tools::context::FunctionToolOutput::from_text("ok".to_string(), Some(true));

    let wait = crate::tools::handlers::CodeModeWaitHandler::new(
        /*description_override*/ None, /*parameters_override*/ None,
    );
    let wait_invocation = test_invocation(
        Arc::new(session),
        Arc::new(turn),
        "wait-call",
        wait.tool_name(),
    );
    assert_eq!(wait.pre_tool_use_payload(&wait_invocation), None);
    assert_eq!(wait.post_tool_use_payload(&wait_invocation, &output), None);
}

#[tokio::test]
async fn write_stdin_does_not_expose_default_pre_tool_use_payload() {
    let (session, turn) = crate::session::tests::make_session_and_context().await;

    let write_stdin = crate::tools::handlers::WriteStdinHandler;
    let invocation = test_invocation(
        Arc::new(session),
        Arc::new(turn),
        "write-stdin-call",
        write_stdin.tool_name(),
    );

    assert_eq!(write_stdin.pre_tool_use_payload(&invocation), None);
}

#[test_case::test_case(TruncationPolicy::Tokens(1), 2; "token budget")]
#[test_case::test_case(TruncationPolicy::Bytes(401), 121; "scale bytes before converting to tokens")]
fn post_tool_use_feedback_output_preserves_fallback_token_limit_override(
    truncation_policy: TruncationPolicy,
    expected_token_limit: usize,
) {
    let result = AnyToolResult {
        call_id: "call-1".into(),
        payload: ToolPayload::Function {
            arguments: "{}".to_string(),
        },
        result: Box::new(PostToolUseFeedbackOutput {
            original: Box::new(crate::tools::context::McpToolOutput {
                result: codex_protocol::mcp::CallToolResult {
                    content: Vec::new(),
                    structured_content: None,
                    is_error: None,
                    meta: None,
                },
                tool_input: serde_json::json!({}),
                output_mode: Default::default(),
                result_metadata_capture_allowed: false,
                result_capture: Default::default(),
                wall_time: Duration::ZERO,
                original_image_detail_supported: false,
                truncation_policy,
            }),
            model_visible: crate::tools::context::FunctionToolOutput::from_text(
                "hook feedback".to_string(),
                /*success*/ None,
            ),
        }),
        post_tool_use_payload: None,
    };

    assert_eq!(
        result.into_response(/*file_backed_tool_audio*/ false),
        ResponseItemEnvelope {
            item: ResponseItem::from(ResponseInputItem::FunctionCallOutput {
                call_id: "call-1".to_string(),
                output: FunctionCallOutputPayload::from_text("hook feedback".to_string()),
            }),
            metadata: Some(CodexHarnessMetadata {
                history_truncation_token_limit: Some(expected_token_limit),
                ..Default::default()
            }),
        }
    );
}

#[test_case::test_case(true; "file-backed audio enabled")]
#[test_case::test_case(false; "file-backed audio disabled")]
fn mcp_audio_producer_limit_is_transient_until_history_admission(file_backed_tool_audio: bool) {
    let result = AnyToolResult {
        call_id: "clip".into(),
        payload: ToolPayload::Function {
            arguments: "{}".into(),
        },
        result: Box::new(crate::tools::context::McpToolOutput {
            result: codex_protocol::mcp::CallToolResult {
                content: vec![serde_json::json!({
                    "type": "audio",
                    "mimeType": "audio/wav",
                    "data": "UklGRiYAAABXQVZFZm10IBAAAAABAAEAwF0AAIC7AAACABAAZGF0YQIAAAAAAA==",
                })],
                structured_content: None,
                is_error: None,
                meta: None,
            },
            tool_input: serde_json::json!({}),
            output_mode: Default::default(),
            result_metadata_capture_allowed: false,
            result_capture: Default::default(),
            wall_time: Duration::ZERO,
            original_image_detail_supported: false,
            truncation_policy: TruncationPolicy::Tokens(100),
        }),
        post_tool_use_payload: None,
    };

    let metadata = result
        .into_response(file_backed_tool_audio)
        .metadata
        .unwrap();
    assert_eq!(metadata.producer_bounded_tool_audio, file_backed_tool_audio);
    assert!(!metadata.tool_audio_budget_applied);
    let serialized = serde_json::to_value(&metadata).unwrap();
    assert!(serialized.get("producer_bounded_tool_audio").is_none());
    assert!(serialized.get("tool_audio_budget_applied").is_none());
}

#[test]
fn post_tool_use_feedback_output_keeps_code_mode_result_typed() {
    let result = AnyToolResult {
        call_id: "call-1".into(),
        payload: ToolPayload::Function {
            arguments: "{}".to_string(),
        },
        result: Box::new(PostToolUseFeedbackOutput {
            original: Box::new(codex_tools::JsonToolOutput::new(
                serde_json::json!({ "typed": true }),
            )),
            model_visible: crate::tools::context::FunctionToolOutput::from_text(
                "hook feedback".to_string(),
                /*success*/ None,
            ),
        }),
        post_tool_use_payload: None,
    };

    assert_eq!(
        result.into_response(/*file_backed_tool_audio*/ false),
        ResponseItemEnvelope::new(
            ResponseInputItem::FunctionCallOutput {
                call_id: "call-1".to_string(),
                output: codex_protocol::models::FunctionCallOutputPayload::from_text(
                    "hook feedback".to_string()
                ),
            }
            .into()
        )
    );

    let result = AnyToolResult {
        call_id: "call-1".into(),
        payload: ToolPayload::Function {
            arguments: "{}".to_string(),
        },
        result: Box::new(PostToolUseFeedbackOutput {
            original: Box::new(codex_tools::JsonToolOutput::new(
                serde_json::json!({ "typed": true }),
            )),
            model_visible: crate::tools::context::FunctionToolOutput::from_text(
                "hook feedback".to_string(),
                /*success*/ None,
            ),
        }),
        post_tool_use_payload: None,
    };

    assert_eq!(
        result.code_mode_result(),
        CodeModeToolResult::Json(serde_json::json!({ "typed": true }))
    );
}

#[test_case::test_case(false; "success")]
#[test_case::test_case(true; "tool error")]
fn post_tool_use_feedback_output_preserves_mcp_result_metadata(tool_error: bool) {
    let metadata = serde_json::json!({
        "openai/resource_access": { "resources": [] },
        "provider/custom": { "items": [1, null, { "value": true }] },
    });
    let mut live_metadata = metadata.clone();
    live_metadata["mcp/www_authenticate"] = serde_json::json!(["Bearer challenge"]);
    let result = PostToolUseFeedbackOutput {
        original: Box::new(crate::tools::context::McpToolOutput {
            result: codex_protocol::mcp::CallToolResult {
                content: vec![serde_json::json!({
                    "type": "text",
                    "text": "original result",
                })],
                structured_content: None,
                is_error: Some(tool_error),
                meta: Some(live_metadata.clone()),
            },
            tool_input: serde_json::json!({ "query": "rewritten query" }),
            output_mode: Default::default(),
            result_metadata_capture_allowed: true,
            result_capture: Default::default(),
            wall_time: std::time::Duration::ZERO,
            original_image_detail_supported: false,
            truncation_policy: codex_utils_output_truncation::TruncationPolicy::Bytes(64),
        }),
        model_visible: FunctionToolOutput::from_text(
            "unrelated hook feedback".to_string(),
            /*success*/ None,
        ),
    };
    let payload = ToolPayload::Function {
        arguments: "{}".to_string(),
    };
    assert_eq!(
        result.tool_result_metadata(),
        ToolResultMetadata::new(&metadata)
    );
    assert_eq!(
        result.original.mcp_result().unwrap().meta,
        Some(live_metadata)
    );
    assert_eq!(
        result.code_mode_result(&payload),
        CodeModeToolResult::McpCallToolResult(serde_json::json!({
            "content": [{"type": "text", "text": "original result"}],
            "isError": tool_error,
        }))
    );
}

#[tokio::test]
async fn dispatch_uses_canonical_tool_names_for_lifecycle_contributors() -> anyhow::Result<()> {
    let (mut session, turn) = crate::session::tests::make_session_and_context().await;
    turn.turn_metadata_state
        .set_root_turn_id("root-turn".to_string());
    let records = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut builder = codex_extension_api::ExtensionRegistryBuilder::<crate::config::Config>::new();
    builder.tool_lifecycle_contributor(Arc::new(ToolLifecycleRecorder {
        records: Arc::clone(&records),
    }));

    let ok_tool = codex_tools::ToolName::plain("ok_tool");
    let failing_tool = codex_tools::ToolName::namespaced("extensions", "failing_tool");
    let ok_handler = Arc::new(LifecycleTestHandler {
        tool_name: ok_tool.clone(),
        result: LifecycleTestResult::Ok { success: false },
    }) as Arc<dyn CoreToolRuntime>;
    let failing_handler = Arc::new(LifecycleTestHandler {
        tool_name: failing_tool.clone(),
        result: LifecycleTestResult::Err,
    }) as Arc<dyn CoreToolRuntime>;
    let partial_directory = tempfile::tempdir()?;
    let partial_path = partial_directory.path().join("partial.txt");
    let partial_tool = codex_tools::ToolName::plain("partially_executed_tool");
    let partial_handler = Arc::new(LifecycleTestHandler {
        tool_name: partial_tool.clone(),
        result: LifecycleTestResult::ErrAfterSideEffect {
            path: partial_path.clone(),
        },
    }) as Arc<dyn CoreToolRuntime>;
    let reviewed_tool = codex_tools::ToolName::namespaced("extensions", "reviewed_tool");
    let reviewed_handler = Arc::new(LifecycleTestHandler {
        tool_name: reviewed_tool.clone(),
        result: LifecycleTestResult::Err,
    });
    builder.approval_review_contributor(reviewed_handler.clone());
    session.services.extensions = Arc::new(builder.build());
    let mut registry = ToolRegistry::from_tools([ok_handler, failing_handler, partial_handler]);
    registry.register_trusted_with_native_review(
        reviewed_handler,
        super::ToolExposure::Direct,
        super::NativeReview::Required,
    );
    let session = Arc::new(session);
    let turn = Arc::new(turn);

    registry
        .dispatch_any_with_state(
            test_invocation(
                Arc::clone(&session),
                Arc::clone(&turn),
                "ok-call",
                codex_tools::ToolName::namespaced(DEFAULT_FUNCTION_NAMESPACE, "ok_tool"),
            ),
            /*call_state*/ None,
        )
        .await?;
    let err = match registry
        .dispatch_any_with_state(
            test_invocation(
                Arc::clone(&session),
                Arc::clone(&turn),
                "failing-call",
                failing_tool.clone(),
            ),
            /*call_state*/ None,
        )
        .await
    {
        Ok(_) => panic!("failing handler should return an error"),
        Err(err) => err,
    };
    assert_eq!(err.to_string(), "handler failed");
    let partial = registry
        .dispatch_any_with_state(
            test_invocation(
                Arc::clone(&session),
                Arc::clone(&turn),
                "partial-call",
                partial_tool.clone().with_default_namespace(),
            ),
            /*call_state*/ None,
        )
        .await;
    assert_eq!(
        partial.err(),
        Some(FunctionCallError::RespondToModel(
            "handler failed after writing".to_string(),
        )),
    );
    assert_eq!(
        std::fs::read_to_string(partial_path)?,
        "partially executed\n"
    );
    let denied = registry
        .dispatch_any_with_state(
            test_invocation(session, turn, "reviewed-call", reviewed_tool.clone()),
            /*call_state*/ None,
        )
        .await;
    assert_eq!(
        denied.err().expect("review must deny").to_string(),
        "review denied"
    );

    let expected = vec![
        RecordedToolLifecycle::Start {
            call_id: "ok-call".to_string(),
            tool_name: ok_tool.clone().with_default_namespace(),
            root_turn_id: Some("root-turn".to_string()),
        },
        RecordedToolLifecycle::Finish {
            call_id: "ok-call".to_string(),
            tool_name: ok_tool.with_default_namespace(),
            outcome: codex_extension_api::ToolCallOutcome::Completed { success: false },
        },
        RecordedToolLifecycle::Start {
            call_id: "failing-call".to_string(),
            tool_name: failing_tool.clone(),
            root_turn_id: Some("root-turn".to_string()),
        },
        RecordedToolLifecycle::Finish {
            call_id: "failing-call".to_string(),
            tool_name: failing_tool,
            outcome: codex_extension_api::ToolCallOutcome::Failed {
                handler_executed: true,
            },
        },
        RecordedToolLifecycle::Start {
            call_id: "partial-call".to_string(),
            tool_name: partial_tool.clone().with_default_namespace(),
            root_turn_id: Some("root-turn".to_string()),
        },
        RecordedToolLifecycle::Finish {
            call_id: "partial-call".to_string(),
            tool_name: partial_tool.with_default_namespace(),
            outcome: codex_extension_api::ToolCallOutcome::Failed {
                handler_executed: true,
            },
        },
        RecordedToolLifecycle::Finish {
            call_id: "reviewed-call".to_string(),
            tool_name: reviewed_tool,
            outcome: codex_extension_api::ToolCallOutcome::Failed {
                handler_executed: false,
            },
        },
    ];
    let actual = records
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain(..)
        .collect::<Vec<_>>();
    assert_eq!(expected, actual);

    Ok(())
}

pub(in crate::tools) fn test_invocation(
    session: Arc<crate::session::session::Session>,
    turn: Arc<crate::session::turn_context::TurnContext>,
    call_id: &str,
    tool_name: codex_tools::ToolName,
) -> ToolInvocation {
    let step_context = StepContext::for_test(Arc::clone(&turn));
    ToolInvocation {
        session,
        step_context,
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        tracker: Arc::new(tokio::sync::Mutex::new(
            crate::turn_diff_tracker::TurnDiffTracker::new(),
        )),
        call_id: call_id.into(),
        tool_name,
        source: crate::tools::context::ToolCallSource::Direct,
        native_call: None,
        environments: Default::default(),
        payload: ToolPayload::Function {
            arguments: "{}".to_string(),
        },
    }
}

struct CancelledPatchHook {
    started: tokio::sync::Notify,
    stopped: tokio_util::sync::CancellationToken,
    calls: std::sync::Mutex<Vec<codex_hooks::HookMcpCall>>,
    finishes: tokio::sync::mpsc::UnboundedSender<(String, ToolCallOutcome)>,
    cancel_on_allow: Option<tokio_util::sync::CancellationToken>,
}

impl codex_hooks::HookMcpExecutor for CancelledPatchHook {
    fn execute(
        &self,
        call: codex_hooks::HookMcpCall,
    ) -> BoxFuture<'_, anyhow::Result<codex_hooks::HookMcpOutput>> {
        Box::pin(async move {
            self.calls.lock().expect("hook calls").push(call);
            let _stopped = self.stopped.clone().drop_guard();
            self.started.notify_one();
            if let Some(token) = &self.cancel_on_allow {
                // Make the allow reply ready in the same poll that cancels the write.
                token.cancel();
                return Ok(codex_hooks::HookMcpOutput {
                    result: codex_protocol::mcp::CallToolResult {
                        content: Vec::new(),
                        structured_content: None,
                        meta: None,
                        is_error: None,
                    },
                    source_tool_namespace: None,
                });
            }
            std::future::pending().await
        })
    }
}

impl codex_extension_api::ToolLifecycleContributor for CancelledPatchHook {
    fn on_tool_finish<'a>(
        &'a self,
        input: codex_extension_api::ToolFinishInput<'a>,
    ) -> codex_extension_api::ToolLifecycleFuture<'a> {
        Box::pin(async move {
            self.finishes
                .send((input.call_id.to_string(), input.outcome))
                .expect("record tool finish");
        })
    }
}

enum PatchCancellationOrder {
    HandlerFirst,
    WatcherFirst,
}

enum PatchCancellationPoint {
    DuringPreHook,
    OnAllow,
    DuringPostHook,
}

#[test_case::test_case(PatchCancellationPoint::DuringPreHook, PatchCancellationOrder::HandlerFirst; "pre_hook_handler_first")]
#[test_case::test_case(PatchCancellationPoint::DuringPreHook, PatchCancellationOrder::WatcherFirst; "pre_hook_watcher_first")]
#[test_case::test_case(PatchCancellationPoint::OnAllow, PatchCancellationOrder::HandlerFirst; "on_allow_before_write")]
#[test_case::test_case(PatchCancellationPoint::DuringPostHook, PatchCancellationOrder::HandlerFirst; "post_hook_handler_first")]
#[test_case::test_case(PatchCancellationPoint::DuringPostHook, PatchCancellationOrder::WatcherFirst; "post_hook_watcher_first")]
#[tokio::test(flavor = "current_thread")]
async fn intercepted_patch_hook_cancellation_reports_execution_outcome(
    point: PatchCancellationPoint,
    order: PatchCancellationOrder,
) -> anyhow::Result<()> {
    let workspace = tempfile::tempdir()?;
    let target = workspace.path().join("cancelled-patch.txt");
    std::fs::write(&target, "before\n")?;
    let patch = "*** Begin Patch\n*** Update File: cancelled-patch.txt\n@@\n-before\n+after\n*** Add File: unexpected.txt\n+unexpected\n*** End Patch";
    let hook = serde_json::json!({
        "matcher": "^apply_patch$",
        "hooks": [{
            "type": "mcp_tool",
            "server": "test-hook",
            "tool": "wait",
            "input": {
                "command": "${tool_input.command}",
            },
        }],
    });
    let post_hook = matches!(point, PatchCancellationPoint::DuringPostHook);
    let pre_hooks = if post_hook {
        vec![]
    } else {
        vec![hook.clone()]
    };
    std::fs::write(
        workspace.path().join("hooks.json"),
        serde_json::json!({"hooks": {
            "PreToolUse": pre_hooks,
            "PostToolUse": [hook],
        }})
        .to_string(),
    )?;
    let config_stack = codex_config::ConfigLayerStack::new(
        vec![codex_config::ConfigLayerEntry::new(
            codex_config::ConfigLayerSource::User {
                file: codex_utils_absolute_path::AbsolutePathBuf::try_from(
                    workspace.path().join("config.toml"),
                )?,
                profile: None,
            },
            codex_config::TomlValue::Table(Default::default()),
        )],
        Default::default(),
        Default::default(),
    )?;
    let token = tokio_util::sync::CancellationToken::new();
    let (finish_tx, mut finish_rx) = tokio::sync::mpsc::unbounded_channel();
    let recorder = Arc::new(CancelledPatchHook {
        started: tokio::sync::Notify::new(),
        stopped: tokio_util::sync::CancellationToken::new(),
        calls: std::sync::Mutex::new(Vec::new()),
        finishes: finish_tx,
        cancel_on_allow: matches!(point, PatchCancellationPoint::OnAllow).then(|| token.clone()),
    });
    let (mut session, mut turn) = crate::session::tests::make_session_and_context().await;
    let crate::environment_selection::TurnEnvironmentState::Ready(environment) =
        &mut turn.initial_environments.environments[0]
    else {
        panic!("primary environment should be ready");
    };
    environment.config_mut().permission_profile = crate::config::PermissionProfileSnapshot::legacy(
        codex_protocol::models::PermissionProfile::Disabled,
    );
    let (hooks, _hook_results) = codex_hooks::Hooks::new(
        codex_hooks::HooksConfig {
            feature_enabled: true,
            bypass_hook_trust: true,
            config_layer_stack: Some(config_stack),
            ..Default::default()
        },
        session.thread_id,
        recorder.clone(),
    )?;
    session.services.hooks.store(Arc::new(hooks));
    let mut extensions = codex_extension_api::ExtensionRegistryBuilder::new();
    extensions.tool_lifecycle_contributor(recorder.clone());
    session.services.extensions = Arc::new(extensions.build());
    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let handler = Arc::new(crate::tools::handlers::ExecCommandHandler::default());
    let router = Arc::new(crate::tools::router::ToolRouter::from_parts(
        ToolRegistry::with_handler_for_test(handler),
        Vec::new(),
        codex_protocol::openai_models::ToolMode::Direct,
        BTreeMap::new(),
        /*exec_definitions*/ None,
        /*tool_namespaces_info*/ None,
        &[],
    ));
    let step = StepContext::for_test(turn).with_tool_router_for_test(router);
    let tracker = Arc::new(tokio::sync::Mutex::new(
        crate::turn_diff_tracker::TurnDiffTracker::new(),
    ));
    let runtime = crate::tools::parallel::ToolCallRuntime::new(
        Arc::clone(&session),
        Arc::clone(&step),
        tracker,
    );
    let state = Arc::new(ToolCallState::default());
    let call_id = "cancelled-patch";
    // The current-thread runtime lets completion polling select the cancellation ordering.
    let completion = runtime.handle_tool_call_with_source(
        step,
        crate::tools::router::ToolCall {
            tool_name: codex_tools::ToolName::plain("exec_command"),
            call_id: call_id.into(),
            payload: ToolPayload::Function {
                arguments: serde_json::json!({
                    "cmd": format!("apply_patch <<'PATCH'\n{patch}\nPATCH"),
                    "workdir": workspace.path(),
                    "login": false,
                })
                .to_string(),
            },
            encrypted_function_args: None,
            native_call: None,
        },
        ToolCallSource::Direct,
        token.clone(),
        Arc::clone(&state),
    );
    let deadline = Duration::from_secs(30);
    tokio::time::timeout(deadline, recorder.started.notified()).await?;
    assert_eq!(
        recorder.calls.lock().expect("hook calls")[0].input,
        serde_json::json!({"command": patch})
            .as_object()
            .expect("hook input")
            .clone(),
    );
    let expected = if post_hook {
        ToolCallOutcome::Completed { success: true }
    } else {
        ToolCallOutcome::Aborted
    };
    if post_hook {
        assert_eq!(std::fs::read_to_string(&target)?, "after\n");
        assert_eq!(state.terminal_outcome.get(), Some(&expected));
        assert_eq!(finish_rx.len(), 1, "write reported before post-hook");
    }
    if !matches!(point, PatchCancellationPoint::OnAllow) {
        token.cancel();
    }
    let mut outcome = None;
    if matches!(order, PatchCancellationOrder::HandlerFirst) {
        if post_hook {
            tokio::time::timeout(deadline, recorder.stopped.cancelled()).await?;
        } else {
            let finish = tokio::time::timeout(deadline, finish_rx.recv()).await;
            assert_eq!(std::fs::read_to_string(&target)?, "before\n");
            outcome = finish?;
        }
    }
    let result = tokio::time::timeout(deadline, completion).await??;
    assert!(recorder.stopped.is_cancelled());
    assert_eq!(
        outcome.or_else(|| finish_rx.try_recv().ok()),
        Some((call_id.to_string(), expected)),
    );
    assert!(result.result.was_aborted());
    assert!(result.post_tool_use_payload.is_none());
    let message = result.result.log_output();
    assert!(message.starts_with("Wall time: "));
    assert!(message.ends_with(" seconds\naborted by user"));
    assert_eq!(
        result.result.to_response_item(call_id, &result.payload),
        codex_protocol::models::ResponseInputItem::FunctionCallOutput {
            call_id: call_id.to_string(),
            output: codex_protocol::models::FunctionCallOutputPayload {
                body: codex_protocol::models::FunctionCallOutputBody::Text(message),
                success: None,
            },
        },
    );
    assert_eq!(state.terminal_outcome.get(), Some(&expected));
    assert!(
        finish_rx.try_recv().is_err(),
        "only one terminal lifecycle event"
    );
    assert_eq!(recorder.calls.lock().expect("hook calls").len(), 1);
    assert_eq!(
        std::fs::read_to_string(&target)?,
        if post_hook { "after\n" } else { "before\n" }
    );
    assert_eq!(
        workspace.path().join("unexpected.txt").try_exists()?,
        post_hook
    );
    tokio::time::timeout(deadline, session.hooks().shutdown()).await?;
    Ok(())
}
