//! Deferred settings tools. The model proposes fields and the user confirms their values.
//! Only the user's reply can authorize a change or make it a default.

use super::parse_arguments;
use crate::agent::control::LocalAgentRuntime;
use crate::agent::host::AgentConcurrencyLimit;
use crate::function_tool::FunctionCallError;
use crate::function_tool::FunctionCallError::RespondToModel;
use crate::mcp_tool_call::allows_mcp_elicitation;
use crate::session::LiveTurn;
use crate::session::ProposedSettings;
use crate::session::SettingsDestination;
use crate::session::SettingsOutcome;
use crate::session::ThreadSettingsPersistence;
use crate::session::await_settings_host;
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
use std::sync::Arc;

const EFFORT: &str = "reasoning_effort";
const LIMIT: &str = "max_concurrent_subagents";

impl SettingsDestination {
    // The client uses this choice ID to distinguish a chat save from user
    // defaults. Validate the reply against the exact choice that was offered.
    fn scope(&self) -> &'static str {
        match self {
            Self::User(_) => "save",
            Self::Thread(_) => "save_for_thread",
        }
    }
}

pub(crate) enum ConfigTool {
    List,
    Update,
}

impl ProposedSettings {
    fn validate(
        &self,
        target: &LiveTurn,
        updatable: &[&str],
        local: Option<&LocalAgentRuntime>,
        minimum_limit: usize,
    ) -> Result<(), FunctionCallError> {
        if self.reasoning_effort.is_none() && self.max_concurrent_subagents.is_none() {
            return Err(RespondToModel("Propose at least one setting.".into()));
        }
        if let Some(next) = &self.reasoning_effort {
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
        }
        if let Some(next) = self.max_concurrent_subagents {
            if !updatable.contains(&LIMIT) {
                return Err(RespondToModel(
                    "Live subagent limit changes are unavailable in this session.".into(),
                ));
            }
            if let Some(runtime) = local {
                runtime
                    .check_subagent_limit(next.get())
                    .map_err(RespondToModel)?;
            } else if self.reasoning_effort.is_some() {
                return Err(RespondToModel(
                    "Change the hosted subagent limit separately from reasoning effort.".into(),
                ));
            } else if next.get() < minimum_limit {
                return Err(RespondToModel(
                    "This host only supports increasing the subagent limit.".into(),
                ));
            }
            // The total, including the lead, must fit both the runtime and TOML.
            next.get()
                .checked_add(1)
                .and_then(|total| i64::try_from(total).ok())
                .ok_or_else(|| RespondToModel("The limit must leave room for the lead.".into()))?;
        }
        Ok(())
    }

