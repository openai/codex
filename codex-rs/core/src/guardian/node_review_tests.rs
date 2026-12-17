//! Exercises out-of-order MCP results and reviews for two steps in the same turn.
#![cfg(test)]

use super::*;
use crate::tools::context::McpToolOutput;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::McpHandler;
use crate::tools::registry::CoreToolRuntime;
use crate::turn_diff_tracker::TurnDiffTracker;
use codex_tools::ToolName;
use codex_utils_output_truncation::TruncationPolicy;
use pretty_assertions::assert_eq;
use serde_json::json;
use tokio::sync::Mutex;

const IMAGE: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
const NODE_POLICY: &str = "Captured node review policy.";

#[test_case::test_case("node_repl", false; "node_becomes_required")]
#[test_case::test_case("node_repl", true; "node_no_longer_required")]
#[test_case::test_case("cua_repl", false; "cua_becomes_required")]
#[test_case::test_case("cua_repl", true; "cua_no_longer_required")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_review_uses_captured_action_settings(
    server_name: &str,
    first_required: bool,
) -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        ["review-b", "review-a"]
            .into_iter()
            .map(|id| {
                sse(vec![
                    ev_response_created(id),
                    ev_assistant_message("assessment", r#"{"outcome":"allow"}"#),
                    ev_completed(id),
                ])
            })
            .collect(),
    )
    .await;
    let (mut session, mut turn) = guardian_test_session_and_turn(&server).await;
    let mut reviewer = turn.model_info().model.as_ref().clone();
    reviewer.slug = "codex-auto-review".to_string();
    reviewer.model_messages = Some(serde_json::from_value(json!({
        "auto_review": {"node_repl_policy": NODE_POLICY}
    }))?);
    let manager = StaticModelsManager::new(
        Some(Arc::clone(&session.services.auth_manager)),
        ModelsResponse {
            models: vec![reviewer],
        },
        codex_models_manager::ModelOrigin::ExplicitConfig,
    );
    Arc::get_mut(&mut session)
        .expect("unique session")
        .services
        .models_manager = Arc::new(manager);
    let turn_mut = Arc::get_mut(&mut turn).expect("unique turn");
    let features = &mut Arc::make_mut(&mut turn_mut.config).features;
    features.disable(Feature::GuardianEnhancedNodeReplTranscripts)?;
    features.disable(Feature::GuardianNodeReplTranscriptImages)?;
    update_turn_settings_for_test(turn_mut, |settings| {
        let model = Arc::make_mut(&mut settings.model_info);
        model.guardian = None;
        model.node_repl_auto_review_required = first_required;
        model.auto_review_model_override = Some("codex-auto-review".to_string());
    });
    crate::guardian::test_host::install(&session, &turn.config);
    seed_guardian_parent_history(&session, &turn).await;

    let step_a = StepContext::for_test(Arc::clone(&turn));
    let mut step_b = StepContext::for_test(turn);
    let settings = Arc::make_mut(&mut Arc::get_mut(&mut step_b).expect("unique step").settings);
    let model = Arc::make_mut(&mut settings.model_info);
    model.slug = "model-b".to_string();
    model.node_repl_auto_review_required = !first_required;

    let handler = McpHandler::new(serde_json::from_value(json!({
        "server_name": server_name,
        "tool_name": "js",
        "tool_namespace": format!("mcp__{server_name}"),
        "tool": {"name": "js", "inputSchema": {"type": "object", "properties": {}}}
    }))?)?;
    // B completes first. Only the step requiring review should retain its result.
    for (call_id, text, step) in [
        ("call-b", "result-b", &step_b),
        ("call-a", "result-a", &step_a),
    ] {
        let invocation = ToolInvocation {
            session: Arc::clone(&session),
            step_context: Arc::clone(step),
            cancellation_token: CancellationToken::new(),
            tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
            call_id: call_id.into(),
            tool_name: ToolName::namespaced(format!("mcp__{server_name}"), "js"),
            source: ToolCallSource::CodeMode {
                cell_id: format!("cell-{call_id}"),
                runtime_tool_call_id: call_id.to_string(),
            },
            payload: ToolPayload::Function {
                arguments: "{}".to_string(),
            },
            native_call: None,
            environments: Default::default(),
        };
        let output = McpToolOutput {
            output_mode: Default::default(),
            result: serde_json::from_value(json!({
                "content": [
                    {"type": "text", "text": text},
                    {"type": "image", "mimeType": "image/png", "data": IMAGE}
                ]
            }))?,
            tool_input: json!({}),
            result_metadata_capture_allowed: false,
            result_capture: None,
            wall_time: Duration::ZERO,
            original_image_detail_supported: false,
            truncation_policy: TruncationPolicy::Tokens(10_000),
        };
        handler.on_tool_result_accepted(&invocation, &output);
    }

    // Review B first as well, so a delayed A review cannot inherit B's policy.
    for step in [&step_b, &step_a] {
        let (outcome, _) = run_guardian_review_session_for_test(
            Arc::clone(&session),
            GuardianReviewContext::from(step),
            guardian_mcp_request(server_name, "js"),
            ApprovalRequestReasons::default(),
            /*external_cancel*/ None,
            /*max_attempts*/ 1,
        )
        .await;
        assert!(matches!(outcome, GuardianReviewOutcome::Completed(_)));
    }
    let requests = responses.requests();
    assert_eq!(requests.len(), 2);
    for (request, required) in requests.iter().zip([!first_required, first_required]) {
        let policies = request
            .message_input_texts("developer")
            .into_iter()
            .filter(|text| text == NODE_POLICY)
            .collect::<Vec<_>>();
        assert_eq!(
            policies,
            vec![NODE_POLICY.to_string(); usize::from(required)]
        );
        assert_eq!(
            (
                request.body_contains_text("result-a"),
                request.body_contains_text("result-b")
            ),
            (required && first_required, required && !first_required),
        );
        assert_eq!(
            request.message_input_image_urls("user"),
            vec![format!("data:image/png;base64,{IMAGE}"); usize::from(required)],
        );
    }
    Ok(())
}
