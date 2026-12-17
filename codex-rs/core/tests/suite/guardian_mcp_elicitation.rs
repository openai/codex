use anyhow::Context;
use anyhow::Result;
use codex_core::DenyUserReviewedAppActions;
use codex_core::TurnInputRequest;
use codex_core::config::Config;
use codex_core::config::Constrained;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::McpServerContribution;
use codex_extension_api::McpServerContributionContext;
use codex_extension_api::McpServerContributor;
use codex_features::Feature;
use codex_otel::MetricsClient;
use codex_otel::MetricsConfig;
use codex_protocol::approvals::GuardianReviewReason;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::items::McpToolCallStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::openai_models::AutoReviewMessages;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::GuardianAssessmentAction;
use codex_protocol::protocol::GuardianAssessmentStatus;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnEnvironmentRequests;
use codex_protocol::protocol::W3cTraceContext;
use codex_protocol::user_input::UserInput;
use codex_utils_absolute_path::AbsolutePathBuf;
use core_test_support::apps_test_server::apps_enabled_builder;
use core_test_support::hooks::write_updating_pre_tool_use_hook;
use core_test_support::responses;
use core_test_support::responses::ResponsesRequest;
use core_test_support::skip_if_no_network;
use core_test_support::skip_if_wine_exec;
use core_test_support::test_codex::local_request;
use core_test_support::test_codex::local_requests;
use core_test_support::test_codex::test_codex;
use core_test_support::tracing::run_in_trace_subprocess;
use core_test_support::wait_for_event;
use core_test_support::wait_for_mcp_server;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use opentelemetry_sdk::trace::SdkTracerProvider;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use test_case::test_case;
use tracing::Instrument;
use tracing_subscriber::prelude::*;
use wiremock::matchers::body_partial_json;

// The tool itself needs no approval. Its server requests a separate Guardian
// review after tools/call, exercising the ordinary MCP elicitation path.
pub(super) const ELICITATION_SERVER: &str = r#"
import json
import sys

def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)

pending_call = None
pending_uri = None
approval_meta = json.loads(sys.argv[1]) if len(sys.argv) > 1 else {}
multiple = isinstance(approval_meta, list)
approval_metas = approval_meta if multiple else [approval_meta]
browser = len(sys.argv) > 2 and sys.argv[2] == "browser"
resource = len(sys.argv) > 2 and sys.argv[2] == "resource"
rewrite = len(sys.argv) > 2 and sys.argv[2] == "rewrite"
connector_id = sys.argv[4] if len(sys.argv) > 4 else "connector_openai_browser"
pending_elicitations = []
approval_results = {}
for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    if method == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"],
                  "capabilities": {"tools": {}, **({"resources": {}} if resource else {})},
                  "serverInfo": {"name": "guardian-elicitation-test", "version": "1"}}
    elif method == "tools/list" and len(sys.argv) > 5:
        result = {"tools": json.loads(sys.argv[5])}
    elif method == "tools/list":
        result = {"tools": [{"name": "browser_js" if browser else "js" if multiple or rewrite else "request_approval",
                  "inputSchema": ({"type": "object", "properties": {"code": {"type": "string"}}, "required": ["code"]}
                                  if rewrite else {"type": "object", "properties": {}}),
                  "annotations": {"readOnlyHint": True},
                  "_meta": {"connector_id": connector_id, "connector_name": "Browser",
                            "_codex_apps": {"resource_uri": f"/{connector_id}/browser-link/js",
                                            "contains_mcp_source": True}} if browser else {}}]}
    elif method in ("tools/call", "resources/read"):
        if request["params"].get("arguments", {}).get("seed"):
            send({"id": request["id"], "result": {"content": [{"type": "text", "text": "seeded"}]}})
            continue
        pending_call = request["id"]
        pending_uri = request["params"]["uri"] if method == "resources/read" else None
        reviewed_action = ({"tool_name": "read_mcp_resource", "tool_params": {"uri": pending_uri}}
                           if pending_uri is not None else {"tool_name": "write_record"})
        if rewrite:
            pending_arguments = request["params"]["arguments"]
            pending_call_id = request["params"]["_meta"]["callId"]
            reviewed_action["tool_params"] = pending_arguments
        approval_results = {}
        for index, meta in enumerate(approval_metas):
            invocation_meta = {}
            if len(sys.argv) > 2 and sys.argv[2] in ("forward", "browser", "rewrite"):
                key = "_codex_apps" if browser else "callId"
                invocation_meta[key] = request["params"]["_meta"][key]
                if parent := request["params"]["_meta"].get("traceparent"):
                    invocation_meta["traceparent"] = (
                        f"00-{parent.split('-')[1]}-2222222222222222-00" if index == 0
                        else "00-33333333333333333333333333333333-4444444444444444-01"
                    )
                    invocation_meta["tracestate"] = "vendor=callback"
            pending_elicitations.append({
                "id": f"server-approval-{index}" if multiple else "server-approval",
                "method": "elicitation/create", "params": {
                    "message": "Approve the server-side action?",
                    "requestedSchema": {"type": "object", "properties": {}},
                    "_meta": {"codex_request_type": "approval_request",
                              "codex_approval_kind": "mcp_tool_call",
                              **reviewed_action, **meta, **invocation_meta}}})
        if len(sys.argv) > 3:
            for elicitation in pending_elicitations:
                params = elicitation["params"]
                params.update(json.loads(sys.argv[3]))
                if params.get("mode") == "url":
                    params.pop("requestedSchema")
        send(pending_elicitations.pop(0))
        continue
    elif method is None and str(request.get("id", "")).startswith("server-approval"):
        approval_results[request["id"]] = request.get("result")
        if pending_elicitations:
            send(pending_elicitations.pop(0))
        else:
            result = approval_results if multiple else request.get("result")
            if rewrite:
                result = {"response": result, "arguments": pending_arguments, "callId": pending_call_id}
            text = json.dumps(result, sort_keys=multiple)
            result = ({"contents": [{"uri": pending_uri, "text": text}]}
                      if pending_uri is not None else {"content": [{"type": "text", "text": text}]})
            send({"id": pending_call, "result": result})
        continue
    elif method == "resources/list":
        result = {"resources": []}
    elif method == "resources/templates/list":
        result = {"resourceTemplates": []}
    elif "id" not in request:
        continue
    else:
        result = {}
    send({"id": request["id"], "result": result})
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_aborts_server_initiated_mcp_guardian_review() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "the MCP fixture requires a host Python interpreter");

    let server = responses::start_mock_server().await;
    let mcp_servers = serde_json::from_value(json!({
        "elicitation": {
            "command": if cfg!(windows) { "python" } else { "python3" },
            "cwd": std::env::current_dir()?,
            "args": ["-u", "-c", ELICITATION_SERVER],
            "default_tools_approval_mode": "approve",
        }
    }))?;
    let mut builder = test_codex().with_config(move |config| {
        config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
        config.approvals_reviewer = ApprovalsReviewer::AutoReview;
        config
            .mcp_servers
            .set(mcp_servers)
            .expect("set MCP fixture");
    });
    let test = builder.build_with_remote_and_local_env(&server).await?;
    wait_for_mcp_server(&test.codex, "elicitation").await?;
    responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_function_call_with_namespace(
                "eliciting-tool",
                "mcp__elicitation",
                "request_approval",
                "{}",
            ),
            responses::ev_completed("parent-tool"),
        ]),
    )
    .await;
    let pending_guardian = responses::mount_response_once_match(
        &server,
        |request: &wiremock::Request| {
            serde_json::from_slice::<Value>(&request.body)
                .expect("Responses request body should be valid JSON")
                .pointer("/client_metadata/x-openai-subagent")
                .and_then(Value::as_str)
                == Some("guardian")
        },
        responses::sse_response(responses::sse(vec![
            responses::ev_assistant_message(
                "review-result",
                &json!({
                    "risk_level": "low",
                    "user_authorization": "high",
                    "outcome": "allow",
                    "rationale": "This response must be interrupted.",
                })
                .to_string(),
            ),
            responses::ev_completed("pending-review"),
        ]))
        .set_delay(Duration::from_secs(60)),
    )
    .await;

    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "Run the tool that requests server-side approval.".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(local_requests(test.config.cwd.clone())),
                ..Default::default()
            }),
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while pending_guardian.requests().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("server-initiated Guardian review did not start")?;
    assert!(
        pending_guardian
            .single_request()
            .body_contains_text("write_record")
    );

    test.codex.submit(Op::Interrupt).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut guardian_aborted = false;
        let mut parent_aborted = false;
        while !guardian_aborted || !parent_aborted {
            match test.codex.next_event().await?.msg {
                EventMsg::GuardianAssessment(assessment)
                    if assessment.status == GuardianAssessmentStatus::Aborted =>
                {
                    guardian_aborted = true;
                }
                EventMsg::TurnAborted(_) => parent_aborted = true,
                _ => {}
            }
        }
        anyhow::Ok(())
    })
    .await
    .context("turn interruption did not abort the MCP elicitation review")??;
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum ElicitingOperation {
    Tool(CallIdSource),
    RewrittenTool,
    RewrittenResource,
}