    fn confirmation(
        &self,
        target: &LiveTurn,
        destination: Option<&SettingsDestination>,
        minimum_limit: usize,
    ) -> ElicitationRequest {
        let mut rows = Vec::new();
        let mut properties = serde_json::Map::new();
        if let Some(next) = &self.reasoning_effort {
            let current = target.current.effective_reasoning_effort();
            let previous = current.as_ref().map_or("default", ReasoningEffort::as_str);
            rows.push(format!("Reasoning effort · {previous} → {next}"));
            let levels = &target.current.model_info.supported_reasoning_levels;
            properties.insert(
                EFFORT.into(),
                json!({
                    "type": "string",
                    "title": "Reasoning effort",
                    "enum": levels.iter().map(|level| &level.effort).collect::<Vec<_>>(),
                    "default": next,
                }),
            );
        }
        if let (Some(previous), Some(next)) = (target.subagent_limit, self.max_concurrent_subagents)
        {
            rows.push(format!(
                "Maximum concurrent subagents · {previous} → {next}"
            ));
            properties.insert(
                LIMIT.into(),
                json!({
                    "type": "integer",
                    "title": "Maximum concurrent subagents",
                    "minimum": minimum_limit,
                    "default": next,
                }),
            );
        }
        let mut choices = vec![
            json!({"const": "no", "title": "Keep current settings"}),
            json!({"const": "now", "title": "Apply for this session"}),
        ];
        if let Some(destination) = destination {
            let title = match destination {
                SettingsDestination::User(_) => "Apply and save as defaults",
                SettingsDestination::Thread(_) => "Apply and save for this chat",
            };
            choices.push(json!({"const": destination.scope(), "title": title}));
        }
        properties.insert(
            "scope".into(),
            json!({
                "type": "string", "title": "Your choice", "oneOf": choices,
            }),
        );
        ElicitationRequest::Form {
            meta: None,
            message: format!("Update my settings?\n\n{}", rows.join("\n")),
            requested_schema: json!({
                "type": "object",
                "properties": properties,
                "required": properties.keys().collect::<Vec<_>>(),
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
                "Read current settings, supported reasoning levels and which fields can change. A null subagent limit means subagents are disabled or the limit is unavailable.",
                BTreeMap::new(),
            ),
            Self::Update => (
                "Propose settings for the user to approve. On hosted sessions, request a subagent limit increase separately. The user can decline, apply for this session, or save where offered. Yield the cell to keep working. Check the result for the scope and any save failure.",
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
            let proposal: Option<ProposedSettings> = match self {
                Self::List => None,
                Self::Update => Some(parse_arguments(arguments)?),
            };
            let admission = session.host_turn_admission();
            let local = admission
                .is_none()
                .then_some(&session.services.local_agent_runtime);
            let mut target = session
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
            if turn.multi_agent_version.uses_v2_runtime() {
                let host = admission.and_then(|provider| provider.concurrency_limit());
                if let Some(host) = host
                    && proposal
                        .as_ref()
                        .is_none_or(|change| change.max_concurrent_subagents.is_some())
                {
                    match await_settings_host(host.current()).await {
                        Ok(limit) => {
                            // Until the first spawn, the startup value is authoritative.
                            target.subagent_limit = limit.or(target.subagent_limit);
                        }
                        // Keep independent settings available during a host outage.
                        Err(_) if proposal.is_none() => target.subagent_limit = None,
                        Err(error) => return Err(RespondToModel(error)),
                    }
                }
                if can_confirm
                    && target.subagent_limit.is_some()
                    && (host.is_some_and(AgentConcurrencyLimit::can_increase)
                        || local.is_some_and(LocalAgentRuntime::supports_subagent_limit_update))
                {
                    updatable.push(LIMIT);
                }
            }

            let Some(proposal) = proposal else {
                return Ok(boxed_tool_output(JsonToolOutput::new(json!({
                    "reasoning_effort": target.current.effective_reasoning_effort(),
                    "supported_reasoning_efforts": model.supported_reasoning_levels,
                    "max_concurrent_subagents": target.subagent_limit,
                    "updatable": updatable,
                }))));
            };

            let destination = match session
                .services
                .thread_extension_data
                .get::<Arc<dyn ThreadSettingsPersistence>>()
            {
                Some(store) => (!turn.config.ephemeral)
                    .then(|| SettingsDestination::Thread(Arc::clone(store.as_ref()))),
                None => turn
                    .config
                    .config_layer_stack
                    .get_user_config_file()
                    .cloned()
                    .map(SettingsDestination::User),
            };
            // A failed Save leaves the increase live. Allow a fresh proposal
            // to save that value without requiring another increase.
            let minimum_limit = match (local, target.subagent_limit) {
                (None, Some(current))
                    if destination.is_some()
                        && proposal
                            .max_concurrent_subagents
                            .is_some_and(|next| next.get() == current) =>
                {
                    current
                }
                (None, Some(current)) => current.saturating_add(1),
                _ => 1,
            };
            proposal.validate(&target, &updatable, local, minimum_limit)?;
            let mut response = session
                .request_elicitation(
                    turn,
                    McpServerKey::unscoped(Self::NAMESPACE),
                    RequestId::String(invocation.call_id.to_string().into()),
                    proposal.confirmation(&target, destination.as_ref(), minimum_limit),
                    Some(&target),
                )
                .await
                .filter(|reply| reply.action == ElicitationAction::Accept)
                .and_then(|reply| reply.content)
                .unwrap_or_default();
            let scope = response
                .as_object_mut()
                .and_then(|fields| fields.remove("scope"));
            let defaults = match (scope.as_ref().and_then(Value::as_str), destination) {
                (Some("now"), _) => None,
                (Some(value), Some(destination)) if value == destination.scope() => {
                    Some(destination)
                }
                _ => {
                    return Ok(boxed_tool_output(JsonToolOutput::new(json!({
                        "updated": null,
                        "reason": "No change was approved. Do not ask again unless requested.",
                    }))));
                }
            };

            // The user can edit values, but cannot add or omit a proposed field.
            let change: ProposedSettings = serde_json::from_value(response)
                .map_err(|_| RespondToModel("Invalid settings confirmation.".into()))?;
            if change.reasoning_effort.is_some() != proposal.reasoning_effort.is_some()
                || change.max_concurrent_subagents.is_some()
                    != proposal.max_concurrent_subagents.is_some()
            {
                return Err(RespondToModel(
                    "The confirmed fields do not match the proposal.".into(),
                ));
            }
            change.validate(&target, &updatable, local, minimum_limit)?;
            let save_for_thread = matches!(defaults, Some(SettingsDestination::Thread(_)));

            // Once applied, finish the save and notify the client even if the
            // caller drops its Code Mode cell during the write.
            let session = Arc::clone(session);
            let mut result = json!({
                "updated": change,
                "scope": "This session, including later turns until the chat unloads.",
                "saved_as_default": false,
            });
            if change.max_concurrent_subagents.is_some() && admission.is_some() {
                result["scope"] = json!("This hosted multi-agent session, including later turns.");
            }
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
                    result["default_scope"] = if save_for_thread {
                        json!("This chat, including after reopening.")
                    } else {
                        json!("User config. More specific settings can override these defaults.")
                    };
                }
                SettingsOutcome::SaveFailed => {
                    result["warning"] = json!(
                        "Applied for this session, but could not confirm the defaults were saved. Tell the user."
                    );
                }
            }
            Ok(boxed_tool_output(JsonToolOutput::new(result)))
        })
    }
}

impl CoreToolRuntime for ConfigTool {}
