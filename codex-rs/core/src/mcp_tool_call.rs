pub(crate) mod recorded;

use std::collections::HashMap;
use std::time::Duration;
use std::time::Instant;

use crate::client_common::service_tier_for_request;
use crate::config::Config;
use crate::config::edit::ConfigEdit;
use crate::config::edit::ConfigEditsBuilder;
use crate::connectors;
use crate::function_tool::FunctionCallError;
use crate::guardian::GuardianApprovalRequest;
use crate::guardian::GuardianMcpAnnotations;
use crate::guardian::GuardianReviewContext;
use crate::mcp_openai_file::rewrite_mcp_tool_arguments_for_openai_files;
use crate::mcp_tool_approval_templates::RenderedMcpToolApprovalParam;
use crate::mcp_tool_approval_templates::render_mcp_tool_approval_template;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::tools::ApprovalContext;
use crate::tools::ApprovalResolution;
use crate::tools::ApprovalResolutionSource;
use crate::tools::context::ToolCallOrigin;
use crate::tools::hook_names::HookToolName;
use crate::tools::lifecycle::process_mcp_tool_result;
use crate::tools::sandboxing::ApprovalAction;
use crate::tools::sandboxing::ToolError;
use crate::turn_metadata::ExecutionMetadata;
use crate::turn_milestones::DirectToolStartCandidate;
use anyhow::Context;
use codex_analytics::AppInvocation;
use codex_analytics::ElicitationType;
use codex_analytics::InvocationType;
use codex_analytics::McpToolCallElicitation;
use codex_analytics::build_track_events_context;
use codex_api::HostedFileUploadContext;
use codex_config::ConfigLayerSource;
use codex_config::types::AppToolApproval;
use codex_config::types::ApprovalsReviewer;
use codex_connectors::AppToolPolicy;
use codex_connectors::AppToolPolicyEvaluator;
use codex_connectors::AppToolPolicyInput;
use codex_extension_api::ConversationHistorySnapshot;
use codex_extension_api::ExtensionData;
use codex_extension_api::McpToolContext;
use codex_extension_api::ToolLifecycleContributor;
use codex_features::Feature;
use codex_file_system::FileSystemSandboxContext;
use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::MCP_TOOL_CODEX_APPS_META_KEY;
use codex_mcp::McpPermissionPromptAutoApproveContext;
use codex_mcp::McpPermissionSource;
use codex_mcp::McpServerKey;
use codex_mcp::McpToolRequestMetaHook;
use codex_mcp::PreparedMcpCall;
use codex_mcp::SandboxState;
use codex_mcp::ToolInfo;
use codex_mcp::auth_elicitation_completed_result;
use codex_mcp::build_auth_elicitation_plan;
use codex_mcp::is_connector_auth_failure_from_tool_result;
use codex_mcp::mcp_permission_prompt_is_auto_approved;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::ThreadId;
use codex_protocol::approvals::ElicitationRequest;
use codex_protocol::items::McpAppDisplayMode;
use codex_protocol::items::McpAppUi;
use codex_protocol::items::McpToolCallError;
use codex_protocol::items::McpToolCallItem;
use codex_protocol::items::McpToolCallStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::mcp::CONFIRMATION_POLICIES_META_KEY;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::mcp::is_node_repl_backed_connector;
use codex_protocol::mcp::is_node_repl_backed_server;
use codex_protocol::mcp_approval_meta::APPROVAL_KIND_KEY as MCP_TOOL_APPROVAL_KIND_KEY;
use codex_protocol::mcp_approval_meta::APPROVAL_KIND_MCP_TOOL_CALL as MCP_TOOL_APPROVAL_KIND_MCP_TOOL_CALL;
use codex_protocol::mcp_approval_meta::CANCELLATION_REASON_KEY;
use codex_protocol::mcp_approval_meta::CONNECTOR_DESCRIPTION_KEY as MCP_TOOL_APPROVAL_CONNECTOR_DESCRIPTION_KEY;
use codex_protocol::mcp_approval_meta::CONNECTOR_ID_KEY as MCP_TOOL_APPROVAL_CONNECTOR_ID_KEY;
use codex_protocol::mcp_approval_meta::CONNECTOR_NAME_KEY as MCP_TOOL_APPROVAL_CONNECTOR_NAME_KEY;
use codex_protocol::mcp_approval_meta::CONVERSATION_GRANT_KEY;
use codex_protocol::mcp_approval_meta::McpApprovalCancellationReason;
use codex_protocol::mcp_approval_meta::PERSIST_ALWAYS as MCP_TOOL_APPROVAL_PERSIST_ALWAYS;
use codex_protocol::mcp_approval_meta::PERSIST_KEY as MCP_TOOL_APPROVAL_PERSIST_KEY;
use codex_protocol::mcp_approval_meta::PERSIST_SESSION as MCP_TOOL_APPROVAL_PERSIST_SESSION;
use codex_protocol::mcp_approval_meta::SOURCE_CONNECTOR as MCP_TOOL_APPROVAL_SOURCE_CONNECTOR;
use codex_protocol::mcp_approval_meta::SOURCE_KEY as MCP_TOOL_APPROVAL_SOURCE_KEY;
use codex_protocol::mcp_approval_meta::TOOL_ANNOTATIONS_KEY as MCP_TOOL_APPROVAL_TOOL_ANNOTATIONS_KEY;
use codex_protocol::mcp_approval_meta::TOOL_DESCRIPTION_KEY as MCP_TOOL_APPROVAL_TOOL_DESCRIPTION_KEY;
use codex_protocol::mcp_approval_meta::TOOL_NAME_KEY as MCP_TOOL_APPROVAL_TOOL_NAME_KEY;
use codex_protocol::mcp_approval_meta::TOOL_PARAMS_DISPLAY_KEY as MCP_TOOL_APPROVAL_TOOL_PARAMS_DISPLAY_KEY;
use codex_protocol::mcp_approval_meta::TOOL_PARAMS_KEY as MCP_TOOL_APPROVAL_TOOL_PARAMS_KEY;
use codex_protocol::mcp_approval_meta::TOOL_TITLE_KEY as MCP_TOOL_APPROVAL_TOOL_TITLE_KEY;
use codex_protocol::openai_models::InputModality;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::McpInvocation;
use codex_protocol::protocol::McpToolCallProgressEvent;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::request_user_input::RequestUserInputAnswer;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::request_user_input::RequestUserInputQuestion;
use codex_protocol::request_user_input::RequestUserInputQuestionOption;
use codex_protocol::request_user_input::RequestUserInputResponse;
use codex_rmcp_client::ElicitationAction;
use codex_rmcp_client::ElicitationResponse;
use codex_rmcp_client::TaskProgress;
use codex_rollout::state_db;
use codex_tool_call_id::ToolCallId;
use codex_tools::ToolName;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::truncate_mcp_tool_result;
use codex_utils_output_truncation::truncate_text;
use codex_utils_path_uri::PathUri;
use codex_utils_pty::DEFAULT_OUTPUT_BYTES_CAP;
use codex_utils_string::truncate_middle_with_marker;
use futures::future::BoxFuture;
use rmcp::model::ToolAnnotations;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use toml_edit::value;
use tracing::Instrument;
use tracing::Span;
use tracing::error;
use tracing::field::Empty;
use url::Url;

mod account;
pub(crate) mod conversation_history;
mod telemetry;

use account::McpToolAccountError;
use telemetry::McpCallMetricOutcome;
use telemetry::emit_mcp_call_metrics;
use telemetry::mcp_call_metric_outcome;
use telemetry::record_mcp_call_outcome_span_telemetry;

const MCP_RESULT_TELEMETRY_META_KEY: &str = "codex/telemetry";
const MCP_RESULT_TELEMETRY_SPAN_KEY: &str = "span";
const MCP_RESULT_TELEMETRY_TARGET_ID_KEY: &str = "target_id";
const MCP_RESULT_TELEMETRY_DID_TRIGGER_SERVER_USER_FLOW_KEY: &str = "did_trigger_server_user_flow";
const MCP_RESULT_TELEMETRY_TARGET_ID_SPAN_ATTR: &str = "codex.mcp.target.id";
const MCP_RESULT_TELEMETRY_SERVER_USER_FLOW_SPAN_ATTR: &str =
    "codex.mcp.server_user_flow.triggered";
const MCP_RESULT_TELEMETRY_TARGET_ID_MAX_CHARS: usize = 256;
const MCP_TOOL_CALL_EVENT_MAX_BYTES: usize = DEFAULT_OUTPUT_BYTES_CAP;
const APPS_INVOCATION_CONTEXT: &str = "invocation_context";

fn apps_invocation_context(tool: &ToolInfo) -> Option<&JsonValue> {
    tool.tool
        .meta
        .as_ref()?
        .get(MCP_TOOL_CODEX_APPS_META_KEY)?
        .get(APPS_INVOCATION_CONTEXT)
}

fn parse_mcp_tool_arguments(arguments: &str) -> serde_json::Result<Option<JsonValue>> {
    if arguments.trim().is_empty() {
        Ok(None)
    } else {
        serde_json::from_str(arguments).map(Some)
    }
}

/// Handles the specified tool call and dispatches the appropriate MCP tool-call
/// item lifecycle events to the `Session`.
#[expect(clippy::too_many_arguments)]
pub(crate) async fn handle_mcp_tool_call(
    sess: Arc<Session>,
    step_context: &Arc<StepContext>,
    cancellation_token: &CancellationToken,
    call_id: &ToolCallId,
    originating_call: Option<ToolCallOrigin>,
    advertised_tool: &ToolInfo,
    prepared_call: anyhow::Result<PreparedMcpCall>,
    conversation_history: Option<Arc<dyn ConversationHistorySnapshot>>,
    hook_tool_name: HookToolName,
    invocation_tool_name: ToolName,
    source: &crate::tools::context::ToolCallSource,
    arguments: String,
    encrypted_call: Option<crate::guardian::EncryptedMcpCall>,
    observe_server_result: impl FnOnce(&PreparedMcpCall, &CallToolResult),
) -> Result<CompletedMcpToolCall, FunctionCallError> {
    let turn_context = &step_context.turn;
    let server = advertised_tool.server_name().to_owned();
    let tool_name = advertised_tool.tool.name.to_string();
    let arguments_value = match parse_mcp_tool_arguments(&arguments) {
        Ok(value) => value,
        Err(e) => {
            error!("failed to parse tool call arguments: {e}");
            return Ok(CompletedMcpToolCall {
                result: CallToolResult::from_error_text(format!("err: {e}")),
                tool_input: JsonValue::Object(serde_json::Map::new()),
            });
        }
    };

    let invocation = McpInvocation {
        server: server.clone(),
        environment_id: advertised_tool
            .server_key()
            .scoped_environment_id()
            .map(str::to_owned),
        tool: tool_name.clone(),
        arguments: arguments_value.clone(),
    };

    let prepared = prepared_call.and_then(|call| {
        let issued_context = apps_invocation_context(advertised_tool);
        let context_changed = server == CODEX_APPS_MCP_SERVER_NAME
            && apps_invocation_context(call.tool_info()) != issued_context;
        // Only the connection that advertised the context may receive it after a catalog refresh.
        if context_changed && !call.uses_connection_from(&step_context.mcp) {
            return Err(advertised_tool.unavailable_to_model_error());
        }
        let mut metadata = mcp_tool_metadata(
            call.tool_info(),
            call.plugin_id(),
            invocation.arguments.as_ref(),
        )?;
        if context_changed {
            let apps_meta = metadata.codex_apps_meta.get_or_insert_default();
            if let Some(value) = issued_context {
                apps_meta.insert(APPS_INVOCATION_CONTEXT.to_string(), value.clone());
            } else {
                apps_meta.remove(APPS_INVOCATION_CONTEXT);
            }
        }
        Ok((call, metadata))
    });
    let (prepared_call, metadata) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            let result = notify_mcp_tool_call_skip(
                sess.as_ref(),
                turn_context.as_ref(),
                call_id,
                invocation,
                McpToolCallItemMetadata::default(),
                format!("{error:#}"),
                /*already_started*/ false,
            )
            .await;
            return Ok(CompletedMcpToolCall {
                result: CallToolResult::from_result(result),
                tool_input: arguments_value
                    .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new())),
            });
        }
    };
    let item_metadata = McpToolCallItemMetadata::from_tool_metadata(&server, &metadata);

    let approval_policy =
        match mcp_tool_approval_policy(&sess, &prepared_call, &metadata, encrypted_call) {
            Ok(policy) => policy,
            Err(error) => {
                let result = notify_mcp_tool_call_skip(
                    sess.as_ref(),
                    turn_context.as_ref(),
                    call_id,
                    invocation,
                    item_metadata,
                    error,
                    /*already_started*/ false,
                )
                .await;
                let outcome = McpCallMetricOutcome::from_status("error");
                emit_mcp_call_metrics(
                    &step_context.session_telemetry,
                    &outcome,
                    &server,
                    &tool_name,
                    metadata.connector_id.as_deref(),
                    metadata.connector_name.as_deref(),
                    /*duration*/ None,
                );
                return Ok(CompletedMcpToolCall {
                    result: CallToolResult::from_result(result),
                    tool_input: arguments_value
                        .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new())),
                });
            }
        };
    let requested_reviewer = sess.mcp_requested_reviewer(&step_context.settings).await;
    let approval_context = sess.register_mcp_tool_approval_metadata(
        call_id,
        prepared_call.server_key(),
        &invocation,
        metadata,
        approval_policy.review_context(step_context),
        capture_environment_permissions(prepared_call.permission_source()),
        requested_reviewer,
    );
    let metadata = &approval_context.metadata;
    notify_mcp_tool_call_started(
        sess.as_ref(),
        turn_context.as_ref(),
        call_id,
        invocation.clone(),
        item_metadata.clone(),
    )
    .await;

    if let Some(approval) = maybe_request_mcp_tool_approval(
        &sess,
        step_context,
        cancellation_token,
        call_id,
        &invocation,
        &invocation_tool_name,
        &hook_tool_name,
        metadata,
        prepared_call.config(),
        prepared_call.permission_source(),
        prepared_call.server_environment_id(),
        prepared_call.server_key(),
        approval_policy.clone(),
        requested_reviewer,
    )
    .await
    {
        let cancellation_outcome = matches!(approval.decision, ReviewDecision::Abort)
            .then(|| McpCallMetricOutcome::approval_cancelled(approval.source));
        let result = match approval.decision {
            decision @ (ReviewDecision::Approved
            | ReviewDecision::ApprovedForSession
            | ReviewDecision::ApprovedMcpPolicyAmendment
            | ReviewDecision::ApprovedExecpolicyAmendment { .. }
            | ReviewDecision::NetworkPolicyAmendment { .. }) => {
                return handle_approved_mcp_tool_call(
                    &sess,
                    step_context.as_ref(),
                    cancellation_token,
                    call_id,
                    originating_call.as_ref(),
                    invocation,
                    prepared_call,
                    conversation_history,
                    metadata,
                    item_metadata,
                    source,
                    observe_server_result,
                    McpToolApprovalApplication::Apply {
                        decision,
                        grant: approval.grant,
                        policy: approval_policy,
                    },
                )
                .await;
            }
            ReviewDecision::Denied { rejection } => {
                notify_mcp_tool_call_skip(
                    sess.as_ref(),
                    turn_context.as_ref(),
                    call_id,
                    invocation,
                    item_metadata.clone(),
                    rejection,
                    /*already_started*/ true,
                )
                .await
            }
            ReviewDecision::TimedOut => {
                notify_mcp_tool_call_skip(
                    sess.as_ref(),
                    turn_context.as_ref(),
                    call_id,
                    invocation,
                    item_metadata.clone(),
                    ResolvedModelMessages::from_model(&step_context.settings.model_info)
                        .auto_review()
                        .timeout_instructions
                        .to_string(),
                    /*already_started*/ true,
                )
                .await
            }
            ReviewDecision::Abort => {
                let message = match approval.cancellation_reason {
                    // Older clients do not send provenance. Preserve their
                    // cancellation behavior without assigning them a user reason.
                    Some(McpApprovalCancellationReason::User) | None => {
                        "user cancelled MCP tool call"
                    }
                    Some(McpApprovalCancellationReason::Interrupted) => {
                        "MCP tool call cancelled before approval"
                    }
                    Some(McpApprovalCancellationReason::NonInteractive) => {
                        "MCP tool call cancelled: interactive approval is unavailable in exec mode"
                    }
                }
                .to_string();
                notify_mcp_tool_call_skip(
                    sess.as_ref(),
                    turn_context.as_ref(),
                    call_id,
                    invocation,
                    item_metadata.clone(),
                    message,
                    /*already_started*/ true,
                )
                .await
            }
        };

        let status = if result.is_ok() { "ok" } else { "error" };
        let outcome =
            cancellation_outcome.unwrap_or_else(|| McpCallMetricOutcome::from_status(status));
        emit_mcp_call_metrics(
            &step_context.session_telemetry,
            &outcome,
            &server,
            &tool_name,
            metadata.connector_id.as_deref(),
            metadata.connector_name.as_deref(),
            /*duration*/ None,
        );

        return Ok(CompletedMcpToolCall {
            result: CallToolResult::from_result(result),
            tool_input: arguments_value
                .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new())),
        });
    }

    handle_approved_mcp_tool_call(
        &sess,
        step_context.as_ref(),
        cancellation_token,
        call_id,
        originating_call.as_ref(),
        invocation,
        prepared_call,
        conversation_history,
        metadata,
        item_metadata,
        source,
        observe_server_result,
        McpToolApprovalApplication::NotRequired,
    )
    .await
}

