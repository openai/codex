//! Deferred settings tools. Each proposed field contributes one row and one config edit.
//! Only the user's reply can authorize a change or make it a default.

use super::parse_arguments;
use crate::agent::control::LocalAgentRuntime;
use crate::config::edit::ConfigEdit;
use crate::config::edit::ConfigEditsBuilder;
use crate::function_tool::FunctionCallError;
use crate::function_tool::FunctionCallError::RespondToModel;
use crate::mcp_tool_call::allows_mcp_elicitation;
use crate::session::LiveTurn;
use crate::session::ProposedSettings;
use crate::session::SettingsOutcome;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_features::Feature;
use codex_mcp::McpServerKey;
use codex_protocol::approvals::ElicitationRequest;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ensure_reasoning_effort_supported;
use codex_rmcp_client::ElicitationAction;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolExecutorFuture;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSpec;
use rmcp::model::RequestId;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::Arc;
use toml_edit::value;

const EFFORT: &str = "reasoning_effort";
const LIMIT: &str = "max_concurrent_subagents";

pub(crate) enum ConfigTool {
    List,
    Update,
}

#[derive(Default)]
struct Proposal {
    rows: Vec<String>,
    edits: Vec<ConfigEdit>,
}

impl Proposal {
    fn new(
        change: &ProposedSettings,
        target: &LiveTurn,
        updatable: &[&str],
        runtime: &LocalAgentRuntime,
    ) -> Result<Self, FunctionCallError> {
        let mut proposal = Self::default();
        if let Some(next) = &change.reasoning_effort {
            let model = &target.current.model_info;
            if !updatable.contains(&EFFORT) {
                return Err(RespondToModel(
                    "Live effort changes are unavailable in this session.".into(),
                ));
            }
            ensure_reasoning_effort_supported(
                &model.slug,
                model
                    .supported_reasoning_levels
                    .iter()
                    .map(|level| &level.effort),
                next,
            )
            .map_err(RespondToModel)?;
            proposal.add(
                "Reasoning effort",
                target
                    .current
                    .effective_reasoning_effort()
                    .as_ref()
                    .map_or("default", ReasoningEffort::as_str),
                next,
                ConfigEdit::SetPath {
                    segments: vec!["model_reasoning_effort".into()],
                    value: value(next.as_str()),
                },
            );
        }
        if let Some(next) = change.max_concurrent_subagents {
            let previous = target
                .subagent_limit
                .filter(|_| updatable.contains(&LIMIT))
                .ok_or_else(|| {
                    RespondToModel(
                        "Live subagent limit changes are unavailable in this session.".into(),
                    )
                })?;
            runtime
                .check_subagent_limit(next.get())
                .map_err(RespondToModel)?;
            // The total, including the lead, must fit both the runtime and TOML.
            next.get()
                .checked_add(1)
                .and_then(|total| i64::try_from(total).ok())
                .ok_or_else(|| RespondToModel("The limit must leave room for the lead.".into()))?;
            proposal.add(
                "Maximum concurrent subagents",
                previous,
                next,
                ConfigEdit::SetSubagentLimit(next),
            );
        }
        if proposal.rows.is_empty() {
            return Err(RespondToModel("Propose at least one setting.".into()));
        }
        Ok(proposal)
    }

    fn add(&mut self, label: &str, before: impl Display, after: impl Display, edit: ConfigEdit) {
        self.rows.push(format!("{label} · {before} → {after}"));
        self.edits.push(edit);
    }

    fn confirmation(&self, can_save: bool) -> ElicitationRequest {
        let mut choices = vec![
            json!({"const": "no", "title": "Keep current settings"}),
            json!({"const": "now", "title": "Apply for this session"}),
        ];
        if can_save {
            choices.push(json!({"const": "save", "title": "Apply and save as defaults"}));
        }
        ElicitationRequest::Form {
            meta: None,
            message: format!("Update my settings?\n\n{}", self.rows.join("\n")),
            requested_schema: json!({
                "type": "object",
                "properties": {
                    "scope": {"type": "string", "title": "Your choice", "oneOf": choices}
                },
                "required": ["scope"],
            }),
        }
    }
}

impl ConfigTool {
    pub(crate) const NAMESPACE: &'static str = "codex_settings";
}