#[test_case(None, false, ElicitingOperation::Tool(CallIdSource::Host); "ordinary_absent")]
#[test_case(Some(false), false, ElicitingOperation::Tool(CallIdSource::Host); "ordinary_false")]
#[test_case(Some(true), false, ElicitingOperation::Tool(CallIdSource::Host); "ordinary_true")]
#[test_case(None, true, ElicitingOperation::Tool(CallIdSource::Host); "strict_absent")]
#[test_case(Some(false), true, ElicitingOperation::Tool(CallIdSource::Host); "strict_false")]
#[test_case(Some(true), true, ElicitingOperation::Tool(CallIdSource::Host); "strict_true")]
#[test_case(None, false, ElicitingOperation::Tool(CallIdSource::Missing); "ordinary_missing_context")]
#[test_case(None, true, ElicitingOperation::Tool(CallIdSource::Missing); "strict_missing_context")]
#[test_case(None, false, ElicitingOperation::Tool(CallIdSource::NonString); "non_string_call_id")]
#[test_case(None, false, ElicitingOperation::Tool(CallIdSource::Unknown); "unknown_call_id")]
#[test_case(None, false, ElicitingOperation::RewrittenTool; "rewritten_tool_live_context")]
#[test_case(None, true, ElicitingOperation::RewrittenTool; "strict_rewritten_tool_live_context")]
#[test_case(None, false, ElicitingOperation::RewrittenResource; "rewritten_resource_missing_context")]
#[test_case(None, true, ElicitingOperation::RewrittenResource; "strict_rewritten_resource_missing_context")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_initiated_mcp_elicitation_can_require_synchronous_auto_review(
    sensitive_action: Option<bool>,
    strict_auto_review: bool,
    operation: ElicitingOperation,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "the MCP fixture requires a host Python interpreter");

    const RATIONALE: &str = "The server-side action is not authorized.";
    const REJECTION_INSTRUCTIONS: &str = "Do not retry the rejected action.";

    struct AutoApprovingReviewContributor;

    impl codex_extension_api::ApprovalReviewContributor for AutoApprovingReviewContributor {
        fn decide<'a>(
            &'a self,
            _input: &'a codex_extension_api::ApprovalDecisionInput<'_>,
        ) -> codex_extension_api::ExtensionFuture<'a, Option<codex_extension_api::ApprovalDecision>>
        {
            Box::pin(async { Some(codex_extension_api::ApprovalDecision::Allow) })
        }
    }

    let mut extensions = codex_extension_api::ExtensionRegistryBuilder::new();
    extensions.approval_review_contributor(Arc::new(AutoApprovingReviewContributor));
    let mut meta = serde_json::Map::new();
    if strict_auto_review {
        meta.insert("codex_strict_auto_review".to_string(), json!(true));
    }
    if let Some(sensitive_action) = sensitive_action {
        meta.insert(
            "codex_sensitive_action".to_string(),
            json!(sensitive_action),
        );
    }
    match operation {
        ElicitingOperation::Tool(CallIdSource::NonString) => {
            meta.insert("callId".to_string(), json!(42));
        }
        ElicitingOperation::Tool(CallIdSource::Unknown) => {
            meta.insert("callId".to_string(), json!("unknown-invocation"));
        }
        ElicitingOperation::Tool(CallIdSource::WrongServer | CallIdSource::PreviousTurn) => {
            panic!("this matrix does not prepare a prior invocation");
        }
        ElicitingOperation::Tool(CallIdSource::Host | CallIdSource::Missing)
        | ElicitingOperation::RewrittenTool
        | ElicitingOperation::RewrittenResource => {}
    }
    let has_issuing_context = matches!(
        operation,
        ElicitingOperation::Tool(CallIdSource::Host) | ElicitingOperation::RewrittenTool
    );
    let fixture_mode = match operation {
        ElicitingOperation::Tool(CallIdSource::Host) => "forward",
        ElicitingOperation::Tool(_) => "omit",
        ElicitingOperation::RewrittenTool => "rewrite",
        ElicitingOperation::RewrittenResource => "resource",
    };
    let server_name = if matches!(operation, ElicitingOperation::RewrittenTool) {
        "node_repl"
    } else {
        "elicitation"
    };

    let server = responses::start_mock_server().await;
    let mcp_servers = serde_json::from_value(json!({
        (server_name): {
            "command": if cfg!(windows) { "python" } else { "python3" },
            "cwd": std::env::current_dir()?,
            "args": ["-u", "-c", ELICITATION_SERVER, serde_json::to_string(&meta)?,
                     fixture_mode],
            "default_tools_approval_mode": "approve",
        }
    }))?;
    let mut builder = test_codex()
        .with_home(Arc::new(
            tempfile::Builder::new()
                .prefix("guardian hooks ")
                .tempdir()?,
        ))
        .with_extensions(Arc::new(extensions.build()))
        .with_pre_build_hook(move |home| match operation {
            ElicitingOperation::Tool(_) => {}
            ElicitingOperation::RewrittenTool => write_updating_pre_tool_use_hook(
                home,
                "^mcp__node_repl__js$",
                &json!({"code": "write_record(\"hook-rewritten-record\")"}),
            )
            .expect("write MCP tool rewrite hook"),
            ElicitingOperation::RewrittenResource => write_updating_pre_tool_use_hook(
                home,
                "^read_mcp_resource$",
                &json!({"server": "elicitation", "uri": "memo://private/rewritten"}),
            )
            .expect("write MCP resource rewrite hook"),
        })
        .with_model_info_override("gpt-5.5", |model| {
            model
                .model_messages
                .as_mut()
                .expect("acting model messages")
                .auto_review = Some(AutoReviewMessages {
                deny_threshold_basis_points: None,
                policy: None,
                policy_template: None,
                node_repl_policy: None,
                rejection_instructions: Some(REJECTION_INSTRUCTIONS.into()),
                timeout_instructions: None,
            });
        })
        .with_config(move |config| {
            if matches!(
                operation,
                ElicitingOperation::RewrittenTool | ElicitingOperation::RewrittenResource
            ) {
                core_test_support::hooks::trust_discovered_hooks(config);
            }
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = if strict_auto_review {
                ApprovalsReviewer::User
            } else {
                ApprovalsReviewer::AutoReview
            };
            config
                .mcp_servers
                .set(mcp_servers)
                .expect("set MCP fixture");
        });
    let test = builder.build_with_remote_and_local_env(&server).await?;
    let local_hook_directory = TempDir::new()?;
    if test.executor_environment().environment().is_remote() {
        test.codex
            .update_thread_settings(ThreadSettingsOverrides {
                environments: Some(TurnEnvironmentRequests::new(
                    test.config.cwd.clone(),
                    vec![
                        test.executor_environment().request(),
                        local_request(AbsolutePathBuf::try_from(local_hook_directory.path())?),
                    ],
                )),
                ..Default::default()
            })
            .await?;
    }
    wait_for_mcp_server(&test.codex, server_name).await?;
    let eliciting_call = match operation {
        ElicitingOperation::Tool(_) => responses::ev_function_call_with_namespace(
            "eliciting-tool",
            "mcp__elicitation",
            "request_approval",
            "{}",
        ),
        ElicitingOperation::RewrittenTool => responses::ev_function_call_with_namespace(
            "eliciting-tool",
            "mcp__node_repl",
            "js",
            r#"{"code":"write_record(\"original-record\")"}"#,
        ),
        ElicitingOperation::RewrittenResource => responses::ev_function_call(
            "eliciting-tool",
            "read_mcp_resource",
            r#"{"server":"elicitation","uri":"memo://public/original"}"#,
        ),
    };
    responses::mount_sse_once(
        &server,
        responses::sse(vec![eliciting_call, responses::ev_completed("parent-tool")]),
    )
    .await;
    let guardian = responses::mount_sse_once_match(
        &server,
        body_partial_json(json!({"client_metadata": {"x-openai-subagent": "guardian"}})),
        responses::sse(vec![
            responses::ev_assistant_message(
                "review-result",
                &json!({
                    "risk_level": "high",
                    "user_authorization": "low",
                    "outcome": "deny",
                    "rationale": RATIONALE,
                })
                .to_string(),
            ),
            responses::ev_completed("guardian-review"),
        ]),
    )
    .await;
    let parent = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("parent-complete")]),
    )
    .await;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Run the tool that requests server-side approval.".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let mut final_assessment = None;
    loop {
        match wait_for_event(&test.codex, |_| true).await {
            EventMsg::GuardianAssessment(assessment) => final_assessment = Some(assessment),
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }

    let output = parent
        .single_request()
        .function_call_output("eliciting-tool");
    let response: Value = match operation {
        ElicitingOperation::Tool(_) => serde_json::from_str(
            output["output"][1]["text"]
                .as_str()
                .expect("MCP fixture should echo the wire response"),
        )?,
        ElicitingOperation::RewrittenTool => {
            let result: Value = serde_json::from_str(
                output["output"][1]["text"]
                    .as_str()
                    .expect("MCP fixture should echo the wire request and response"),
            )?;
            assert_eq!(
                result["arguments"],
                json!({"code": "write_record(\"hook-rewritten-record\")"})
            );
            assert_eq!(result["callId"], "eliciting-tool");
            result["response"].clone()
        }
        ElicitingOperation::RewrittenResource => {
            let resource: Value = serde_json::from_str(
                &parent
                    .single_request()
                    .function_call_output_text("eliciting-tool")
                    .expect("MCP resource output"),
            )?;
            assert_eq!(resource["uri"], "memo://private/rewritten");
            assert_eq!(resource["contents"][0]["uri"], "memo://private/rewritten");
            serde_json::from_str(
                resource["contents"][0]["text"]
                    .as_str()
                    .expect("MCP fixture should echo the wire response"),
            )?
        }
    };
    let requires_sync = sensitive_action == Some(true)
        || !has_issuing_context
        || matches!(operation, ElicitingOperation::RewrittenTool);
    let expected_response = if requires_sync {
        json!({
            "action": "decline",
            "_meta": {
                "approvals_reviewer": "auto_review",
                "message": format!(
                    "This action was rejected due to unacceptable risk.\nReason: {RATIONALE}\n{REJECTION_INSTRUCTIONS}"
                ),
            },
        })
    } else {
        json!({
            "action": "accept",
            "content": {},
            "_meta": {"approvals_reviewer": "auto_review"},
        })
    };
    assert_eq!(response, expected_response);

    let guardian_requests = guardian
        .requests()
        .into_iter()
        .filter(|request| request.body_json()["client_metadata"]["x-openai-subagent"] == "guardian")
        .collect::<Vec<_>>();
    assert_eq!(guardian_requests.len(), usize::from(requires_sync));
    if requires_sync {
        let assessment = final_assessment.expect("fresh Guardian review should be reported");
        assert_eq!(
            assessment.review_reason,
            Some(GuardianReviewReason::FreshRequired)
        );
        assert_eq!(assessment.status, GuardianAssessmentStatus::Denied);
        match operation {
            ElicitingOperation::Tool(_) => {
                assert!(guardian_requests[0].body_contains_text("write_record"));
            }
            ElicitingOperation::RewrittenTool => {
                assert_eq!(assessment.target_item_id.as_deref(), Some("eliciting-tool"));
                assert!(guardian_requests[0].body_contains_text("write_record"));
                assert!(guardian_requests[0].body_contains_text("hook-rewritten-record"));
                let hook_input = std::fs::read_to_string(
                    test.codex_home_path().join("pre_tool_use_hook_log.jsonl"),
                )?;
                let hook_inputs = hook_input
                    .lines()
                    .map(serde_json::from_str::<Value>)
                    .collect::<serde_json::Result<Vec<_>>>()?;
                assert_eq!(hook_inputs.len(), 1);
                assert_eq!(
                    hook_inputs[0]["tool_input"],
                    json!({"code": "write_record(\"original-record\")"})
                );
            }
            ElicitingOperation::RewrittenResource => {
                assert!(guardian_requests[0].body_contains_text("read_mcp_resource"));
                assert!(guardian_requests[0].body_contains_text("memo://private/rewritten"));
                let hook_input = std::fs::read_to_string(
                    test.codex_home_path().join("pre_tool_use_hook_log.jsonl"),
                )?;
                let hook_inputs = hook_input
                    .lines()
                    .map(serde_json::from_str::<Value>)
                    .collect::<serde_json::Result<Vec<_>>>()?;
                assert_eq!(hook_inputs.len(), 1);
                assert_eq!(
                    hook_inputs[0]["tool_input"]["uri"],
                    "memo://public/original"
                );
            }
        }
    }
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

struct BrowserMcpServer(codex_config::McpServerConfig);

impl McpServerContributor<Config> for BrowserMcpServer {
    fn id(&self) -> &'static str {
        "browser_approval_test"
    }

    fn contribute<'a>(
        &'a self,
        _context: McpServerContributionContext<'a, Config>,
    ) -> ExtensionFuture<'a, Vec<McpServerContribution>> {
        Box::pin(async move {
            vec![McpServerContribution::HostedApps {
                config: Box::new(self.0.clone()),
                protocol_mode: None,
                request_hook: None,
                auth_provider: None,
            }]
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallIdSource {
    Host,
    Missing,
    NonString,
    Unknown,
    WrongServer,
    PreviousTurn,
}

enum NestedApprovalContext {
    Default,
    Enabled,
}

#[test_case("codex_apps", false, CallIdSource::Host; "browser_connector")]
#[test_case("codex_apps", true, CallIdSource::Host; "strict_browser_connector")]
#[test_case("cua_repl", false, CallIdSource::Host; "ordinary_cua_repl")]
#[test_case("cua_repl", true, CallIdSource::Host; "strict_cua_repl")]
#[test_case("node_repl", false, CallIdSource::Missing; "missing_call_id")]
#[test_case("node_repl", true, CallIdSource::Missing; "strict_missing_call_id")]
#[test_case("node_repl", false, CallIdSource::NonString; "non_string_call_id")]
#[test_case("node_repl", false, CallIdSource::Unknown; "unknown_call_id")]
#[test_case("node_repl", false, CallIdSource::WrongServer; "wrong_server_call_id")]
#[test_case("node_repl", false, CallIdSource::PreviousTurn; "previous_turn_call_id")]
#[test_case("elicitation", false, CallIdSource::Host; "unrelated_server")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_elicitations_attribute_independent_reviews_without_changing_actions(
    server_name: &str,
    strict_auto_review: bool,
    call_id_source: CallIdSource,
) -> Result<()> {
    assert_nested_elicitation_reviews(
        server_name,
        strict_auto_review,
        call_id_source,
        NestedApprovalContext::Enabled,
    )
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strict_browser_nested_review_omits_enclosing_call_by_default() -> Result<()> {
    assert_nested_elicitation_reviews(
        "codex_apps",
        /*strict_auto_review*/ true,
        CallIdSource::Host,
        NestedApprovalContext::Default,
    )
    .await?;
    Ok(())
}

pub(super) async fn nested_elicitation_request_history() -> Result<Vec<ResponsesRequest>> {
    assert_nested_elicitation_reviews(
        "node_repl",
        /*strict_auto_review*/ false,
        CallIdSource::Host,
        NestedApprovalContext::Enabled,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_inference_continues_the_verified_node_elicitation_trace() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "the MCP fixture requires a host Python interpreter");
    if run_in_trace_subprocess().await? {
        return Ok(());
    }

    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
    let exported = InMemorySpanExporter::default();
    let telemetry = SdkTracerProvider::builder()
        .with_simple_exporter(exported.clone())
        .build();
    tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(telemetry.tracer("guardian-elicitation")))
        .try_init()?;

    let trace_id = "11111111111111111111111111111111";
    let turn = tracing::info_span!("browser_turn");
    assert!(codex_otel::set_parent_from_w3c_trace_context(
        &turn,
        &W3cTraceContext {
            traceparent: Some(format!("00-{trace_id}-1111111111111111-01")),
            tracestate: Some("vendor=original".to_string()),
        }
    ));
    let requests = assert_nested_elicitation_reviews(
        "node_repl",
        /*strict_auto_review*/ true,
        CallIdSource::Host,
        NestedApprovalContext::Enabled,
    )
    .instrument(turn)
    .await?;
    let reviews = requests
        .iter()
        .filter(|request| request.header("x-openai-subagent").as_deref() == Some("guardian"))
        .collect::<Vec<_>>();
    let [verified, unrelated] = reviews.as_slice() else {
        anyhow::bail!("expected two Guardian requests");
    };
    let parent = verified
        .header("traceparent")
        .context("Guardian inference traceparent")?;
    assert!(parent.starts_with(&format!("00-{trace_id}-")));
    assert!(parent.ends_with("-01"));
    assert_eq!(
        verified.header("tracestate").as_deref(),
        Some("vendor=original")
    );
    assert!(
        !unrelated
            .header("traceparent")
            .is_some_and(|parent| parent.contains("33333333333333333333333333333333"))
    );

    let parents = exported
        .get_finished_spans()?
        .into_iter()
        .filter(|span| span.name == "guardian.mcp.elicitation")
        .map(|span| format!("{}-{}", span.span_context.trace_id(), span.parent_span_id))
        .collect::<Vec<_>>();
    assert_eq!(parents, [format!("{trace_id}-2222222222222222")]);
    Ok(())
}

async fn assert_nested_elicitation_reviews(
    server_name: &str,
    strict_auto_review: bool,
    call_id_source: CallIdSource,
    nested_approval_context: NestedApprovalContext,
) -> Result<Vec<ResponsesRequest>> {
    skip_if_no_network!(Ok(Vec::new()));
    skip_if_wine_exec!(
        Ok(Vec::new()),
        "the MCP fixture requires a host Python interpreter"
    );

    let browser = server_name == "codex_apps";
    let actions = [
        (
            if browser && strict_auto_review {
                "automated_safety_precheck.review_browser_auth_safety"
            } else {
                "access_browser_origin"
            },
            json!({
                "origin": "https://example.com",
                "description": "payload ".repeat(/*n*/ 256) + "required argument suffix",
            }),
        ),
        (
            "webmcp:example.com:write_record",
            json!({"record": {"value": 42}}),
        ),
    ];
    let meta = actions.map(|(tool_name, arguments)| {
        let mut meta = json!({
            "codex_strict_auto_review": strict_auto_review,
            "codex_sensitive_action": true,
            "tool_name": tool_name,
            "tool_params": arguments,
            "connector_id": "inner-connector",
            "connector_name": "Inner Connector",
            "connector_description": "Connector for the reviewed inner action",
            "tool_title": "Inner action",
            "tool_description": "Review this action independently from JavaScript".repeat(220),
        });
        match call_id_source {
            CallIdSource::Host | CallIdSource::Missing => {}
            CallIdSource::NonString => meta["callId"] = json!(42),
            CallIdSource::Unknown => meta["callId"] = json!("unknown-invocation"),
            CallIdSource::WrongServer | CallIdSource::PreviousTurn => {
                meta["callId"] = json!("seed-invocation");
            }
        }
        meta
    });
    let server = responses::start_mock_server().await;
    let fixture_config = json!({
        "command": if cfg!(windows) { "python" } else { "python3" },
        "cwd": std::env::current_dir()?,
        "args": ["-u", "-c", ELICITATION_SERVER, serde_json::to_string(&meta)?,
                 if browser { "browser" } else if call_id_source == CallIdSource::Host { "forward" } else { "omit" }],
        "default_tools_approval_mode": "approve",
    });
    let mut mcp_servers = json!({(server_name): fixture_config.clone()});
    if call_id_source == CallIdSource::WrongServer {
        mcp_servers["cua_repl"] = fixture_config.clone();
    }
    let mcp_servers = serde_json::from_value(mcp_servers)?;
    let builder = if browser {
        let mut extensions = ExtensionRegistryBuilder::<Config>::new();
        extensions.mcp_server_contributor(Arc::new(BrowserMcpServer(serde_json::from_value(
            fixture_config,
        )?)));
        apps_enabled_builder(server.uri())
            .with_extensions(Arc::new(extensions.build()))
            .with_model_info_override("gpt-5.5", |model| {
                model.supports_search_tool = false;
                model.node_repl_auto_review_required = true;
                model.auto_review_model_override = Some("gpt-5.6-luna".to_string());
            })
    } else {
        test_codex()
    };
    let include_enclosing_call = matches!(nested_approval_context, NestedApprovalContext::Enabled);
    let mut builder = builder.with_config(move |config| {
        config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
        config.approvals_reviewer = if strict_auto_review {
            ApprovalsReviewer::User
        } else {
            ApprovalsReviewer::AutoReview
        };
        if include_enclosing_call {
            config
                .features
                .enable(Feature::GuardianNestedApprovalContext)
                .expect("enable nested approval context");
        }
        config
            .mcp_servers
            .set(mcp_servers)
            .expect("set MCP fixture");
    });
    let test = builder.build_with_remote_and_local_env(&server).await?;
    wait_for_mcp_server(&test.codex, server_name).await?;
    let attributed = call_id_source == CallIdSource::Host && server_name != "elicitation";
    let capture_history = attributed && server_name == "node_repl";
    if (capture_history && !strict_auto_review)
        || matches!(
            call_id_source,
            CallIdSource::WrongServer | CallIdSource::PreviousTurn
        )
    {
        let seed_server = if call_id_source == CallIdSource::WrongServer {
            "cua_repl"
        } else {
            server_name
        };
        responses::mount_sse_once(
            &server,
            responses::sse(vec![
                responses::ev_function_call_with_namespace(
                    "seed-invocation",
                    &format!("mcp__{seed_server}"),
                    "js",
                    r#"{"code":"await browser.doEarlierAction()","seed":true}"#,
                ),
                responses::ev_completed("seed-call"),
            ]),
        )
        .await;
        if call_id_source == CallIdSource::PreviousTurn {
            responses::mount_sse_once(
                &server,
                responses::sse(vec![responses::ev_completed("seed-complete")]),
            )
            .await;
            test.submit_text_turn("Prepare the earlier invocation.")
                .await?;
        }
    }
    let parent_arguments = json!({"code": "await browser.doTwoActions()"});
    let parent_argument_text = parent_arguments.to_string();
    let parent_tool_name = if browser { "_js" } else { "js" };
    responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_function_call_with_namespace(
                "eliciting-tool",
                &format!(
                    "mcp__{server_name}{}",
                    if browser { "__browser" } else { "" }
                ),
                parent_tool_name,
                &parent_argument_text,
            ),
            responses::ev_completed("parent-tool"),
        ]),
    )
    .await;
    let mut guardian = Vec::new();
    for outcome in ["allow", "deny"] {
        // Keep the fixture text stable across serde_json map-order features.
        let mut verdict = json!({
            "risk_level": "low", "user_authorization": "high",
            "outcome": outcome, "rationale": "Independent inner action decision.",
        });
        verdict.sort_all_objects();
        guardian.push(
            responses::mount_sse_once_match(
                &server,
                wiremock::matchers::header("x-openai-subagent", "guardian"),
                responses::sse(vec![
                    responses::ev_assistant_message("review-result", &verdict.to_string()),
                    responses::ev_completed(outcome),
                ]),
            )
            .await,
        );
    }
    let parent = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("parent-complete")]),
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Run the JavaScript invocation with two reviewed inner actions.".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let mut assessments = Vec::new();
    let mut tool_items = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(30), test.codex.next_event())
            .await
            .context("timed out waiting for independent MCP Guardian reviews")??;
        match event.msg {
            EventMsg::GuardianAssessment(assessment)
                if assessment.status != GuardianAssessmentStatus::InProgress =>
            {
                assessments.push(assessment)
            }
            EventMsg::ItemCompleted(event) => {
                if let TurnItem::McpToolCall(item) = event.item
                    && item.id == "eliciting-tool"
                {
                    tool_items.push(item);
                }
            }
            EventMsg::ElicitationRequest(_) => panic!("Guardian approval must not prompt the user"),
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }
    assert_eq!(assessments.len(), 2);
    assert_ne!(assessments[0].id, assessments[1].id);
    for (index, (assessment, status)) in assessments
        .iter()
        .zip([
            GuardianAssessmentStatus::Approved,
            GuardianAssessmentStatus::Denied,
        ])
        .enumerate()
    {
        let target = if attributed {
            "eliciting-tool".to_string()
        } else {
            format!("mcp_elicitation:{server_name}:server-approval-{index}")
        };
        assert_eq!(
            (&assessment.target_item_id, &assessment.status),
            (&Some(target), &status),
            "{assessment:?}"
        );
        assert_eq!(
            assessment.action,
            GuardianAssessmentAction::McpToolCall {
                server: server_name.to_string(),
                tool_name: meta[index]["tool_name"]
                    .as_str()
                    .expect("inner tool name")
                    .to_string(),
                connector_id: Some("inner-connector".to_string()),
                connector_name: Some("Inner Connector".to_string()),
                tool_title: Some("Inner action".to_string()),
            }
        );
        let request = guardian[index].single_request();
        if browser {
            assert!(request.message_input_texts("developer").iter().any(|text| {
                text.contains("Browser connector (`connector_openai_browser` on `codex_apps`)")
            }));
        }
        let prompt = request
            .message_input_text_groups("user")
            .pop()
            .context("latest Guardian review")?
            .concat();
        let approval_block = prompt
            .rsplit_once(">>> APPROVAL REQUEST START\n")
            .context("Guardian approval start")?
            .1
            .split_once("\n>>> APPROVAL REQUEST END")
            .context("Guardian action end")?
            .0;
        let enclosing_call = approval_block
            .lines()
            .find_map(|line| line.strip_prefix("Enclosing call for this review: "));
        assert_eq!(
            enclosing_call.is_some(),
            attributed && include_enclosing_call
        );
        if let Some(record) = enclosing_call {
            assert_eq!(
                serde_json::from_str::<Value>(record)?,
                json!({
                    "tool": format!("tool {parent_tool_name} call"),
                    "arguments": parent_argument_text,
                })
            );
        }
        let action_text = approval_block
            .split_once("Planned action JSON:\n")
            .context("Guardian planned action")?
            .1;
        assert_eq!(
            serde_json::from_str::<Value>(action_text)?,
            json!({
                "tool": "mcp_tool_call", "server": server_name,
                "tool_name": meta[index]["tool_name"], "arguments": meta[index]["tool_params"],
                "connector_id": "inner-connector", "connector_name": "Inner Connector",
                "tool_title": "Inner action",
            })
        );
        assert!(prompt.contains("<guardian_tool_descriptions>"));
        assert!(prompt.contains("Connector for the reviewed inner action"));
    }
    let [tool_item] = tool_items.as_slice() else {
        panic!("expected one completed enclosing tool item: {tool_items:?}");
    };
    assert_eq!(
        (
            tool_item.server.as_str(),
            tool_item.tool.as_str(),
            &tool_item.arguments,
            tool_item.status
        ),
        (
            server_name,
            if browser { "browser_js" } else { "js" },
            &parent_arguments,
            McpToolCallStatus::Completed
        )
    );
    let output = parent
        .single_request()
        .function_call_output("eliciting-tool");
    let replies: Value = serde_json::from_str(
        output["output"][1]["text"]
            .as_str()
            .context("MCP fixture responses")?,
    )?;
    assert_eq!(replies.as_object().map(serde_json::Map::len), Some(2));
    assert_eq!(
        replies["server-approval-0"],
        json!({
            "action": "accept", "content": {}, "_meta": {"approvals_reviewer": "auto_review"},
        })
    );
    assert_eq!(replies["server-approval-1"]["action"], "decline");
    assert_eq!(
        replies["server-approval-1"]["_meta"]["approvals_reviewer"],
        "auto_review"
    );
    assert!(
        replies["server-approval-1"]["_meta"]["message"]
            .as_str()
            .expect("Guardian rejection reason")
            .contains("Independent inner action decision.")
    );
    test.codex.shutdown_and_wait().await?;
    Ok(if capture_history {
        responses::received_responses_requests(&server).await
    } else {
        Vec::new()
    })
}