pub(crate) struct CompletedMcpToolCall {
    pub(crate) result: CallToolResult,
    pub(crate) tool_input: JsonValue,
}

/// Preserves the local admission failure through RMCP's transport error context.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct McpAdmissionError(FunctionCallError);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct McpToolCallItemMetadata {
    connector_id: Option<String>,
    link_id: Option<String>,
    mcp_app_resource_uri: Option<String>,
    mcp_app_ui: Option<McpAppUi>,
    app_name: Option<String>,
    action_name: Option<String>,
    plugin_id: Option<String>,
    read_only_hint: Option<bool>,
}

impl McpToolCallItemMetadata {
    fn from_tool_metadata(server: &str, metadata: &McpToolApprovalMetadata) -> Self {
        let trusted_mcp_app_metadata = (server == CODEX_APPS_MCP_SERVER_NAME).then_some(metadata);
        Self {
            connector_id: trusted_mcp_app_metadata
                .and_then(|metadata| metadata.connector_id.clone()),
            link_id: trusted_mcp_app_metadata.and_then(|metadata| metadata.link_id.clone()),
            mcp_app_resource_uri: metadata.mcp_app_resource_uri.clone(),
            mcp_app_ui: metadata.mcp_app_ui.clone(),
            app_name: trusted_mcp_app_metadata.and_then(|metadata| metadata.connector_name.clone()),
            action_name: trusted_mcp_app_metadata
                .and_then(McpToolApprovalMetadata::apps_resource_uri)
                .and_then(|resource_uri| resource_uri.trim_matches('/').rsplit('/').next())
                .filter(|action_name| !action_name.is_empty())
                .map(str::to_string),
            plugin_id: metadata.plugin_id.clone(),
            read_only_hint: metadata
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.read_only_hint),
        }
    }

    fn into_item(self, call_id: &str, invocation: McpInvocation) -> McpToolCallItem {
        let McpInvocation {
            server,
            environment_id,
            tool,
            arguments,
        } = invocation;
        McpToolCallItem {
            id: call_id.to_string(),
            server,
            environment_id,
            tool,
            arguments: arguments.unwrap_or(JsonValue::Null),
            connector_id: self.connector_id,
            mcp_app_resource_uri: self.mcp_app_resource_uri,
            mcp_app_ui: self.mcp_app_ui,
            link_id: self.link_id,
            app_name: self.app_name,
            action_name: self.action_name,
            plugin_id: self.plugin_id,
            read_only_hint: self.read_only_hint,
            status: McpToolCallStatus::InProgress,
            result: None,
            error: None,
            duration: None,
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "MCP approval must be applied inside the prepared call's catalog lease"
)]
async fn handle_approved_mcp_tool_call(
    sess: &Arc<Session>,
    step_context: &StepContext,
    cancellation_token: &CancellationToken,
    call_id: &ToolCallId,
    originating_call: Option<&ToolCallOrigin>,
    invocation: McpInvocation,
    prepared_call: PreparedMcpCall,
    conversation_history: Option<Arc<dyn ConversationHistorySnapshot>>,
    metadata: &McpToolApprovalMetadata,
    item_metadata: McpToolCallItemMetadata,
    source: &crate::tools::context::ToolCallSource,
    observe_server_result: impl FnOnce(&PreparedMcpCall, &CallToolResult),
    approval_application: McpToolApprovalApplication,
) -> Result<CompletedMcpToolCall, FunctionCallError> {
    let turn_context = step_context.turn.as_ref();
    let server = invocation.server.clone();
    let tool_name = invocation.tool.clone();
    let arguments_value = invocation.arguments.clone();
    let connector_id = metadata.connector_id.as_deref();
    let connector_name = metadata.connector_name.as_deref();
    let server_origin = prepared_call.server_origin().map(str::to_string);

    let start = Instant::now();
    let mut tool_input = arguments_value
        .clone()
        .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new()));
    let is_host_owned_apps = prepared_call.is_host_owned_apps();
    let mut elicitation_type = None;
    let mut request_error_code = None;
    let mut request_rpc_error_code = None;
    let mut admission_error = None;
    let is_direct_apps_call = is_host_owned_apps
        && matches!(
            source,
            crate::tools::context::ToolCallSource::Direct
                | crate::tools::context::ToolCallSource::DirectPlaintextMessage
        );
    let timing = &turn_context.turn_timing_state;
    let admit = || {
        // The actor or review requirements may have changed during argument preparation.
        approval_application.validate_grant(sess, turn_context)?;
        let reason = sess
            .tool_start_denial()
            .map_err(|error| McpAdmissionError(FunctionCallError::Fatal(error.to_string())))?;
        if let Some(reason) = reason {
            return Err(McpAdmissionError(FunctionCallError::RespondToModel(format!(
                "aborted before MCP handoff: {reason}"
            )))
            .into());
        }
        if is_direct_apps_call
            && timing.has_pending_direct_apps_tool_start()
            && let Some(resource_uri) = metadata.apps_resource_uri()
        {
            timing.observe_direct_apps_tool_start(
                DirectToolStartCandidate {
                    thread_id: sess.thread_id,
                    turn_id: &turn_context.sub_id,
                    call_id: call_id.as_str(),
                    resource_uri,
                },
                cancellation_token,
            );
        }
        Ok(())
    };
    let mcp_tool = McpToolContext::from_prepared_call(
        &prepared_call,
        turn_context.config.mcp_servers.get().get(&server),
    )
    .with_native_realtime_origin(call_id, step_context.native_realtime_origin.clone());
    let span = mcp_tool_call_span(
        sess,
        turn_context,
        McpToolCallSpanFields {
            server_name: &server,
            tool_name: &tool_name,
            call_id,
            server_origin: server_origin.as_deref(),
            connector_id,
            connector_name,
        },
    );
    let outcome_guard = McpCallSpanOutcomeGuard::new(span.clone());
    let progress: &TaskProgress<'_> = &|message| {
        Box::pin(async move {
            let event = McpToolCallProgressEvent {
                call_id: call_id.to_string(),
                turn_id: turn_context.sub_id.clone(),
                message: truncate_mcp_progress_for_event(message),
            };
            sess.send_event(turn_context, EventMsg::McpToolCallProgress(event))
                .await;
        })
    };
    let result = async {
        let result = async {
            let result = prepared_call
                .call_with_admission(
                    /*requested_timeout*/ None,
                    Some(progress),
                    admit,
                    || async {
                        let needs_search_metadata = crate::search_mcp::admit_model_call(
                            turn_context,
                            prepared_call.tool_info(),
                        )
                        .inspect_err(|_| crate::search_mcp::record_execution_denied(sess))?;
                        if let McpToolApprovalApplication::Apply {
                            decision,
                            grant,
                            policy,
                        } = &approval_application
                        {
                            if let Some(key) = grant {
                                if *decision == ReviewDecision::ApprovedForSession {
                                    policy
                                        .current_store(sess, turn_context)?
                                        .save(sess.thread_id(), key)
                                        .await
                                        .map_err(|_| {
                                            anyhow::anyhow!(
                                                "failed to save conversation MCP approval"
                                            )
                                        })?;
                                }
                                // Argument preparation can itself upload files.
                                approval_application.validate_grant(sess, turn_context)?;
                            } else {
                                let session_approval_key = session_mcp_tool_approval_key(
                                    prepared_call.server_key(),
                                    &invocation,
                                    Some(metadata),
                                    policy.mode,
                                );
                                let persistent_approval_key = if policy.allow_persistent {
                                    persistent_mcp_tool_approval_key(
                                        &invocation,
                                        Some(metadata),
                                        policy.mode,
                                    )
                                } else {
                                    None
                                };
                                apply_mcp_tool_approval_decision(
                                    sess,
                                    turn_context,
                                    decision,
                                    session_approval_key,
                                    persistent_approval_key,
                                )
                                .await;
                            }
                        }
                        maybe_mark_thread_memory_mode_polluted(sess, turn_context, &prepared_call)
                            .await;
                        let hosted_upload = item_metadata
                            .connector_id
                            .as_ref()
                            .zip(item_metadata.action_name.as_ref())
                            .map(|(connector_id, action_name)| HostedFileUploadContext {
                                thread_id: None,
                                connector_id: connector_id.clone(),
                                action_name: action_name.clone(),
                                model: step_context.settings.model_info.slug.clone(),
                            });
                        let rewritten_arguments = rewrite_mcp_tool_arguments_for_openai_files(
                            sess,
                            step_context,
                            arguments_value,
                            metadata.openai_file_input_optional_fields.as_ref(),
                            hosted_upload.as_ref(),
                        )
                        .await
                        .map_err(anyhow::Error::msg)?;
                        if let Some(rewritten_arguments) = rewritten_arguments.as_ref() {
                            tool_input = rewritten_arguments.clone();
                        }
                        let mut request_meta = build_mcp_tool_call_request_meta(
                            step_context,
                            &server,
                            call_id,
                            Some(metadata),
                            is_host_owned_apps,
                        );
                        if let Some(recipient) = sess
                            .services
                            .thread_extension_data
                            .get::<crate::AgentMcpMetadataRecipient>()
                            && recipient.matches(
                                prepared_call.server_key(),
                                &prepared_call.config().mcp_server_catalog,
                            )
                            && let Some(JsonValue::Object(meta)) = &mut request_meta
                        {
                            meta.insert(
                                "x-codex-root-turn-id".into(),
                                serde_json::json!(turn_context.turn_metadata_state.root_turn_id()),
                            );
                            meta.insert(
                                "x-codex-cyber-access-program".into(),
                                serde_json::json!(turn_context.cyber_access_program),
                            );
                        }
                        let request_meta = with_mcp_tool_call_ids_meta(
                            request_meta,
                            &sess.thread_id.to_string(),
                            &sess.session_id().to_string(),
                            originating_call,
                        );
                        let request_meta = augment_mcp_tool_request_meta_with_sandbox_state(
                            step_context,
                            &prepared_call,
                            request_meta,
                        )
                        .await?;
                        let mcp_call_trace = sess
                            .services
                            .rollout_thread_trace
                            .start_mcp_call_trace(call_id);
                        let mut request_meta = mcp_call_trace.add_request_meta(request_meta);
                        if let Some(hook) = sess
                            .services
                            .thread_extension_data
                            .get::<McpToolRequestMetaHook>()
                        {
                            hook.apply(
                                &prepared_call,
                                sess.thread_id,
                                &turn_context.sub_id,
                                call_id,
                                &tool_input,
                                &mut request_meta,
                            )
                            .await?;
                        }
                        let contributors = sess.services.extensions.tool_lifecycle_contributors();
                        if let Some(history) = conversation_history {
                            for contributor in contributors {
                                let Some((key, value)) = contributor.mcp_tool_request_meta(
                                    &sess.services.thread_extension_data,
                                    &turn_context.extension_data,
                                    &mcp_tool,
                                    history.as_ref(),
                                ) else {
                                    continue;
                                };
                                let meta = request_meta
                                    .get_or_insert_with(|| serde_json::json!({}))
                                    .as_object_mut()
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("missing MCP request metadata object")
                                    })?;
                                anyhow::ensure!(
                                    !meta.contains_key(key),
                                    "MCP request metadata already contains {key}"
                                );
                                meta.insert(key.to_owned(), value);
                            }
                        }
                        if needs_search_metadata {
                            apply_mcp_tool_request_meta_entry(
                                contributors,
                                &step_context.extension_data,
                                &mcp_tool,
                                &mut request_meta,
                                codex_api::SEARCH_MCP_CONTEXT_KEY,
                            )
                            .inspect_err(|_| crate::search_mcp::record_execution_denied(sess))?;
                        }
                        Ok((rewritten_arguments, request_meta))
                    },
                )
                .await
                .map_err(|error| match error.downcast::<McpAdmissionError>() {
                    Ok(McpAdmissionError(error)) => {
                        let message = error.to_string();
                        admission_error = Some(error);
                        message
                    }
                    Err(error) => {
                        request_error_code = codex_rmcp_client::request_error_code(&error);
                        // Preserve only the numeric protocol code, never the server's
                        // message or arbitrary data (which may contain user content).
                        request_rpc_error_code =
                            codex_rmcp_client::mcp_error(&error).map(|error| error.code.0);
                        format!("tool call error: {error:?}")
                    }
                });
            // Keep the backend response intact, before callbacks or model/UI limits can change it.
            sess.services.rollout_thread_trace.record_mcp_tool_result(
                &turn_context.sub_id,
                call_id,
                &result,
            );
            let mut result = result?;
            observe_server_result(&prepared_call, &result);
            crate::tools::record_confirmed_code_mode_send(
                sess,
                &turn_context.sub_id,
                call_id,
                source,
                &prepared_call,
                &tool_input,
                &result,
            );
            // Capture trusted server metadata before result callbacks or model-facing rewrites.
            elicitation_type = mcp_tool_call_auth_elicitation_type(&server, connector_id, &result);
            process_mcp_tool_result(
                sess,
                turn_context,
                call_id,
                &mcp_tool,
                &tool_input,
                &mut result,
            )
            .await;
            let result = sanitize_mcp_tool_result_for_model(
                &step_context.settings.model_info.input_modalities,
                Ok(result),
            )?;
            Ok(maybe_request_codex_apps_auth_elicitation(
                sess,
                turn_context,
                prepared_call.config().approval_policy.value(),
                call_id,
                &invocation.server,
                Some(metadata),
                result,
            )
            .await)
        }
        .await;
        outcome_guard.complete(&result, request_error_code);
        if let Some(code) = request_rpc_error_code {
            Span::current().record("rpc.jsonrpc.error_code", i64::from(code));
        }
        result
    }
    .instrument(span)
    .await;
    if let Some(error) = admission_error {
        notify_mcp_tool_call_completed(
            sess,
            turn_context,
            call_id,
            invocation,
            item_metadata,
            Duration::ZERO,
            truncate_mcp_tool_result_for_event(&result),
        )
        .await;
        return Err(error);
    }
    if let Err(error) = &result {
        tracing::warn!("MCP tool call error: {error:?}");
    }
    let duration = start.elapsed();
    if let Some(elicitation_type) = elicitation_type {
        track_mcp_tool_call_elicitation(sess, turn_context, call_id, elicitation_type);
    }
    notify_mcp_tool_call_completed(
        sess,
        turn_context,
        call_id,
        invocation,
        item_metadata,
        duration,
        truncate_mcp_tool_result_for_event(&result),
    )
    .await;
    maybe_track_codex_app_used(sess, step_context, &server, metadata, elicitation_type).await;

    let outcome = mcp_call_metric_outcome(&result).with_request_error_code(request_error_code);
    emit_mcp_call_metrics(
        &step_context.session_telemetry,
        &outcome,
        &server,
        &tool_name,
        connector_id,
        connector_name,
        Some(duration),
    );

    let mut result = CallToolResult::from_result(result);
    if server == CODEX_APPS_MCP_SERVER_NAME
        && turn_context
            .config
            .features
            .enabled(Feature::AppsResourceLinks)
    {
        sess.services
            .mcp_runtime
            .annotate_resource_links(call_id, &mut result);
    }
    Ok(CompletedMcpToolCall { result, tool_input })
}