impl ToolExecutor<ToolInvocation> for ConfigTool {
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(
            Self::NAMESPACE,
            match self {
                Self::List => "list",
                Self::Update => "update",
            },
        )
    }

    // Advertise the deferred namespace and let exec discover the schemas.
    // Direct tool search would offer calls that can only run inside a cell.
    fn search_info(&self) -> Option<ToolSearchInfo> {
        None
    }

    fn spec(&self) -> ToolSpec {
        let (description, properties) = match self {
            Self::List => (
                "Read current settings, supported reasoning levels and which fields can change. A null subagent limit means subagents are disabled.",
                BTreeMap::new(),
            ),
            Self::Update => (
                "Propose one or more settings together. The user chooses whether to keep current settings, apply for this session, or also save as defaults. Yield the cell to keep working. Check the result before relying on the changes.",
                BTreeMap::from([
                    (
                        EFFORT.into(),
                        JsonSchema::string(Some(
                            "A supported reasoning level, starting with the next model request.".into(),
                        )),
                    ),
                    (
                        LIMIT.into(),
                        JsonSchema::integer(Some(
                            "Positive limit on concurrent subagents, excluding you. Shared with your workers.".into(),
                        )),
                    ),
                ]),
            ),
        };
        ToolSpec::Namespace(ResponsesApiNamespace {
            name: Self::NAMESPACE.into(),
            description: "Inspect your Codex settings, including reasoning effort and subagent concurrency. Propose changes for the user to approve.".into(),
            tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
                name: self.tool_name().name,
                description: description.into(),
                strict: false,
                defer_loading: None,
                parameters: JsonSchema::object(
                    properties,
                    /*required*/ None,
                    /*additional_properties*/ Some(false.into()),
                ),
                output_schema: None,
            })],
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> ToolExecutorFuture<'_> {
        Box::pin(async move {
            if !matches!(invocation.source, ToolCallSource::CodeMode { .. }) {
                return Err(RespondToModel(
                    "Use tools.codex_settings__list or tools.codex_settings__update inside exec."
                        .into(),
                ));
            }
            let ToolPayload::Function { arguments } = &invocation.payload else {
                return Err(RespondToModel("Expected function arguments.".into()));
            };
            let turn = &invocation.step_context.turn;
            let session = &invocation.session;
            let runtime = &session.services.local_agent_runtime;
            let target = session
                .live_turn_settings(&turn.sub_id)
                .await
                .filter(|target| Arc::ptr_eq(&target.turn, turn))
                .ok_or_else(|| RespondToModel("This turn is no longer active.".into()))?;
            let model = &target.current.model_info;
            let can_confirm = invocation
                .step_context
                .tool_router
                .exposes_tool(&Self::Update.tool_name())
                && allows_mcp_elicitation(target.current.approval_policy());
            let mut updatable = Vec::new();
            if can_confirm
                && session.enabled(Feature::StepModelSwitching)
                && !model.supported_reasoning_levels.is_empty()
                && target.matches_chat_effort(&session.collaboration_mode().await)
            {
                updatable.push(EFFORT);
            }
            if can_confirm
                && turn.multi_agent_version.uses_v2_runtime()
                && runtime.supports_subagent_limit_update()
                && session.host_turn_admission().is_none()
            {
                updatable.push(LIMIT);
            }

            let change: ProposedSettings = match self {
                Self::List => {
                    return Ok(boxed_tool_output(JsonToolOutput::new(json!({
                        "reasoning_effort": target.current.effective_reasoning_effort(),
                        "supported_reasoning_efforts": model.supported_reasoning_levels,
                        "max_concurrent_subagents": target.subagent_limit,
                        "updatable": updatable,
                    }))));
                }
                Self::Update => parse_arguments(arguments)?,
            };

            let proposal = Proposal::new(&change, &target, &updatable, runtime)?;
            let file = turn.config.config_layer_stack.get_user_config_file();
            let response = session
                .request_elicitation(
                    turn,
                    McpServerKey::unscoped(Self::NAMESPACE),
                    RequestId::String(invocation.call_id.to_string().into()),
                    proposal.confirmation(file.is_some()),
                    Some(&target),
                )
                .await
                .filter(|reply| reply.action == ElicitationAction::Accept)
                .and_then(|reply| reply.content);
            let choice = response
                .as_ref()
                .and_then(|v| v.get("scope"))
                .and_then(Value::as_str);
            let defaults = match (choice, file) {
                (Some("now"), _) => None,
                (Some("save"), Some(file)) => Some(
                    ConfigEditsBuilder::for_config_path(file.as_ref()).with_edits(proposal.edits),
                ),
                _ => {
                    return Ok(boxed_tool_output(JsonToolOutput::new(json!({
                        "updated": null,
                        "reason": "No change was approved. Do not ask again unless requested.",
                    }))));
                }
            };

            // Once applied, finish the save and notify the client even if the
            // caller drops its Code Mode cell during the write.
            let session = Arc::clone(session);
            let mut result = json!({
                "updated": change,
                "scope": "This session, including later turns until the chat unloads.",
                "saved_as_default": false,
            });
            let outcome = tokio::spawn(async move {
                session
                    .apply_confirmed_settings(
                        &target,
                        &change,
                        defaults,
                        &invocation.cancellation_token,
                    )
                    .await
            })
            .await
            .map_err(|_| RespondToModel("Could not verify the settings update.".into()))?
            .map_err(RespondToModel)?;
            match outcome {
                SettingsOutcome::Session => {}
                SettingsOutcome::Saved => {
                    result["saved_as_default"] = json!(true);
                    result["default_scope"] =
                        json!("User config. More specific settings can override these defaults.");
                }
                SettingsOutcome::SaveFailed => {
                    result["warning"] = json!(
                        "Applied for this session, but could not save the defaults. Tell the user."
                    );
                }
            }
            Ok(boxed_tool_output(JsonToolOutput::new(result)))
        })
    }
}

impl CoreToolRuntime for ConfigTool {}