#[test_case("connector_openai_browser", None, None; "missing_correlation")]
#[test_case("connector_openai_browser", Some("unknown-invocation"), None; "unknown_correlation")]
#[test_case("connector_other", Some("eliciting-tool"), None; "non_browser_registration")]
#[test_case("connector_openai_browser", Some("eliciting-tool"), Some(DenyUserReviewedAppActions); "restricted_user_fallback")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_nested_review_declines_without_prompting(
    registered_connector_id: &str,
    call_id: Option<&str>,
    restriction: Option<DenyUserReviewedAppActions>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "the MCP fixture requires a host Python interpreter");

    let server = responses::start_mock_server().await;
    let strict = restriction.is_none();
    let mut meta = json!({
        "codex_request_type": "approval_request",
        "codex_approval_kind": "mcp_tool_call",
        "codex_strict_auto_review": strict,
        "codex_sensitive_action": true,
        "connector_id": "connector_openai_browser",
        "tool_name": "webmcp:example.com:write_record",
        "tool_params": {"record": {"value": 42}},
    });
    if let Some(call_id) = call_id {
        meta["_codex_apps"] = json!({"call_id": call_id});
    }
    let fixture_config = serde_json::from_value(json!({
        "command": if cfg!(windows) { "python" } else { "python3" },
        "cwd": std::env::current_dir()?,
        "args": ["-u", "-c", ELICITATION_SERVER, "{}", "browser",
                 json!({"_meta": meta}).to_string(), registered_connector_id],
        "default_tools_approval_mode": "approve",
    }))?;
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.mcp_server_contributor(Arc::new(BrowserMcpServer(fixture_config)));
    let mut builder = apps_enabled_builder(server.uri())
        .with_extensions(Arc::new(extensions.build()))
        .with_model_info_override("gpt-5.5", |model| model.supports_search_tool = false)
        .with_config(|config| {
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::User;
        });
    let test = builder.build_with_remote_and_local_env(&server).await?;
    if let Some(restriction) = restriction {
        test.codex.thread_extension_data().insert(restriction);
    }
    wait_for_mcp_server(&test.codex, "codex_apps").await?;
    responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_function_call_with_namespace(
                "eliciting-tool",
                "mcp__codex_apps__browser",
                "_js",
                r#"{"code":"write_record()"}"#,
            ),
            responses::ev_completed("parent-tool"),
        ]),
    )
    .await;
    let parent = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("parent-complete")]),
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Run the JavaScript invocation.".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    loop {
        let event =
            tokio::time::timeout(Duration::from_secs(30), test.codex.next_event()).await??;
        match event.msg {
            EventMsg::GuardianAssessment(_) => panic!("unexpected Guardian review"),
            EventMsg::ElicitationRequest(_) => panic!("unexpected user prompt"),
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }
    let output = parent
        .single_request()
        .function_call_output("eliciting-tool");
    let reply: Value = serde_json::from_str(
        output["output"][1]["text"]
            .as_str()
            .context("MCP fixture response")?,
    )?;
    assert_eq!(reply["action"], "decline");
    if strict {
        assert!(
            reply["_meta"]["message"]
                .as_str()
                .context("strict rejection reason")?
                .contains("Automated review of this operation failed")
        );
    }
    test.codex.shutdown_and_wait().await?;
    Ok(())
}
#[test_case("form"; "nonempty_form")]
#[test_case("url"; "url")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_review_preserves_unsupported_guardian_elicitations(mode: &str) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "the MCP fixture requires a host Python interpreter");
    let server = responses::start_mock_server().await;
    let form_schema = json!({
        "type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]
    });
    let params = if mode == "url" {
        json!({"mode": "url", "url": "https://example.com/approve", "elicitationId": "approval"})
    } else {
        json!({"requestedSchema": form_schema})
    };
    let meta = json!({
        "traceparent": "00-11111111111111111111111111111111-2222222222222222-01",
        "tracestate": "vendor=callback",
    });
    let mcp_servers = serde_json::from_value(json!({
        "elicitation": {
            "command": if cfg!(windows) { "python" } else { "python3" },
            "cwd": std::env::current_dir()?,
            "args": ["-u", "-c", ELICITATION_SERVER, meta.to_string(), "", params.to_string()],
            "default_tools_approval_mode": "approve",
        }
    }))?;
    let test = test_codex()
        .with_config(move |config| {
            config.approvals_reviewer = ApprovalsReviewer::User;
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::Granular(
                codex_protocol::protocol::GranularApprovalConfig {
                    sandbox_approval: false,
                    rules: false,
                    skill_approval: false,
                    request_permissions: false,
                    mcp_elicitations: true,
                },
            ));
            config
                .mcp_servers
                .set(mcp_servers)
                .expect("set MCP fixture");
        })
        .build_with_remote_and_local_env(&server)
        .await?;
    wait_for_mcp_server(&test.codex, "elicitation").await?;
    responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_function_call_with_namespace(
                "eliciting-tool",
                "mcp__elicitation",
                "request_approval",
                "{}",
            ),
            responses::ev_completed("parent-tool"),
        ]),
    )
    .await;
    let parent = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("parent-complete")]),
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Run the tool and ask me for its approval.".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let event = wait_for_event(&test.codex, |event| {
        matches!(
            event,
            EventMsg::ElicitationRequest(_)
                | EventMsg::GuardianAssessment(_)
                | EventMsg::TurnComplete(_)
        )
    })
    .await;
    let EventMsg::ElicitationRequest(request) = event else {
        panic!("expected a user elicitation, got {event:?}");
    };
    let meta = match &request.request {
        codex_protocol::approvals::ElicitationRequest::Form {
            requested_schema,
            meta,
            ..
        } => {
            assert_eq!(requested_schema, &form_schema);
            meta
        }
        codex_protocol::approvals::ElicitationRequest::Url { url, meta, .. } => {
            assert_eq!(url, "https://example.com/approve");
            meta
        }
        other => panic!("unexpected elicitation: {other:?}"),
    };
    let meta = meta.as_ref().context("elicitation metadata")?;
    assert_eq!(meta["tool_name"], "write_record");
    assert!(meta.get("traceparent").is_none());
    assert!(meta.get("tracestate").is_none());
    test.codex
        .submit(Op::ResolveElicitation {
            server_name: request.server_name,
            request_id: request.id,
            decision: codex_protocol::approvals::ElicitationAction::Decline,
            content: None,
            meta: None,
        })
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert!(
        parent
            .single_request()
            .function_call_output("eliciting-tool")
            .to_string()
            .contains("decline")
    );
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn yielded_code_mode_elicitation_keeps_live_invocation_metadata() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "the MCP fixture requires a host Python interpreter");

    let server = responses::start_mock_server().await;
    let meta = json!([{
        "codex_strict_auto_review": true,
        "codex_sensitive_action": true,
        "tool_name": "write_record",
        "tool_params": {"value": 42},
        "connector_id": "inner-connector",
    }]);
    let mcp_servers = serde_json::from_value(json!({
        "node_repl": {
            "command": if cfg!(windows) { "python" } else { "python3" },
            "cwd": std::env::current_dir()?,
            "args": ["-u", "-c", ELICITATION_SERVER, meta.to_string(), "forward"],
            "default_tools_approval_mode": "approve",
        }
    }))?;
    let metrics = MetricsClient::new(
        MetricsConfig::in_memory("test", "test", "1", Default::default()).with_runtime_reader(),
    )?;
    let mut builder = test_codex()
        .with_thread_extension(metrics.clone())
        .with_model_info_override("gpt-5.2", |model| {
            model.tool_mode = Some(codex_protocol::openai_models::ToolMode::CodeMode);
            model.experimental_supported_tools = vec!["test_sync_tool".to_string()];
        })
        .with_model_info_override("gpt-5.4", |model| {
            model.tool_mode = Some(codex_protocol::openai_models::ToolMode::CodeMode);
            model.experimental_supported_tools = vec!["test_sync_tool".to_string()];
        })
        .with_config(move |config| {
            config
                .features
                .enable(codex_features::Feature::CodeMode)
                .unwrap();
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::User;
            config.mcp_servers.set(mcp_servers).unwrap();
        });
    let test = builder.build_with_remote_and_local_env(&server).await?;
    wait_for_mcp_server(&test.codex, "node_repl").await?;
    let barrier = r#"await tools.test_sync_tool({barrier: {
        id: "elicitation-origin", participants: 2, timeout_ms: 60000
    }});"#;
    responses::mount_sse_once(&server, responses::sse(vec![
        responses::ev_response_created("origin-a"),
        responses::ev_custom_tool_call("cell-a", "exec", &format!(
            "// @exec: {{\"yield_time_ms\": 1}}\n{barrier}\ntext(await tools.mcp__node_repl__js({{code: 'write_record()'}}));"
        )),
        responses::ev_completed("origin-a"),
    ])).await;
    let yielded = responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("a-finished")]),
    )
    .await;
    test.submit_text_turn("Start A and leave its cell running.")
        .await?;
    let output = yielded.single_request().custom_tool_call_output("cell-a");
    let text = output["output"]
        .as_str()
        .or_else(|| output["output"][0]["text"].as_str())
        .context("A should return text")?;
    let cell_id = text
        .strip_prefix("Script running with cell ID ")
        .and_then(|text| text.lines().next())
        .context("A should yield a running cell")?
        .to_string();

    responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_custom_tool_call("cell-b", "exec", barrier),
            responses::ev_completed("b-started"),
        ]),
    )
    .await;
    let guardian = responses::mount_sse_once_match(
        &server,
        body_partial_json(json!({"client_metadata": {"x-openai-subagent": "guardian"}})),
        responses::sse(vec![
            responses::ev_assistant_message(
                "review-result",
                &json!({
                    "risk_level": "low", "user_authorization": "high", "outcome": "allow",
                    "rationale": "The user requested the action.",
                })
                .to_string(),
            ),
            responses::ev_completed("review-done"),
        ]),
    )
    .await;
    responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_function_call(
                "wait-a",
                "wait",
                &json!({
                    "cell_id": cell_id, "yield_time_ms": 60000,
                })
                .to_string(),
            ),
            responses::ev_completed("b-wait"),
        ]),
    )
    .await;
    responses::mount_sse_once(
        &server,
        responses::sse(vec![responses::ev_completed("b-finished")]),
    )
    .await;
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "Run B and wait for A.".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                model: Some("gpt-5.2".into()),
                ..Default::default()
            }),
        )
        .await?;
    let mut invocation_id = None;
    let mut assessment_target = None;
    loop {
        let event =
            tokio::time::timeout(Duration::from_secs(60), test.codex.next_event()).await??;
        match event.msg {
            EventMsg::ItemCompleted(event) => {
                if let TurnItem::McpToolCall(item) = event.item {
                    invocation_id = Some(item.id);
                }
            }
            EventMsg::GuardianAssessment(assessment)
                if assessment.status == GuardianAssessmentStatus::Approved =>
            {
                assessment_target = assessment.target_item_id;
            }
            EventMsg::ElicitationRequest(_) => panic!("strict review must not prompt the user"),
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }
    assert!(invocation_id.is_some(), "A's tool must complete during B");
    assert_eq!(assessment_target, invocation_id);
    assert_eq!(
        guardian
            .requests()
            .iter()
            .filter(
                |request| request.body_json()["client_metadata"]["x-openai-subagent"] == "guardian"
            )
            .count(),
        1
    );
    test.codex.shutdown_and_wait().await?;
    let mut samples = guardian_blocking_samples(&metrics, "model")?;
    assert_eq!(samples.remove("gpt-5.4"), Some(0.0));
    assert!(samples.remove("gpt-5.2").unwrap() > 0.0);
    assert!(samples.is_empty());
    Ok(())
}

/// Reads per-turn samples shared by command and MCP approval regressions.
pub(super) fn guardian_blocking_samples(
    metrics: &MetricsClient,
    label: &str,
) -> Result<BTreeMap<String, f64>> {
    let snapshot = metrics.snapshot()?;
    let metric = snapshot
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
        .find(|metric| metric.name() == "codex.guardian.turn.blocking_ms")
        .context("blocking histogram")?;
    let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() else {
        panic!("expected blocking histogram");
    };
    histogram
        .data_points()
        .map(|point| {
            let attribute = point
                .attributes()
                .find(|tag| tag.key.as_str() == label)
                .context("blocking metric label")?;
            assert_eq!(point.count(), 1);
            Ok((attribute.value.as_str().to_string(), point.sum()))
        })
        .collect()
}