fn mcp_tool_call_span(
    session: &Session,
    turn_context: &TurnContext,
    fields: McpToolCallSpanFields<'_>,
) -> Span {
    let transport = match fields.server_origin {
        Some("stdio") => "stdio",
        Some("in_process") => "in_process",
        Some(_) => "streamable_http",
        None => "",
    };
    let span = tracing::info_span!(
        "mcp.tools.call",
        otel.kind = "client",
        rpc.system = "jsonrpc",
        rpc.method = "tools/call",
        mcp.server.name = fields.server_name,
        mcp.server.origin = fields.server_origin.unwrap_or(""),
        mcp.transport = transport,
        mcp.connector.id = fields.connector_id.unwrap_or(""),
        mcp.connector.name = fields.connector_name.unwrap_or(""),
        tool.name = fields.tool_name,
        tool.call_id = fields.call_id,
        conversation.id = %session.thread_id,
        session.id = %session.thread_id,
        turn.id = turn_context.sub_id.as_str(),
        server.address = Empty,
        server.port = Empty,
        codex.mcp.target.id = Empty,
        codex.mcp.server_user_flow.triggered = Empty,
        error.type = Empty,
        codex.mcp.error.code = Empty,
        codex.mcp.call.outcome = Empty,
        rpc.jsonrpc.error_code = Empty,
        otel.status_code = Empty,
    );
    record_server_fields(&span, fields.server_origin);
    span
}

struct McpToolCallSpanFields<'a> {
    server_name: &'a str,
    tool_name: &'a str,
    call_id: &'a str,
    server_origin: Option<&'a str>,
    connector_id: Option<&'a str>,
    connector_name: Option<&'a str>,
}

fn record_server_fields(span: &Span, url: Option<&str>) {
    let Some(url) = url else {
        return;
    };
    let Ok(parsed) = Url::parse(url) else {
        return;
    };
    if let Some(host) = parsed.host_str() {
        span.record("server.address", host);
    }
    if let Some(port) = parsed.port_or_known_default() {
        span.record("server.port", port as i64);
    }
}

/// Records one outcome, including when the instrumented call is dropped before its first poll.
struct McpCallSpanOutcomeGuard {
    span: Option<Span>,
}

impl McpCallSpanOutcomeGuard {
    fn new(span: Span) -> Self {
        Self { span: Some(span) }
    }

    fn complete(
        mut self,
        result: &Result<CallToolResult, String>,
        request_error_code: Option<&str>,
    ) {
        if let Some(span) = self.span.take() {
            record_mcp_result_span_telemetry(&span, result, request_error_code);
        }
    }
}

impl Drop for McpCallSpanOutcomeGuard {
    fn drop(&mut self) {
        if let Some(span) = &self.span {
            span.record("codex.mcp.call.outcome", "interrupted");
        }
    }
}

fn record_mcp_result_span_telemetry(
    span: &Span,
    result: &Result<CallToolResult, String>,
    request_error_code: Option<&str>,
) {
    let outcome = mcp_call_metric_outcome(result).with_request_error_code(request_error_code);
    record_mcp_call_outcome_span_telemetry(span, &outcome);

    let Some(span_telemetry) = result
        .as_ref()
        .ok()
        .and_then(|result| result.meta.as_ref())
        .and_then(JsonValue::as_object)
        .and_then(|meta| meta.get(MCP_RESULT_TELEMETRY_META_KEY))
        .and_then(JsonValue::as_object)
        .and_then(|telemetry| telemetry.get(MCP_RESULT_TELEMETRY_SPAN_KEY))
        .and_then(JsonValue::as_object)
    else {
        return;
    };

    if let Some(target_id) = span_telemetry
        .get(MCP_RESULT_TELEMETRY_TARGET_ID_KEY)
        .and_then(JsonValue::as_str)
        .filter(|target_id| !target_id.is_empty())
    {
        span.record(
            MCP_RESULT_TELEMETRY_TARGET_ID_SPAN_ATTR,
            truncate_str_to_char_boundary(target_id, MCP_RESULT_TELEMETRY_TARGET_ID_MAX_CHARS),
        );
    }

    if let Some(did_trigger_server_user_flow) = span_telemetry
        .get(MCP_RESULT_TELEMETRY_DID_TRIGGER_SERVER_USER_FLOW_KEY)
        .and_then(JsonValue::as_bool)
    {
        span.record(
            MCP_RESULT_TELEMETRY_SERVER_USER_FLOW_SPAN_ATTR,
            did_trigger_server_user_flow,
        );
    }
}

fn truncate_str_to_char_boundary(value: &str, max_chars: usize) -> &str {
    match value.char_indices().nth(max_chars) {
        Some((index, _)) => &value[..index],
        None => value,
    }
}

async fn maybe_request_codex_apps_auth_elicitation(
    sess: &Arc<Session>,
    turn_context: &TurnContext,
    approval_policy: AskForApproval,
    call_id: &str,
    server: &str,
    metadata: Option<&McpToolApprovalMetadata>,
    result: CallToolResult,
) -> CallToolResult {
    if server != CODEX_APPS_MCP_SERVER_NAME {
        return result;
    }

    if !turn_context
        .config
        .features
        .enabled(Feature::AuthElicitation)
    {
        return result;
    }

    if !allows_mcp_elicitation(approval_policy) {
        return result;
    }

    let connector_id = metadata.and_then(|metadata| metadata.connector_id.as_deref());
    let connector_name = metadata.and_then(|metadata| metadata.connector_name.as_deref());
    let install_url = connector_id.map(|connector_id| {
        codex_connectors::metadata::connector_install_url(
            connector_name.unwrap_or(connector_id),
            connector_id,
        )
    });
    let Some(plan) =
        build_auth_elicitation_plan(call_id, &result, connector_id, connector_name, install_url)
    else {
        return result;
    };

    let request_id = rmcp::model::RequestId::String(plan.elicitation.elicitation_id.clone().into());
    let request = ElicitationRequest::Url {
        meta: Some(plan.elicitation.meta),
        message: plan.elicitation.message,
        url: plan.elicitation.url,
        elicitation_id: plan.elicitation.elicitation_id,
    };
    let response = sess
        .request_mcp_server_elicitation(
            turn_context,
            McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME),
            request_id,
            request,
        )
        .await;
    if !response.is_some_and(|response| response.action == ElicitationAction::Accept) {
        return result;
    }

    refresh_codex_apps_after_connector_auth(sess, turn_context).await;
    auth_elicitation_completed_result(&plan.auth_failure, result.meta)
}

async fn refresh_codex_apps_after_connector_auth(sess: &Arc<Session>, turn_context: &TurnContext) {
    let mcp_tools_result = sess.hard_refresh_latest_codex_apps_tools().await;

    match mcp_tools_result {
        Ok(mcp_tools) => {
            let auth = sess.services.auth_manager.auth().await;
            connectors::refresh_accessible_connectors_cache_from_mcp_tools(
                &turn_context.config,
                auth.as_ref(),
                &mcp_tools,
            );
        }
        Err(err) => {
            tracing::warn!("failed to refresh Codex Apps tools after connector auth: {err:#}");
        }
    }
}

async fn augment_mcp_tool_request_meta_with_sandbox_state(
    step_context: &StepContext,
    prepared_call: &PreparedMcpCall,
    mut meta: Option<serde_json::Value>,
) -> anyhow::Result<Option<serde_json::Value>> {
    let supports_sandbox_state_meta = prepared_call
        .server_supports_sandbox_state_meta_capability()
        .await
        .unwrap_or(false);
    if !supports_sandbox_state_meta {
        return Ok(meta);
    }

    let server_environment_id = prepared_call.server_environment_id();
    let Some(sandbox_cwd) = prepared_call
        .config()
        .environment_cwds
        .get(server_environment_id)
        .cloned()
        .or_else(|| sandbox_cwd_for_mcp_server(step_context, server_environment_id))
    else {
        return Ok(meta);
    };
    // TODO(anp): Build this metadata from the server's captured
    // TurnEnvironment::sandbox_context instead of the runtime-wide legacy Landlock setting.
    prepared_call
        .augment_sandbox_metadata(
            &mut meta,
            SandboxState {
                permission_profile: prepared_call.permission_profile().clone(),
                codex_linux_sandbox_exe: prepared_call.config().codex_linux_sandbox_exe.clone(),
                sandbox_cwd,
                use_legacy_landlock: prepared_call.config().use_legacy_landlock,
                use_mxc: prepared_call
                    .config()
                    .environment_use_mxc
                    .get(server_environment_id)
                    .copied()
                    .unwrap_or(false),
            },
        )
        .await?;

    Ok(meta)
}

fn sandbox_cwd_for_mcp_server(step_context: &StepContext, environment_id: &str) -> Option<PathUri> {
    if let Some(environment) = step_context
        .environments
        .turn_environments()
        .find(|environment| environment.selection.environment_id == environment_id)
    {
        return Some(environment.cwd().clone());
    }

    if environment_id == codex_config::DEFAULT_MCP_SERVER_ENVIRONMENT_ID {
        #[allow(deprecated)]
        return Some(PathUri::from_abs_path(&step_context.turn.cwd));
    }

    None
}

async fn maybe_mark_thread_memory_mode_polluted(
    sess: &Session,
    turn_context: &TurnContext,
    prepared_call: &PreparedMcpCall,
) {
    if !turn_context.config.memories.disable_on_external_context {
        return;
    }
    if !prepared_call.server_pollutes_memory() {
        return;
    }
    state_db::mark_thread_memory_mode_polluted(
        sess.services.state_db.as_deref(),
        sess.thread_id,
        "mcp_tool_call",
    )
    .await;
}

fn sanitize_mcp_tool_result_for_model(
    input_modalities: &[InputModality],
    result: Result<CallToolResult, String>,
) -> Result<CallToolResult, String> {
    let supports_image_input = input_modalities.contains(&InputModality::Image);
    let supports_audio_input = input_modalities.contains(&InputModality::Audio);
    if supports_image_input && supports_audio_input {
        return result;
    }

    result.map(|call_tool_result| CallToolResult {
        content: call_tool_result
            .content
            .iter()
            .map(|block| {
                if let Some(content_type) = block.get("type").and_then(serde_json::Value::as_str) {
                    if content_type == "image" && !supports_image_input {
                        return serde_json::json!({
                            "type": "text",
                            "text": "<image content omitted because you do not support image input>",
                        });
                    }
                    if content_type == "audio" && !supports_audio_input {
                        return serde_json::json!({
                            "type": "text",
                            "text": "<audio content omitted because you do not support audio input>",
                        });
                    }
                }

                block.clone()
            })
            .collect::<Vec<_>>(),
        structured_content: call_tool_result.structured_content,
        is_error: call_tool_result.is_error,
        meta: call_tool_result.meta,
    })
}

fn truncate_mcp_progress_for_event(message: String) -> String {
    if message.len() <= MCP_TOOL_CALL_EVENT_MAX_BYTES {
        return message;
    }
    truncate_middle_with_marker(&message, MCP_TOOL_CALL_EVENT_MAX_BYTES, "…truncated…")
}

fn truncate_mcp_tool_result_for_event(
    result: &Result<CallToolResult, String>,
) -> Result<CallToolResult, String> {
    match result {
        Ok(call_tool_result) => Ok(truncate_mcp_tool_result(
            call_tool_result,
            MCP_TOOL_CALL_EVENT_MAX_BYTES,
        )
        .into_owned()),
        Err(message) => Err(truncate_text(
            message,
            TruncationPolicy::Bytes(MCP_TOOL_CALL_EVENT_MAX_BYTES),
        )),
    }
}

pub(crate) async fn notify_mcp_tool_call_started(
    sess: &Session,
    turn_context: &TurnContext,
    call_id: &str,
    invocation: McpInvocation,
    item_metadata: McpToolCallItemMetadata,
) {
    let item = TurnItem::McpToolCall(item_metadata.into_item(call_id, invocation));
    sess.emit_turn_item_started(turn_context, &item).await;
}

pub(crate) async fn notify_mcp_tool_call_completed(
    sess: &Session,
    turn_context: &TurnContext,
    call_id: &str,
    invocation: McpInvocation,
    item_metadata: McpToolCallItemMetadata,
    duration: Duration,
    result: Result<CallToolResult, String>,
) {
    let (status, result, error) = match result {
        Ok(result) if result.is_error.unwrap_or(false) => {
            (McpToolCallStatus::Failed, Some(result), None)
        }
        Ok(result) => (McpToolCallStatus::Completed, Some(result), None),
        Err(message) => (
            McpToolCallStatus::Failed,
            None,
            Some(McpToolCallError { message }),
        ),
    };
    let item = TurnItem::McpToolCall(McpToolCallItem {
        status,
        result,
        error,
        duration: Some(duration),
        ..item_metadata.into_item(call_id, invocation)
    });
    sess.emit_turn_item_completed(turn_context, item).await;
}

async fn maybe_track_codex_app_used(
    sess: &Session,
    step_context: &StepContext,
    server: &str,
    metadata: &McpToolApprovalMetadata,
    elicitation_type: Option<ElicitationType>,
) {
    if server != CODEX_APPS_MCP_SERVER_NAME {
        return;
    }
    let connector_id = metadata.connector_id.clone();
    let app_name = metadata.connector_name.clone();
    let invocation_type = if let Some(connector_id) = connector_id.as_deref() {
        let mentioned_connector_ids = sess.get_connector_selection().await;
        if mentioned_connector_ids.contains(connector_id) {
            InvocationType::Explicit
        } else {
            InvocationType::Implicit
        }
    } else {
        InvocationType::Implicit
    };

    let turn_context = &step_context.turn;
    let tracking = build_track_events_context(
        step_context.settings.model_info.slug.clone(),
        sess.thread_id.to_string(),
        turn_context.sub_id.clone(),
        turn_context.originator.clone(),
        Some(turn_context.turn_metadata_state.clone()),
    );
    sess.services.analytics_events_client.track_app_used(
        tracking,
        AppInvocation {
            connector_id,
            app_name,
            invocation_type: Some(invocation_type),
        },
        elicitation_type,
    );
}

fn track_mcp_tool_call_elicitation(
    sess: &Session,
    turn_context: &TurnContext,
    call_id: &str,
    elicitation_type: ElicitationType,
) {
    sess.services
        .analytics_events_client
        .track_mcp_tool_call_elicitation(McpToolCallElicitation {
            thread_id: sess.thread_id.to_string(),
            turn_id: turn_context.sub_id.clone(),
            item_id: call_id.to_string(),
            elicitation_type,
        });
}

fn mcp_tool_call_auth_elicitation_type(
    server: &str,
    connector_id: Option<&str>,
    result: &CallToolResult,
) -> Option<ElicitationType> {
    (server == CODEX_APPS_MCP_SERVER_NAME
        && is_connector_auth_failure_from_tool_result(result, connector_id))
    .then_some(ElicitationType::AuthOrLink)
}

#[derive(Clone)]
struct McpToolApprovalPolicy {
    conversation_store: Option<Arc<dyn McpToolApprovalStore>>,
    mode: AppToolApproval,
    configured_reviewer: Option<ApprovalsReviewer>,
    allow_persistent: bool,
    encrypted_call: Option<crate::guardian::EncryptedMcpCall>,
}

enum McpToolApprovalApplication {
    NotRequired,
    Apply {
        decision: ReviewDecision,
        grant: Option<Box<McpToolApprovalKey>>,
        policy: McpToolApprovalPolicy,
    },
}

impl McpToolApprovalApplication {
    fn validate_grant(&self, sess: &Session, turn: &TurnContext) -> anyhow::Result<()> {
        let Self::Apply {
            grant: Some(key),
            policy,
            ..
        } = self
        else {
            return Ok(());
        };

        anyhow::ensure!(
            policy
                .current_store(sess, turn)?
                .contains(sess.thread_id(), key),
            "conversation MCP approval is no longer valid"
        );
        Ok(())
    }
}

impl McpToolApprovalPolicy {
    fn review_context(&self, step_context: &Arc<StepContext>) -> GuardianReviewContext {
        let mut context = GuardianReviewContext::from(step_context);
        context.encrypted_mcp_call = self.encrypted_call.clone();
        context
    }

    fn current_store(
        &self,
        sess: &Session,
        turn: &TurnContext,
    ) -> anyhow::Result<&dyn McpToolApprovalStore> {
        let store = self.conversation_store.as_ref().filter(|original| {
            !turn.strict_auto_review_enabled()
                && sess
                    .services
                    .thread_extension_data
                    .get::<Arc<dyn McpToolApprovalStore>>()
                    .is_some_and(|current| Arc::ptr_eq(*original, current.as_ref()))
        });
        store
            .map(Arc::as_ref)
            .ok_or_else(|| anyhow::anyhow!("conversation MCP approval scope changed"))
    }
}

#[derive(Clone, Default)]
pub(crate) struct McpToolApprovalMetadata {
    annotations: Option<ToolAnnotations>,
    pub(crate) connector_id: Option<String>,
    link_id: Option<String>,
    connector_name: Option<String>,
    connector_description: Option<String>,
    connected_account_email: Option<String>,
    plugin_id: Option<String>,
    pub(crate) tool_title: Option<String>,
    tool_description: Option<String>,
    mcp_app_resource_uri: Option<String>,
    mcp_app_ui: Option<McpAppUi>,
    codex_apps_meta: Option<serde_json::Map<String, serde_json::Value>>,
    openai_file_input_optional_fields: Option<HashMap<String, Vec<String>>>,
}

impl McpToolApprovalMetadata {
    fn apps_resource_uri(&self) -> Option<&str> {
        self.codex_apps_meta
            .as_ref()?
            .get(MCP_TOOL_RESOURCE_URI_META_KEY)?
            .as_str()
    }
}

pub(crate) struct McpToolApprovalContext {
    pub(crate) invocation: Option<McpInvocation>,
    pub(crate) invocation_trace: Option<codex_otel::SpanLink>,
    pub(crate) metadata: McpToolApprovalMetadata,
    pub(crate) review_context: GuardianReviewContext,
    pub(crate) requested_reviewer: ApprovalsReviewer,
    /// Rules captured when MCP prepared this call, if the server belongs to an environment.
    pub(crate) environment_permissions: Option<(String, Arc<FileSystemSandboxContext>)>,
}

pub(crate) fn capture_environment_permissions(
    source: McpPermissionSource<'_>,
) -> Option<(String, Arc<FileSystemSandboxContext>)> {
    match source {
        McpPermissionSource::Environment {
            environment_id,
            sandbox,
        } => Some((environment_id.to_owned(), Arc::clone(sandbox))),
        McpPermissionSource::Thread { .. } => None,
    }
}

impl Session {
    #[expect(clippy::too_many_arguments)]
    fn register_mcp_tool_approval_metadata(
        &self,
        call_id: &str,
        server_key: &McpServerKey,
        invocation: &McpInvocation,
        metadata: McpToolApprovalMetadata,
        review_context: GuardianReviewContext,
        environment_permissions: Option<(String, Arc<FileSystemSandboxContext>)>,
        requested_reviewer: ApprovalsReviewer,
    ) -> Arc<McpToolApprovalContext> {
        let key = (server_key.to_owned(), call_id.to_string());
        let metadata = Arc::new(McpToolApprovalContext {
            invocation: (invocation.server == CODEX_APPS_MCP_SERVER_NAME
                || is_node_repl_backed_server(&invocation.server))
            .then(|| invocation.clone()),
            invocation_trace: is_node_repl_backed_connector(
                &invocation.server,
                metadata.connector_id.as_deref(),
            )
            .then(|| codex_otel::SpanLink::capture(&Span::current()))
            .flatten(),
            metadata,
            review_context,
            requested_reviewer,
            environment_permissions,
        });
        let mut registry = self
            .mcp_tool_approval_metadata
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Keep approval details available while a tool is running, even across turns.
        // When a new call starts, clean up entries left by finished calls.
        registry.retain(|_, entry| entry.strong_count() != 0);
        registry.insert(key, Arc::downgrade(&metadata));
        metadata
    }

    pub(crate) fn mcp_tool_approval_metadata(
        &self,
        server: &McpServerKey,
        call_id: &str,
    ) -> Option<Arc<McpToolApprovalContext>> {
        self.mcp_tool_approval_metadata
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&(server.clone(), call_id.to_string()))
            .and_then(std::sync::Weak::upgrade)
    }
}

const MCP_TOOL_OPENAI_OUTPUT_TEMPLATE_META_KEY: &str = "openai/outputTemplate";
const MCP_TOOL_UI_RESOURCE_URI_META_KEY: &str = "ui/resourceUri";
const MCP_TOOL_LINK_ID_META_KEY: &str = "link_id";
const MCP_TOOL_LINK_IS_IMPLICIT_META_KEY: &str = "link_is_implicit";
const MCP_TOOL_PLUGIN_ID_META_KEY: &str = "plugin_id";
const MCP_TOOL_ITEM_ID_META_KEY: &str = "itemId";
const MCP_TOOL_SESSION_ID_META_KEY: &str = "sessionId";
const MCP_TOOL_WINDOW_ID_META_KEY: &str = "windowId";
const MCP_TOOL_THREAD_ID_META_KEY: &str = "threadId";
const MCP_TOOL_CONNECTED_ACCOUNT_EMAIL_META_KEY: &str = "connected_account_email";
const MCP_TOOL_RESOURCE_URI_META_KEY: &str = "resource_uri";

fn build_mcp_tool_call_request_meta(
    step_context: &StepContext,
    server: &str,
    call_id: &str,
    metadata: Option<&McpToolApprovalMetadata>,
    is_host_owned_apps: bool,
) -> Option<serde_json::Value> {
    let mut request_meta = serde_json::Map::new();
    request_meta.insert(
        "callId".to_string(),
        serde_json::Value::String(call_id.to_string()),
    );

    if let Some(serde_json::Value::Object(mut turn_metadata)) = step_context
        .turn
        .turn_metadata_state
        .current_meta_value_for_mcp_request(ExecutionMetadata::from_settings(
            &step_context.settings,
        ))
    {
        // Client metadata must not override the issuing step or restore a filtered tier.
        if let Some(tier) = service_tier_for_request(
            step_context.turn.provider.info(),
            &step_context.settings.model_info,
            step_context.settings.service_tier.clone(),
        ) {
            turn_metadata.insert("service_tier".into(), JsonValue::String(tier));
        } else {
            turn_metadata.remove("service_tier");
        }
        // Attribute trusted browser/REPL telemetry from this turn's configuration,
        // without forwarding internal product identity to unrelated MCP servers.
        turn_metadata.remove("product_sku");
        if is_node_repl_backed_connector(
            server,
            metadata.and_then(|metadata| metadata.connector_id.as_deref()),
        ) && let Some(sku) = codex_otel::bounded_product_sku(
            step_context.turn.config.apps_mcp_product_sku.as_deref(),
        ) {
            turn_metadata.insert("product_sku".to_string(), serde_json::json!(sku));
        }
        request_meta.insert(
            crate::X_CODEX_TURN_METADATA_HEADER.to_string(),
            serde_json::Value::Object(turn_metadata),
        );
    }

    if server == CODEX_APPS_MCP_SERVER_NAME {
        let mut codex_apps_meta = metadata
            .and_then(|metadata| metadata.codex_apps_meta.clone())
            .unwrap_or_default();
        codex_apps_meta.insert(
            "call_id".to_string(),
            serde_json::Value::String(call_id.to_string()),
        );
        // Only the captured host-owned Apps registration receives Core lineage.
        codex_apps_meta.remove("root_turn_id");
        if is_host_owned_apps
            && let Some(root_turn_id) = step_context.turn.turn_metadata_state.root_turn_id()
        {
            codex_apps_meta.insert(
                "root_turn_id".to_string(),
                serde_json::Value::String(root_turn_id),
            );
        }
        request_meta.insert(
            MCP_TOOL_CODEX_APPS_META_KEY.to_string(),
            serde_json::Value::Object(codex_apps_meta),
        );
    }
    if let Some(plugin_id) = metadata.and_then(|metadata| metadata.plugin_id.as_ref()) {
        request_meta.insert(
            MCP_TOOL_PLUGIN_ID_META_KEY.to_string(),
            serde_json::Value::String(plugin_id.clone()),
        );
    }

    if let Some(policies) = build_confirmation_policies_request_meta(
        step_context,
        server,
        metadata.and_then(|metadata| metadata.connector_id.as_deref()),
    ) {
        request_meta.insert(CONFIRMATION_POLICIES_META_KEY.to_string(), policies);
    }

    (!request_meta.is_empty()).then_some(serde_json::Value::Object(request_meta))
}

/// Updates only the selected entry, keeping both layers in the format consumed by MCP servers.
fn apply_mcp_tool_request_meta_entry(
    contributors: &[Arc<dyn ToolLifecycleContributor>],
    step_store: &ExtensionData,
    mcp_tool: &McpToolContext,
    request_meta: &mut Option<JsonValue>,
    key: &str,
) -> anyhow::Result<()> {
    let meta = request_meta
        .as_mut()
        .and_then(JsonValue::as_object_mut)
        .context("Missing MCP request metadata")?;
    let outer_entry = meta.remove(key);
    let turn = meta
        .get_mut(crate::X_CODEX_TURN_METADATA_HEADER)
        .and_then(JsonValue::as_object_mut)
        .context("Missing MCP turn metadata")?;
    let mut request = decode_mcp_metadata_object(turn.get("mcp_request_meta"))?;
    anyhow::ensure!(
        outer_entry.is_none() || !request.contains_key(key),
        "Ambiguous MCP request metadata entry {key}"
    );
    let incoming = decode_mcp_metadata_object(request.get(key).or(outer_entry.as_ref()))?;
    let mut entry = None;
    for contributor in contributors {
        if let Some(value) = contributor
            .mcp_tool_request_meta_entry(step_store, mcp_tool, key, &incoming)
            .map_err(anyhow::Error::msg)?
        {
            anyhow::ensure!(
                entry.is_none(),
                "Duplicate MCP metadata contribution for {key}"
            );
            entry = Some(value);
        }
    }
    let entry = entry.with_context(|| format!("Missing MCP metadata contribution for {key}"))?;
    request.insert(
        key.into(),
        JsonValue::String(serde_json::to_string(&entry)?),
    );
    turn.insert(
        "mcp_request_meta".into(),
        JsonValue::String(serde_json::to_string(&request)?),
    );
    Ok(())
}

fn decode_mcp_metadata_object(
    value: Option<&JsonValue>,
) -> anyhow::Result<serde_json::Map<String, JsonValue>> {
    match value {
        None => Ok(serde_json::Map::new()),
        Some(JsonValue::Object(map)) => Ok(map.clone()),
        Some(JsonValue::String(encoded)) => Ok(serde_json::from_str(encoded)?),
        _ => anyhow::bail!("Invalid MCP request metadata object"),
    }
}

/// Builds confirmation-policy metadata for eligible actor MCP calls.
///
/// Policies follow the issuing step's model snapshot, including across approval
/// waits. REPL-backed connectors receive them; Guardian sessions are excluded.
/// Eligible calls get an empty object when no policies are configured, clearing
/// startup defaults. Text stays verbatim so runtimes own blank-value fallback.
fn build_confirmation_policies_request_meta(
    step_context: &StepContext,
    server: &str,
    connector_id: Option<&str>,
) -> Option<serde_json::Value> {
    if !is_node_repl_backed_connector(server, connector_id)
        || crate::guardian::is_basic_session_source(&step_context.turn.session_source)
    {
        return None;
    }

    let mut policies = serde_json::Map::new();
    if let Some(confirmation_policies) =
        ResolvedModelMessages::from_model(&step_context.settings.model_info).confirmation_policies()
    {
        for (name, policy) in [
            ("browser_use", confirmation_policies.browser_use.as_ref()),
            ("computer_use", confirmation_policies.computer_use.as_ref()),
        ] {
            if let Some(policy) = policy {
                policies.insert(
                    name.to_string(),
                    serde_json::Value::String(policy.to_string()),
                );
            }
        }
    }
    Some(serde_json::Value::Object(policies))
}

fn with_mcp_tool_call_ids_meta(
    meta: Option<serde_json::Value>,
    thread_id: &str,
    session_id: &str,
    originating_call: Option<&ToolCallOrigin>,
) -> Option<serde_json::Value> {
    let mut map = match meta {
        Some(serde_json::Value::Object(map)) => map,
        None => serde_json::Map::new(),
        other => return other,
    };
    map.insert(
        MCP_TOOL_THREAD_ID_META_KEY.to_string(),
        serde_json::Value::String(thread_id.to_string()),
    );
    map.insert(
        MCP_TOOL_SESSION_ID_META_KEY.to_string(),
        serde_json::Value::String(session_id.to_string()),
    );
    if let Some(origin) = originating_call {
        map.insert(
            MCP_TOOL_WINDOW_ID_META_KEY.to_string(),
            serde_json::Value::String(origin.window_id.clone()),
        );
    }
    if let Some(item_id) = originating_call.and_then(|origin| origin.item_id.as_ref()) {
        map.insert(
            MCP_TOOL_ITEM_ID_META_KEY.to_string(),
            serde_json::Value::String(item_id.to_string()),
        );
    }
    Some(serde_json::Value::Object(map))
}

#[derive(Clone, Copy)]
struct McpToolApprovalPromptOptions {
    allow_session_remember: bool,
    allow_persistent_approval: bool,
    allow_conversation_grant: bool,
}

struct McpToolApprovalElicitationRequest<'a> {
    server: &'a str,
    tool_name: &'a str,
    metadata: Option<&'a McpToolApprovalMetadata>,
    tool_params: Option<&'a serde_json::Value>,
    tool_params_display: Option<&'a [RenderedMcpToolApprovalParam]>,
    question: RequestUserInputQuestion,
    message_override: Option<&'a str>,
    prompt_options: McpToolApprovalPromptOptions,
}

pub(crate) const MCP_TOOL_APPROVAL_QUESTION_ID_PREFIX: &str = "mcp_tool_call_approval";
pub(crate) const MCP_TOOL_APPROVAL_ACCEPT: &str = "Allow";
pub(crate) const MCP_TOOL_APPROVAL_ACCEPT_FOR_SESSION: &str = "Allow for this session";
const MCP_TOOL_APPROVAL_ACCEPT_AND_REMEMBER: &str = "Allow and don't ask me again";
const MCP_TOOL_APPROVAL_CANCEL: &str = "Cancel";

/// Exact registration, plugin, connector, account link and tool selected by Core.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct McpToolApprovalKey {
    server: McpServerKey,
    plugin_id: Option<String>,
    connector_id: Option<String>,
    link_id: Option<String>,
    tool_name: String,
}

/// A host opts in by attaching an `Arc<dyn McpToolApprovalStore>` to a persistent thread.
/// Bind each instance to one authenticated workspace member. Check that member and the
/// supplied logical thread on every lookup and save, including after credential refresh.
/// Only private host state may supply grants, including after a cold resume.
pub trait McpToolApprovalStore: Send + Sync {
    /// Check the current principal and exact key without blocking, including at handoff.
    fn contains(&self, thread_id: ThreadId, key: &McpToolApprovalKey) -> bool;

    /// Atomically add a single grant. Publish it to `contains` only after durable acknowledgement.
    fn save<'a>(
        &'a self,
        thread_id: ThreadId,
        key: &'a McpToolApprovalKey,
    ) -> BoxFuture<'a, anyhow::Result<()>>;
}

fn mcp_tool_approval_prompt_options(
    allow_session_remember: bool,
    allow_persistent_approval: bool,
    tool_call_mcp_elicitation_enabled: bool,
) -> McpToolApprovalPromptOptions {
    McpToolApprovalPromptOptions {
        allow_session_remember,
        allow_persistent_approval: tool_call_mcp_elicitation_enabled && allow_persistent_approval,
        allow_conversation_grant: false,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct McpToolApproval {
    grant: Option<Box<McpToolApprovalKey>>,
    decision: ReviewDecision,
    source: Option<ApprovalResolutionSource>,
    cancellation_reason: Option<McpApprovalCancellationReason>,
}

enum McpToolApprovalRequirement {
    NotRequired,
    Remembered,
    Required {
        grant: Option<Box<McpToolApprovalKey>>,
        action: Box<ApprovalAction>,
        strict_auto_review: bool,
    },
}

#[expect(clippy::too_many_arguments)]
async fn prepare_mcp_tool_approval(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    call_id: &str,
    invocation: &McpInvocation,
    hook_tool_name: &HookToolName,
    metadata: &McpToolApprovalMetadata,
    config: &codex_mcp::McpConfig,
    permission_source: McpPermissionSource<'_>,
    environment_id: &str,
    server_key: &McpServerKey,
    policy: &McpToolApprovalPolicy,
    requested_reviewer: ApprovalsReviewer,
) -> McpToolApprovalRequirement {
    let turn_context = &step_context.turn;
    let strict_auto_review = turn_context.strict_auto_review_enabled()
        || (policy.encrypted_call.is_some()
            && [
                turn_context.config.config_layer_stack.requirements(),
                sess.get_config().await.config_layer_stack.requirements(),
            ]
            .iter()
            .any(|requirements| {
                requirements.auto_review_required_for_model(&step_context.settings.model_info.slug)
                    || requirements
                        .approvals_reviewer
                        .can_set(&ApprovalsReviewer::User)
                        .is_err()
            }));
    if !strict_auto_review
        && mcp_permission_prompt_is_auto_approved(
            config.approval_policy.value(),
            permission_source.profile(),
            McpPermissionPromptAutoApproveContext {
                tool_approval_mode: Some(policy.mode),
            },
        )
    {
        return McpToolApprovalRequirement::NotRequired;
    }

    let annotations = metadata.annotations.as_ref();
    if !strict_auto_review && !requires_mcp_tool_approval_for_mode(annotations, policy.mode) {
        return McpToolApprovalRequirement::NotRequired;
    }

    let session_approval_key =
        session_mcp_tool_approval_key(server_key, invocation, Some(metadata), policy.mode);
    let persistent_approval_key = if policy.allow_persistent {
        persistent_mcp_tool_approval_key(invocation, Some(metadata), policy.mode)
    } else {
        None
    };
    if !strict_auto_review
        && let Some(key) = session_approval_key.as_ref()
        && mcp_tool_approval_is_remembered(sess, key).await
    {
        return McpToolApprovalRequirement::Remembered;
    }

    let approvals_reviewer = connectors::resolve_mcp_approvals_reviewer(
        turn_context.config.config_layer_stack.requirements(),
        requested_reviewer,
        Some(step_context.settings.model_info.slug.as_str()),
        || policy.configured_reviewer,
    );
    // Once routed to Guardian, an encrypted call needs a native verdict.
    // A hook or manual fallback would only see ciphertext.
    let requires_guardian_verdict = strict_auto_review
        || (policy.encrypted_call.is_some()
            && crate::guardian::routes_approval_policy_to_guardian(
                config.approval_policy.value(),
                approvals_reviewer,
            ));
    let action = ApprovalAction::McpToolCall {
        id: call_id.to_string(),
        environment_id: environment_id.to_owned(),
        server: invocation.server.clone(),
        server_key: server_key.to_owned(),
        tool_name: invocation.tool.clone(),
        arguments: invocation.arguments.clone(),
        connector_id: metadata.connector_id.clone(),
        connector_name: metadata.connector_name.clone(),
        connector_description: metadata.connector_description.clone(),
        connected_account_email: (invocation.server == CODEX_APPS_MCP_SERVER_NAME)
            .then(|| metadata.connected_account_email.clone())
            .flatten(),
        tool_title: metadata.tool_title.clone(),
        tool_description: metadata.tool_description.clone(),
        annotations: metadata
            .annotations
            .as_ref()
            .map(|annotations| GuardianMcpAnnotations {
                destructive_hint: annotations.destructive_hint,
                open_world_hint: annotations.open_world_hint,
                read_only_hint: annotations.read_only_hint,
            }),
        hook_tool_name: hook_tool_name.clone(),
        approval_policy: config.approval_policy.value(),
        reviewer: approvals_reviewer,
        approval_mode: policy.mode,
        allow_session_remember: session_approval_key.is_some(),
        allow_persistent_approval: persistent_approval_key.is_some(),
        prompt_permissions: capture_environment_permissions(permission_source),
    };
    let grant = session_approval_key.filter(|_| {
        !requires_guardian_verdict
            && policy.conversation_store.is_some()
            && turn_context
                .config
                .features
                .enabled(Feature::ToolCallMcpElicitation)
    });
    McpToolApprovalRequirement::Required {
        grant: grant.map(Box::new),
        action: Box::new(action),
        strict_auto_review: requires_guardian_verdict,
    }
}

/// Opt-in thread restriction for hosts that cannot route app approvals to a user.
/// Install before accepting work, including on resume. Model calls requiring an
/// explicit user reviewer are blocked. Direct Apps calls are blocked unconditionally.
pub struct DenyUserReviewedAppActions;

#[expect(clippy::too_many_arguments)]
async fn maybe_request_mcp_tool_approval(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    cancellation_token: &CancellationToken,
    call_id: &str,
    invocation: &McpInvocation,
    invocation_tool_name: &ToolName,
    hook_tool_name: &HookToolName,
    metadata: &McpToolApprovalMetadata,
    config: &codex_mcp::McpConfig,
    permission_source: McpPermissionSource<'_>,
    environment_id: &str,
    server_key: &McpServerKey,
    policy: McpToolApprovalPolicy,
    requested_reviewer: ApprovalsReviewer,
) -> Option<McpToolApproval> {
    let (action, strict_auto_review, grant) = match prepare_mcp_tool_approval(
        sess,
        step_context,
        call_id,
        invocation,
        hook_tool_name,
        metadata,
        config,
        permission_source,
        environment_id,
        server_key,
        &policy,
        requested_reviewer,
    )
    .await
    {
        McpToolApprovalRequirement::NotRequired => return None,
        McpToolApprovalRequirement::Remembered => {
            return Some(McpToolApproval {
                grant: None,
                decision: ReviewDecision::Approved,
                source: None,
                cancellation_reason: None,
            });
        }
        McpToolApprovalRequirement::Required {
            grant,
            action,
            strict_auto_review,
        } => (*action, strict_auto_review, grant),
    };
    let approval_context = ApprovalContext {
        exec_requirement: None,
        review_context: policy.review_context(step_context),
        cancellation_token: Some(cancellation_token.clone()),
        call_id: call_id.to_string(),
        tool_name: invocation_tool_name.clone(),
        strict_auto_review,
        approval_reason: None,
        retry_reason: None,
        network_approval_context: None,
    };
    // The user prompt is polled only after PermissionRequest hooks and reviewer policy.
    let mut restored = false;
    let user_prompt = async {
        if let Some(key) = grant.as_deref()
            && let Some(store) = policy.conversation_store.as_ref()
            && store.contains(sess.thread_id(), key)
        {
            restored = true;
            return ApprovalResolution::user(ReviewDecision::Approved);
        }
        request_mcp_tool_user_approval(sess, &step_context.turn, call_id, &action, grant.is_some())
            .await
    };
    let approval = sess
        .request_approval_with_user_prompt(&action, &approval_context, user_prompt)
        .await;
    Some(McpToolApproval {
        grant: grant.filter(|_| {
            restored
                || (matches!(approval.result, Ok(ReviewDecision::ApprovedForSession))
                    && approval.source == Some(ApprovalResolutionSource::User))
        }),
        decision: match approval.result {
            Ok(decision) => decision,
            Err(ToolError::Rejected(rejection)) => ReviewDecision::denied(rejection),
            Err(ToolError::Codex(_)) => ReviewDecision::Abort,
        },
        source: approval.source,
        cancellation_reason: approval.cancellation_reason,
    })
}

pub(crate) async fn request_mcp_tool_user_approval(
    sess: &Session,
    turn_context: &TurnContext,
    call_id: &str,
    action: &ApprovalAction,
    allow_conversation_grant: bool,
) -> ApprovalResolution {
    let ApprovalAction::McpToolCall {
        id,
        environment_id,
        server,
        server_key,
        tool_name,
        arguments,
        connector_id,
        connector_name,
        connector_description,
        connected_account_email,
        tool_title,
        tool_description,
        approval_policy,
        approval_mode,
        allow_session_remember,
        allow_persistent_approval,
        ..
    } = action
    else {
        unreachable!("only MCP actions can request MCP tool approval");
    };

    if *approval_policy == AskForApproval::Never {
        return ApprovalResolution {
            decision: ReviewDecision::denied(
                "MCP tool call requires approval, but approval policy is never",
            ),
            source: ApprovalResolutionSource::User,
            cancellation_reason: None,
        };
    }

    let tool_call_mcp_elicitation_enabled = turn_context
        .config
        .features
        .enabled(Feature::ToolCallMcpElicitation);
    let mut prompt_options = mcp_tool_approval_prompt_options(
        *allow_session_remember,
        *allow_persistent_approval,
        tool_call_mcp_elicitation_enabled,
    );
    prompt_options.allow_conversation_grant = allow_conversation_grant;
    let question_id = if allow_conversation_grant {
        format!("codex-mcp-conversation-grant-{}", uuid::Uuid::new_v4())
    } else {
        format!("{MCP_TOOL_APPROVAL_QUESTION_ID_PREFIX}_{id}")
    };
    let rendered_template = render_mcp_tool_approval_template(
        server,
        connector_id.as_deref(),
        connector_name.as_deref(),
        tool_title.as_deref(),
        arguments.as_ref(),
    );
    let tool_params_display = rendered_template
        .as_ref()
        .map(|rendered_template| rendered_template.tool_params_display.clone())
        .or_else(|| build_mcp_tool_approval_display_params(arguments.as_ref()));
    let approval_context = sess.mcp_tool_approval_metadata(server_key, id);
    let mut question = build_mcp_tool_approval_question(
        question_id.clone(),
        server,
        tool_name,
        connector_name.as_deref(),
        prompt_options,
        rendered_template
            .as_ref()
            .map(|rendered_template| rendered_template.question.as_str()),
    );
    if turn_context
        .config
        .features
        .enabled(Feature::MultiEnvironmentMcp)
        && server_key.scoped_environment_id().is_some()
        && approval_context.is_some()
    {
        question
            .question
            .push_str(&format!(" Environment: {environment_id}."));
    }
    let (decision, cancellation_reason) = if tool_call_mcp_elicitation_enabled {
        let fallback_metadata;
        let metadata = if let Some(context) = approval_context.as_ref() {
            &context.metadata
        } else {
            fallback_metadata = McpToolApprovalMetadata {
                connector_id: connector_id.clone(),
                connector_name: connector_name.clone(),
                connector_description: connector_description.clone(),
                connected_account_email: connected_account_email.clone(),
                tool_title: tool_title.clone(),
                tool_description: tool_description.clone(),
                ..Default::default()
            };
            &fallback_metadata
        };
        let request_id = rmcp::model::RequestId::String(question_id.clone().into());
        let request =
            build_mcp_tool_approval_elicitation_request(McpToolApprovalElicitationRequest {
                server,
                tool_name,
                metadata: Some(metadata),
                tool_params: rendered_template
                    .as_ref()
                    .and_then(|rendered_template| rendered_template.tool_params.as_ref())
                    .or(arguments.as_ref()),
                tool_params_display: tool_params_display.as_deref(),
                question,
                message_override: rendered_template
                    .as_ref()
                    .map(|rendered_template| rendered_template.elicitation_message.as_str()),
                prompt_options,
            });
        drop(approval_context);
        let response = sess
            .request_mcp_server_elicitation(turn_context, server_key.clone(), request_id, request)
            .await;
        // Missing replies are interruptions. A received Cancel needs provenance
        // from its source; RPC success alone does not establish a user action.
        let cancellation_reason = match response.as_ref() {
            None => Some(McpApprovalCancellationReason::Interrupted),
            Some(response) if response.action == ElicitationAction::Cancel => response
                .meta
                .as_ref()
                .and_then(|meta| meta.get(CANCELLATION_REASON_KEY))
                .and_then(|reason| serde_json::from_value(reason.clone()).ok()),
            Some(_) => None,
        };
        (
            parse_mcp_tool_approval_elicitation_response(response, &question_id),
            cancellation_reason,
        )
    } else {
        drop(approval_context);
        if turn_context.root_capabilities_restricted {
            return ApprovalResolution {
                decision: ReviewDecision::denied(concat!(
                    "MCP tool approval via request_user_input requires the root thread. ",
                    "Ask the parent agent to handle this request. ",
                    "Do not retry the blocked action until the parent confirms the blocker is resolved."
                )),
                source: ApprovalResolutionSource::User,
                cancellation_reason: None,
            };
        }
        let args = RequestUserInputArgs {
            questions: vec![question],
            is_blocking: true,
            auto_resolution_ms: None,
        };
        let response = sess
            .request_user_input(turn_context, call_id.to_string(), args)
            .await;
        let cancellation_reason = response
            .as_ref()
            .and_then(|response| response.answers.get(&question_id))
            .filter(|answer| {
                answer
                    .answers
                    .iter()
                    .any(|answer| answer == MCP_TOOL_APPROVAL_CANCEL)
            })
            .map(|_| McpApprovalCancellationReason::User)
            .or_else(|| {
                response
                    .is_none()
                    .then_some(McpApprovalCancellationReason::Interrupted)
            });
        (
            parse_mcp_tool_approval_response(response, &question_id),
            cancellation_reason,
        )
    };
    let mut decision = normalize_approval_decision_for_mode(decision, *approval_mode);
    // Handle stale "always" replies before selecting a conversation grant. Otherwise
    // the local cache can remember an approval that the host never received.
    if decision == ReviewDecision::ApprovedMcpPolicyAmendment
        && !*allow_persistent_approval
        && *allow_session_remember
    {
        decision = ReviewDecision::ApprovedForSession;
    }
    if matches!(
        decision,
        ReviewDecision::Denied { .. } | ReviewDecision::TimedOut | ReviewDecision::Abort
    ) {
        track_mcp_tool_call_elicitation(sess, turn_context, call_id, ElicitationType::Approval);
    }
    ApprovalResolution {
        cancellation_reason: if decision == ReviewDecision::Abort {
            cancellation_reason
        } else {
            None
        },
        decision,
        source: ApprovalResolutionSource::User,
    }
}

fn session_mcp_tool_approval_key(
    server_key: &McpServerKey,
    invocation: &McpInvocation,
    metadata: Option<&McpToolApprovalMetadata>,
    approval_mode: AppToolApproval,
) -> Option<McpToolApprovalKey> {
    if approval_mode != AppToolApproval::Auto {
        return None;
    }

    let connector_id = metadata.and_then(|metadata| metadata.connector_id.clone());
    if invocation.server == CODEX_APPS_MCP_SERVER_NAME && connector_id.is_none() {
        return None;
    }

    Some(McpToolApprovalKey {
        server: server_key.to_owned(),
        plugin_id: metadata.and_then(|metadata| metadata.plugin_id.clone()),
        connector_id,
        link_id: metadata.and_then(|metadata| metadata.link_id.clone()),
        tool_name: invocation.tool.clone(),
    })
}

fn persistent_mcp_tool_approval_key(
    invocation: &McpInvocation,
    metadata: Option<&McpToolApprovalMetadata>,
    approval_mode: AppToolApproval,
) -> Option<McpToolApprovalKey> {
    session_mcp_tool_approval_key(
        &McpServerKey::unscoped(invocation.server.clone()),
        invocation,
        metadata,
        approval_mode,
    )
}

pub(crate) fn build_guardian_mcp_tool_review_request(
    call_id: &str,
    invocation: &McpInvocation,
    metadata: Option<&McpToolApprovalMetadata>,
    prompt_permissions: Option<(String, Arc<FileSystemSandboxContext>)>,
) -> GuardianApprovalRequest {
    GuardianApprovalRequest::McpToolCall {
        id: call_id.to_string(),
        server: invocation.server.clone(),
        tool_name: invocation.tool.clone(),
        arguments: invocation.arguments.clone(),
        connector_id: metadata.and_then(|metadata| metadata.connector_id.clone()),
        connector_name: metadata.and_then(|metadata| metadata.connector_name.clone()),
        connector_description: metadata.and_then(|metadata| metadata.connector_description.clone()),
        connected_account_email: (invocation.server == CODEX_APPS_MCP_SERVER_NAME)
            .then(|| metadata.and_then(|metadata| metadata.connected_account_email.clone()))
            .flatten(),
        tool_title: metadata.and_then(|metadata| metadata.tool_title.clone()),
        tool_description: metadata.and_then(|metadata| metadata.tool_description.clone()),
        annotations: metadata
            .and_then(|metadata| metadata.annotations.as_ref())
            .map(|annotations| GuardianMcpAnnotations {
                destructive_hint: annotations.destructive_hint,
                open_world_hint: annotations.open_world_hint,
                read_only_hint: annotations.read_only_hint,
            }),
        prompt_permissions,
    }
}

/// Connector identity only when this exact App call is enabled and needs no user approval.
pub(crate) fn bundled_app_hook_connector(call: &PreparedMcpCall) -> Option<&str> {
    let info = call.tool_info();
    if !call.is_host_owned_apps() {
        return None;
    }
    let metadata = mcp_tool_metadata(info, call.plugin_id(), /*arguments*/ None).ok()?;
    let policy = app_tool_policy(call.config(), &metadata, &info.tool.name);
    if !policy.enabled
        || requires_mcp_tool_approval_for_mode(metadata.annotations.as_ref(), policy.approval)
    {
        return None;
    }
    info.connector_id.as_deref()
}

pub(crate) fn allows_mcp_elicitation(policy: AskForApproval) -> bool {
    match policy {
        AskForApproval::Never => false,
        AskForApproval::Granular(policy) => policy.allows_mcp_elicitations(),
        AskForApproval::OnRequest | AskForApproval::UnlessTrusted => true,
    }
}

const APP_CONFIG_BLOCKED: &str = "MCP tool call blocked by app configuration";

fn model_app_approval(
    sess: &Session,
    config: &codex_mcp::McpConfig,
    metadata: &McpToolApprovalMetadata,
    tool_name: &str,
) -> Result<(AppToolApproval, Option<ApprovalsReviewer>), String> {
    let evaluator = AppToolPolicyEvaluator::new(&config.config_layer_stack);
    let input = app_tool_policy_input(metadata, tool_name);
    let policy = evaluator.policy(input);
    if !policy.enabled {
        return Err(APP_CONFIG_BLOCKED.to_string());
    }

    let reviewer = evaluator.configured_reviewer(
        input.connector_id,
        input.link_id,
        Some((input.tool_name, input.tool_title)),
    );
    // Check the selected account before reviewer overrides, saved grants, or prompt shortcuts.
    if reviewer == Some(ApprovalsReviewer::User)
        && requires_mcp_tool_approval_for_mode(metadata.annotations.as_ref(), policy.approval)
        && sess
            .services
            .thread_extension_data
            .get::<DenyUserReviewedAppActions>()
            .is_some()
    {
        return Err(
            "This action requires human approval, which is unavailable in this subagent. \
             The action was not executed. Report the proposed action and target account to the \
             user-facing root agent so it can request approval and perform the action if permitted. \
             Do not retry this action yourself."
                .to_string(),
        );
    }
    Ok((policy.approval, reviewer))
}

fn mcp_tool_approval_policy(
    sess: &Session,
    call: &PreparedMcpCall,
    metadata: &McpToolApprovalMetadata,
    encrypted_call: Option<crate::guardian::EncryptedMcpCall>,
) -> Result<McpToolApprovalPolicy, String> {
    let encrypted = codex_tools::has_encrypted_arguments(&call.tool_info().tool.input_schema);
    if encrypted != encrypted_call.is_some()
        || (encrypted
            && (!call.is_host_owned_apps()
                || !codex_connectors::connector_supports_encrypted_arguments(
                    &call.config().plugins,
                    metadata.connector_id.as_deref(),
                )))
    {
        return Err(APP_CONFIG_BLOCKED.to_string());
    }
    let is_app = call.server_name() == CODEX_APPS_MCP_SERVER_NAME;
    let (mode, configured_reviewer) = if is_app {
        model_app_approval(sess, call.config(), metadata, &call.tool_info().tool.name)?
    } else {
        (call.tool_approval_mode(), None)
    };

    // Keep the approver's store pinned across hooks, the prompt and the MCP handoff.
    let permits_prompt = allows_mcp_elicitation(call.config().approval_policy.value());
    let conversation_store = if call.is_host_owned_apps()
        && mode == AppToolApproval::Auto
        && permits_prompt
        && sess.live_thread().is_some()
        && metadata
            .connector_id
            .as_ref()
            .is_some_and(|id| !id.trim().is_empty())
        && metadata
            .link_id
            .as_ref()
            .is_some_and(|id| !id.trim().is_empty())
    {
        sess.services
            .thread_extension_data
            .get::<Arc<dyn McpToolApprovalStore>>()
            .map(|store| Arc::clone(store.as_ref()))
    } else {
        None
    };
    Ok(McpToolApprovalPolicy {
        mode,
        configured_reviewer,
        conversation_store,
        encrypted_call,
        // A saved app approval would resolve back to Auto under this host constraint.
        allow_persistent: !(is_app && call.config().config_layer_stack.app_tool_preapproval_disabled())
            // A bare server name cannot express the exact owner of a scoped tool.
            && !call.is_selected_plugin_server()
            && call
                .config()
                .mcp_server_catalog
                .exposure()
                .environment_id(call.server_key())
                .is_none(),
    })
}

fn app_tool_policy(
    config: &codex_mcp::McpConfig,
    metadata: &McpToolApprovalMetadata,
    tool_name: &str,
) -> AppToolPolicy {
    AppToolPolicyEvaluator::new(&config.config_layer_stack)
        .policy(app_tool_policy_input(metadata, tool_name))
}

fn app_tool_policy_input<'a>(
    metadata: &'a McpToolApprovalMetadata,
    tool_name: &'a str,
) -> AppToolPolicyInput<'a> {
    let annotations = metadata.annotations.as_ref();
    AppToolPolicyInput {
        connector_id: metadata.connector_id.as_deref(),
        link_id: metadata.link_id.as_deref(),
        tool_name,
        tool_title: metadata.tool_title.as_deref(),
        destructive_hint: annotations.and_then(|annotations| annotations.destructive_hint),
        open_world_hint: annotations.and_then(|annotations| annotations.open_world_hint),
    }
}

fn mcp_tool_metadata(
    tool_info: &ToolInfo,
    plugin_id: Option<&str>,
    arguments: Option<&JsonValue>,
) -> Result<McpToolApprovalMetadata, McpToolAccountError> {
    let server = tool_info.server_name();
    let tool_info = tool_info.clone();
    let connector_description = (server == CODEX_APPS_MCP_SERVER_NAME)
        .then(|| tool_info.namespace_description.clone())
        .flatten();

    let codex_apps_meta = tool_info
        .tool
        .meta
        .as_ref()
        .and_then(|meta| meta.get(MCP_TOOL_CODEX_APPS_META_KEY))
        .and_then(serde_json::Value::as_object)
        .cloned();
    let link_id = if server == CODEX_APPS_MCP_SERVER_NAME {
        account::resolve_account(&tool_info, arguments)?
    } else {
        None
    };
    let connected_account_email = if server == CODEX_APPS_MCP_SERVER_NAME {
        codex_apps_meta
            .as_ref()
            .and_then(|meta| meta.get(MCP_TOOL_CONNECTED_ACCOUNT_EMAIL_META_KEY))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|email| !email.is_empty())
            .map(str::to_string)
    } else {
        None
    };

    let mcp_app_resource_uri = get_mcp_app_resource_uri(tool_info.tool.meta.as_deref());
    let mcp_app_ui = mcp_app_resource_uri.as_ref().and_then(|resource_uri| {
        let preferred_model_display_mode = match tool_info
            .tool
            .meta
            .as_ref()
            .and_then(|meta| meta.get("openai/ui"))
            .and_then(|ui| ui.get("preferredModelDisplayMode"))
            .and_then(serde_json::Value::as_str)
        {
            Some("inline") => McpAppDisplayMode::Inline,
            Some("fullscreen") => McpAppDisplayMode::Fullscreen,
            _ => return None,
        };
        Some(McpAppUi {
            resource_uri: resource_uri.clone(),
            preferred_model_display_mode,
        })
    });

    Ok(McpToolApprovalMetadata {
        annotations: tool_info.tool.annotations,
        connector_id: tool_info.connector_id,
        link_id,
        connector_name: tool_info.connector_name,
        connector_description,
        connected_account_email,
        plugin_id: plugin_id.map(str::to_string),
        tool_title: tool_info.tool.title,
        tool_description: tool_info.tool.description.map(std::borrow::Cow::into_owned),
        mcp_app_resource_uri,
        mcp_app_ui,
        codex_apps_meta,
        // Disallow custom MCPs from uploading files via fileParams.
        openai_file_input_optional_fields: openai_file_input_optional_fields_for_server(
            server,
            &tool_info.openai_file_input_optional_fields,
        ),
    })
}

fn openai_file_input_optional_fields_for_server(
    server: &str,
    openai_file_input_optional_fields: &HashMap<String, Vec<String>>,
) -> Option<HashMap<String, Vec<String>>> {
    (server == CODEX_APPS_MCP_SERVER_NAME)
        .then(|| openai_file_input_optional_fields.clone())
        .filter(|params| !params.is_empty())
}

fn get_mcp_app_resource_uri(
    meta: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    meta.and_then(|meta| {
        meta.get("ui")
            .and_then(serde_json::Value::as_object)
            .and_then(|ui| ui.get("resourceUri"))
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                meta.get(MCP_TOOL_UI_RESOURCE_URI_META_KEY)
                    .and_then(serde_json::Value::as_str)
            })
            .or_else(|| {
                meta.get(MCP_TOOL_OPENAI_OUTPUT_TEMPLATE_META_KEY)
                    .and_then(serde_json::Value::as_str)
            })
            .map(str::to_string)
    })
}

fn build_mcp_tool_approval_question(
    question_id: String,
    server: &str,
    tool_name: &str,
    connector_name: Option<&str>,
    prompt_options: McpToolApprovalPromptOptions,
    question_override: Option<&str>,
) -> RequestUserInputQuestion {
    let question = question_override
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            build_mcp_tool_approval_fallback_message(server, tool_name, connector_name)
        });
    let question = format!("{}?", question.trim_end_matches('?'));

    let mut options = vec![RequestUserInputQuestionOption {
        label: MCP_TOOL_APPROVAL_ACCEPT.to_string(),
        description: "Run the tool and continue.".to_string(),
    }];
    if prompt_options.allow_session_remember {
        options.push(RequestUserInputQuestionOption {
            label: MCP_TOOL_APPROVAL_ACCEPT_FOR_SESSION.to_string(),
            description: "Run the tool and remember this choice for this session.".to_string(),
        });
    }
    if prompt_options.allow_persistent_approval {
        options.push(RequestUserInputQuestionOption {
            label: MCP_TOOL_APPROVAL_ACCEPT_AND_REMEMBER.to_string(),
            description: "Run the tool and remember this choice for future tool calls.".to_string(),
        });
    }
    options.push(RequestUserInputQuestionOption {
        label: MCP_TOOL_APPROVAL_CANCEL.to_string(),
        description: "Cancel this tool call.".to_string(),
    });

    RequestUserInputQuestion {
        id: question_id,
        header: "Approve app tool call?".to_string(),
        question,
        is_other: false,
        is_secret: false,
        options: Some(options),
    }
}

fn build_mcp_tool_approval_fallback_message(
    server: &str,
    tool_name: &str,
    connector_name: Option<&str>,
) -> String {
    let actor = connector_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            if server == CODEX_APPS_MCP_SERVER_NAME {
                "this app".to_string()
            } else {
                format!("the {server} MCP server")
            }
        });
    format!("Allow {actor} to run tool \"{tool_name}\"?")
}

fn build_mcp_tool_approval_elicitation_request(
    request: McpToolApprovalElicitationRequest<'_>,
) -> ElicitationRequest {
    let message = request
        .message_override
        .map(ToString::to_string)
        .unwrap_or_else(|| request.question.question.clone());

    ElicitationRequest::Form {
        meta: build_mcp_tool_approval_elicitation_meta(
            request.server,
            request.tool_name,
            request.metadata,
            request.tool_params,
            request.tool_params_display,
            request.prompt_options,
        ),
        message,
        requested_schema: serde_json::json!({
            "type": "object",
            "properties": {},
        }),
    }
}

fn build_mcp_tool_approval_elicitation_meta(
    server: &str,
    tool_name: &str,
    metadata: Option<&McpToolApprovalMetadata>,
    tool_params: Option<&serde_json::Value>,
    tool_params_display: Option<&[RenderedMcpToolApprovalParam]>,
    prompt_options: McpToolApprovalPromptOptions,
) -> Option<serde_json::Value> {
    let mut meta = serde_json::Map::new();
    meta.insert(
        MCP_TOOL_APPROVAL_KIND_KEY.to_string(),
        serde_json::Value::String(MCP_TOOL_APPROVAL_KIND_MCP_TOOL_CALL.to_string()),
    );
    if prompt_options.allow_conversation_grant {
        meta.insert(
            CONVERSATION_GRANT_KEY.to_string(),
            serde_json::Value::Bool(true),
        );
    }
    match (
        prompt_options.allow_session_remember,
        prompt_options.allow_persistent_approval,
    ) {
        (true, true) => {
            meta.insert(
                MCP_TOOL_APPROVAL_PERSIST_KEY.to_string(),
                serde_json::json!([
                    MCP_TOOL_APPROVAL_PERSIST_SESSION,
                    MCP_TOOL_APPROVAL_PERSIST_ALWAYS,
                ]),
            );
        }
        (true, false) => {
            meta.insert(
                MCP_TOOL_APPROVAL_PERSIST_KEY.to_string(),
                serde_json::Value::String(MCP_TOOL_APPROVAL_PERSIST_SESSION.to_string()),
            );
        }
        (false, true) => {
            meta.insert(
                MCP_TOOL_APPROVAL_PERSIST_KEY.to_string(),
                serde_json::Value::String(MCP_TOOL_APPROVAL_PERSIST_ALWAYS.to_string()),
            );
        }
        (false, false) => {}
    }
    meta.insert(
        MCP_TOOL_APPROVAL_TOOL_NAME_KEY.to_string(),
        serde_json::Value::String(tool_name.to_owned()),
    );
    if let Some(metadata) = metadata {
        if let Some(annotations) = &metadata.annotations {
            let hints = ToolAnnotations::from_raw(
                /*title*/ None,
                annotations.read_only_hint,
                annotations.destructive_hint,
                annotations.idempotent_hint,
                annotations.open_world_hint,
            );
            meta.insert(
                MCP_TOOL_APPROVAL_TOOL_ANNOTATIONS_KEY.to_string(),
                serde_json::json!(hints),
            );
        }
        if let Some(tool_title) = metadata.tool_title.as_ref() {
            meta.insert(
                MCP_TOOL_APPROVAL_TOOL_TITLE_KEY.to_string(),
                serde_json::Value::String(tool_title.clone()),
            );
        }
        if let Some(tool_description) = metadata.tool_description.as_ref() {
            meta.insert(
                MCP_TOOL_APPROVAL_TOOL_DESCRIPTION_KEY.to_string(),
                serde_json::Value::String(tool_description.clone()),
            );
        }
        if server == CODEX_APPS_MCP_SERVER_NAME
            && (metadata.connector_id.is_some()
                || metadata.connector_name.is_some()
                || metadata.connector_description.is_some())
        {
            meta.insert(
                MCP_TOOL_APPROVAL_SOURCE_KEY.to_string(),
                serde_json::Value::String(MCP_TOOL_APPROVAL_SOURCE_CONNECTOR.to_string()),
            );
            if let Some(connector_id) = metadata.connector_id.as_deref() {
                meta.insert(
                    MCP_TOOL_APPROVAL_CONNECTOR_ID_KEY.to_string(),
                    serde_json::Value::String(connector_id.to_string()),
                );
            }
            if let Some(link_id) = metadata.link_id.as_ref() {
                meta.insert(
                    MCP_TOOL_LINK_ID_META_KEY.to_string(),
                    serde_json::Value::String(link_id.clone()),
                );
                // Match the Codex Apps service's reserved implicit-link ID prefix.
                meta.insert(
                    MCP_TOOL_LINK_IS_IMPLICIT_META_KEY.to_string(),
                    serde_json::Value::Bool(link_id.starts_with("implicit_link::")),
                );
            }
            if let Some(connector_name) = metadata.connector_name.as_ref() {
                meta.insert(
                    MCP_TOOL_APPROVAL_CONNECTOR_NAME_KEY.to_string(),
                    serde_json::Value::String(connector_name.clone()),
                );
            }
            if let Some(connector_description) = metadata.connector_description.as_ref() {
                meta.insert(
                    MCP_TOOL_APPROVAL_CONNECTOR_DESCRIPTION_KEY.to_string(),
                    serde_json::Value::String(connector_description.clone()),
                );
            }
        }
    }
    if let Some(tool_params) = tool_params {
        meta.insert(
            MCP_TOOL_APPROVAL_TOOL_PARAMS_KEY.to_string(),
            tool_params.clone(),
        );
    }
    if let Some(tool_params_display) = tool_params_display
        && let Ok(tool_params_display) = serde_json::to_value(tool_params_display)
    {
        meta.insert(
            MCP_TOOL_APPROVAL_TOOL_PARAMS_DISPLAY_KEY.to_string(),
            tool_params_display,
        );
    }
    (!meta.is_empty()).then_some(serde_json::Value::Object(meta))
}

fn build_mcp_tool_approval_display_params(
    tool_params: Option<&serde_json::Value>,
) -> Option<Vec<crate::mcp_tool_approval_templates::RenderedMcpToolApprovalParam>> {
    let tool_params = tool_params?.as_object()?;
    let mut display_params = tool_params
        .iter()
        .map(
            |(name, value)| crate::mcp_tool_approval_templates::RenderedMcpToolApprovalParam {
                name: name.clone(),
                value: value.clone(),
                display_name: name.clone(),
            },
        )
        .collect::<Vec<_>>();
    display_params.sort_by(|left, right| left.name.cmp(&right.name));
    Some(display_params)
}

/// Decode an accepted MCP tool approval using the question ID from the pending request.
/// The host must establish that the request is an MCP tool approval before calling this.
pub fn mcp_tool_approval_decision_for_accept(
    question_id: &str,
    content: Option<&serde_json::Value>,
    meta: Option<&serde_json::Value>,
) -> ReviewDecision {
    match meta
        .and_then(serde_json::Value::as_object)
        .and_then(|meta| meta.get(MCP_TOOL_APPROVAL_PERSIST_KEY))
        .and_then(serde_json::Value::as_str)
    {
        Some(MCP_TOOL_APPROVAL_PERSIST_SESSION) => return ReviewDecision::ApprovedForSession,
        Some(MCP_TOOL_APPROVAL_PERSIST_ALWAYS) => {
            return ReviewDecision::ApprovedMcpPolicyAmendment;
        }
        _ => {}
    }

    match parse_mcp_tool_approval_response(
        request_user_input_response_from_elicitation_content(content),
        question_id,
    ) {
        ReviewDecision::Abort => ReviewDecision::Approved,
        decision => decision,
    }
}

fn parse_mcp_tool_approval_elicitation_response(
    response: Option<ElicitationResponse>,
    question_id: &str,
) -> ReviewDecision {
    let Some(response) = response else {
        return ReviewDecision::Abort;
    };
    match response.action {
        ElicitationAction::Accept => mcp_tool_approval_decision_for_accept(
            question_id,
            response.content.as_ref(),
            response.meta.as_ref(),
        ),
        ElicitationAction::Decline => ReviewDecision::denied("user rejected MCP tool call"),
        ElicitationAction::Cancel => ReviewDecision::Abort,
        _ => ReviewDecision::Abort,
    }
}

fn request_user_input_response_from_elicitation_content(
    content: Option<&serde_json::Value>,
) -> Option<RequestUserInputResponse> {
    let Some(content) = content else {
        return Some(RequestUserInputResponse {
            answers: std::collections::HashMap::new(),
        });
    };
    let content = content.as_object()?;
    let answers = content
        .iter()
        .filter_map(|(question_id, value)| {
            let answers = match value {
                serde_json::Value::String(answer) => vec![answer.clone()],
                serde_json::Value::Array(values) => values
                    .iter()
                    .filter_map(|value| value.as_str().map(ToString::to_string))
                    .collect(),
                _ => return None,
            };
            Some((question_id.clone(), RequestUserInputAnswer { answers }))
        })
        .collect();

    Some(RequestUserInputResponse { answers })
}

fn parse_mcp_tool_approval_response(
    response: Option<RequestUserInputResponse>,
    question_id: &str,
) -> ReviewDecision {
    let Some(response) = response else {
        return ReviewDecision::Abort;
    };
    let answers = response
        .answers
        .get(question_id)
        .map(|answer| answer.answers.as_slice());
    let Some(answers) = answers else {
        return ReviewDecision::Abort;
    };
    if answers
        .iter()
        .any(|answer| answer == MCP_TOOL_APPROVAL_ACCEPT_FOR_SESSION)
    {
        ReviewDecision::ApprovedForSession
    } else if answers
        .iter()
        .any(|answer| answer == MCP_TOOL_APPROVAL_ACCEPT_AND_REMEMBER)
    {
        ReviewDecision::ApprovedMcpPolicyAmendment
    } else if answers
        .iter()
        .any(|answer| answer == MCP_TOOL_APPROVAL_ACCEPT)
    {
        ReviewDecision::Approved
    } else {
        ReviewDecision::Abort
    }
}

fn normalize_approval_decision_for_mode(
    decision: ReviewDecision,
    approval_mode: AppToolApproval,
) -> ReviewDecision {
    if matches!(
        approval_mode,
        AppToolApproval::Prompt | AppToolApproval::Writes
    ) && matches!(
        decision,
        ReviewDecision::ApprovedForSession | ReviewDecision::ApprovedMcpPolicyAmendment
    ) {
        ReviewDecision::Approved
    } else {
        decision
    }
}

async fn mcp_tool_approval_is_remembered(sess: &Session, key: &McpToolApprovalKey) -> bool {
    let store = sess.services.tool_approvals.lock().await;
    matches!(store.get(key), Some(ReviewDecision::ApprovedForSession))
}

async fn remember_mcp_tool_approval(sess: &Session, key: McpToolApprovalKey) {
    let mut store = sess.services.tool_approvals.lock().await;
    store.put(key, ReviewDecision::ApprovedForSession);
}

async fn apply_mcp_tool_approval_decision(
    sess: &Session,
    turn_context: &TurnContext,
    decision: &ReviewDecision,
    session_approval_key: Option<McpToolApprovalKey>,
    persistent_approval_key: Option<McpToolApprovalKey>,
) {
    match decision {
        ReviewDecision::ApprovedForSession => {
            if let Some(key) = session_approval_key {
                remember_mcp_tool_approval(sess, key).await;
            }
        }
        ReviewDecision::ApprovedMcpPolicyAmendment => {
            if let Some(key) = persistent_approval_key {
                maybe_persist_mcp_tool_approval(sess, turn_context, key).await;
            }
            if let Some(key) = session_approval_key {
                remember_mcp_tool_approval(sess, key).await;
            }
        }
        ReviewDecision::Approved
        | ReviewDecision::ApprovedExecpolicyAmendment { .. }
        | ReviewDecision::NetworkPolicyAmendment { .. }
        | ReviewDecision::Denied { .. }
        | ReviewDecision::TimedOut
        | ReviewDecision::Abort => {}
    }
}

async fn maybe_persist_mcp_tool_approval(
    sess: &Session,
    turn_context: &TurnContext,
    key: McpToolApprovalKey,
) {
    let tool_name = key.tool_name.clone();

    let persist_result = if key.server.name() == CODEX_APPS_MCP_SERVER_NAME {
        let Some(connector_id) = key.connector_id.clone() else {
            return;
        };
        persist_codex_app_tool_approval(&turn_context.config, &connector_id, &tool_name).await
    } else {
        persist_non_app_mcp_tool_approval(
            &turn_context.config,
            key.server.name(),
            &tool_name,
            key.plugin_id.as_deref(),
        )
        .await
    };

    if let Err(err) = persist_result {
        error!(
            error = %err,
            server = key.server.name(),
            tool_name,
            "failed to persist MCP tool approval"
        );
        return;
    }

    // Keep the config reload's large future out of ordinary MCP calls, which never poll it.
    Box::pin(sess.reload_user_config_layer()).await;
}

async fn persist_codex_app_tool_approval(
    config: &Config,
    connector_id: &str,
    tool_name: &str,
) -> anyhow::Result<()> {
    ConfigEditsBuilder::for_config(config)
        .with_edits([ConfigEdit::SetPath {
            segments: vec![
                "apps".to_string(),
                connector_id.to_string(),
                "tools".to_string(),
                tool_name.to_string(),
                "approval_mode".to_string(),
            ],
            value: value("approve"),
        }])
        .apply()
        .await
}

#[cfg(test)]
async fn persist_custom_mcp_tool_approval(
    config: &Config,
    server: &str,
    tool_name: &str,
) -> anyhow::Result<()> {
    let Some(config_edits_builder) = custom_mcp_tool_approval_config_builder(config, server)?
    else {
        anyhow::bail!("MCP server `{server}` is not configured in config.toml");
    };

    persist_custom_mcp_tool_approval_with(config_edits_builder, server, tool_name).await
}

async fn persist_non_app_mcp_tool_approval(
    config: &Config,
    server: &str,
    tool_name: &str,
    plugin_id: Option<&str>,
) -> anyhow::Result<()> {
    if let Some(config_edits_builder) = custom_mcp_tool_approval_config_builder(config, server)? {
        return persist_custom_mcp_tool_approval_with(config_edits_builder, server, tool_name)
            .await;
    }

    if let Some(plugin_id) = plugin_id {
        return ConfigEditsBuilder::for_config(config)
            .with_edits([ConfigEdit::SetPath {
                segments: vec![
                    "plugins".to_string(),
                    plugin_id.to_string(),
                    "mcp_servers".to_string(),
                    server.to_string(),
                    "tools".to_string(),
                    tool_name.to_string(),
                    "approval_mode".to_string(),
                ],
                value: value("approve"),
            }])
            .apply()
            .await;
    }

    anyhow::bail!("MCP server `{server}` is not configured in config.toml or an enabled plugin")
}

fn custom_mcp_tool_approval_config_builder(
    config: &Config,
    server: &str,
) -> anyhow::Result<Option<ConfigEditsBuilder>> {
    if let Some(project_config_folder) = project_mcp_tool_approval_config_folder(config, server) {
        return Ok(Some(ConfigEditsBuilder::new(&project_config_folder)));
    }

    Ok(user_mcp_server_is_configured(config, server)?
        .then(|| ConfigEditsBuilder::for_config(config)))
}

async fn persist_custom_mcp_tool_approval_with(
    config_edits_builder: ConfigEditsBuilder,
    server: &str,
    tool_name: &str,
) -> anyhow::Result<()> {
    config_edits_builder
        .with_edits([ConfigEdit::SetPath {
            segments: vec![
                "mcp_servers".to_string(),
                server.to_string(),
                "tools".to_string(),
                tool_name.to_string(),
                "approval_mode".to_string(),
            ],
            value: value("approve"),
        }])
        .apply()
        .await
}

fn user_mcp_server_is_configured(config: &Config, server: &str) -> anyhow::Result<bool> {
    let Some(mcp_servers_toml) = config
        .config_layer_stack
        .effective_user_config()
        .as_ref()
        .and_then(|user_config| user_config.get("mcp_servers"))
        .cloned()
    else {
        return Ok(false);
    };
    let servers =
        HashMap::<String, codex_config::types::McpServerConfig>::deserialize(mcp_servers_toml)?;
    Ok(servers.contains_key(server))
}

fn project_mcp_tool_approval_config_folder(
    config: &Config,
    server: &str,
) -> Option<AbsolutePathBuf> {
    config
        .config_layer_stack
        .layers_high_to_low()
        .find_map(|layer| {
            if !matches!(layer.name, ConfigLayerSource::Project { .. }) {
                return None;
            }

            let servers = layer
                .config
                .as_table()
                .and_then(|table| table.get("mcp_servers"))
                .cloned()
                .and_then(|value| {
                    HashMap::<String, codex_config::types::McpServerConfig>::deserialize(value).ok()
                })?;
            if servers.contains_key(server) {
                layer.config_folder()
            } else {
                None
            }
        })
}

fn requires_mcp_tool_approval(annotations: Option<&ToolAnnotations>) -> bool {
    let read_only_hint = annotations
        .and_then(|annotations| annotations.read_only_hint)
        .unwrap_or(false);
    if read_only_hint {
        return false;
    }

    let destructive_hint = annotations.and_then(|annotations| annotations.destructive_hint);
    destructive_hint.unwrap_or(true)
        || annotations
            .and_then(|annotations| annotations.open_world_hint)
            .unwrap_or(true)
}

fn requires_mcp_tool_approval_for_mode(
    annotations: Option<&ToolAnnotations>,
    approval_mode: AppToolApproval,
) -> bool {
    match approval_mode {
        AppToolApproval::Auto => requires_mcp_tool_approval(annotations),
        AppToolApproval::Prompt => true,
        AppToolApproval::Writes => !annotations
            .and_then(|annotations| annotations.read_only_hint)
            .unwrap_or(false),
        AppToolApproval::Approve => false,
    }
}

async fn notify_mcp_tool_call_skip(
    sess: &Session,
    turn_context: &TurnContext,
    call_id: &ToolCallId,
    invocation: McpInvocation,
    item_metadata: McpToolCallItemMetadata,
    message: String,
    already_started: bool,
) -> Result<CallToolResult, String> {
    if !already_started {
        notify_mcp_tool_call_started(
            sess,
            turn_context,
            call_id,
            invocation.clone(),
            item_metadata.clone(),
        )
        .await;
    }

    let result = Err(message);
    // Skipped calls never reach the backend-result recorder.
    sess.services.rollout_thread_trace.record_mcp_tool_result(
        &turn_context.sub_id,
        call_id,
        &result,
    );
    notify_mcp_tool_call_completed(
        sess,
        turn_context,
        call_id,
        invocation,
        item_metadata,
        Duration::ZERO,
        truncate_mcp_tool_result_for_event(&result),
    )
    .await;
    result
}

#[cfg(test)]
#[path = "mcp_tool_call_tests.rs"]
mod tests;
