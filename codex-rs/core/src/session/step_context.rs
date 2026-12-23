//! Request-scoped settings and capabilities, with live grants bound to the originating turn.

use std::sync::Arc;
use std::sync::OnceLock;

use crate::agents_md::LoadedAgentsMd;
use crate::config::TokenBudgetConfig;
use crate::environment_selection::ResolveEnvError;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::environment_selection::TurnEnvironmentState;
use crate::realtime_conversation::RealtimeConversationSnapshot;
use crate::session::step_settings::ResolvedStepSettings;
use crate::session::turn_context::TurnContext;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::router::ToolRouter;
use codex_environment_id::EnvironmentNames;
use codex_extension_api::AgentMessageRenderer;
use codex_extension_api::ExtensionData;
use codex_features::Feature;
use codex_file_system::EnvironmentAccess;
use codex_mcp::McpBinding;
use codex_model_provider_info::AMAZON_BEDROCK_PROVIDER_ID;
use codex_model_provider_info::AMAZON_BEDROCK_RUNTIME_PROVIDER_ID;
use codex_model_provider_info::GCP_PROVIDER_ID;
use codex_otel::SessionTelemetry;
use codex_plugin::ExecutorPluginHookSource;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::config_types::ModeKind;
use codex_protocol::items::AgentMessageFormat;
use codex_protocol::items::ModelInvocationContext;
use codex_protocol::openai_models::PersistentTurnBudget;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::TurnContextItem;
use tokio_util::sync::CancellationToken;

/// Scoped to one sampling attempt so a yielded cell cannot stop a later batch.
#[derive(Default)]
pub(crate) struct WorkerSelfStop {
    pub(crate) requested: OnceLock<()>,
    /// The worker must see a failed send regardless of which tool finishes first.
    pub(crate) send_failed: OnceLock<()>,
}

/// Request-scoped state that may change between model sampling requests.
#[derive(Clone)]
pub(crate) struct StepContext {
    /// Response that dispatched this step's tools, pinned for deferred invocations.
    pub(crate) source_response_id: OnceLock<String>,
    /// Input prefix captured for this normal inference attempt, acknowledged with its output.
    pub(crate) sampled_through_sequence: Option<u64>,
    /// Input origin frozen when sampling begins; unrelated steers cannot retarget an issued tool.
    pub(crate) native_realtime_origin: codex_extension_api::NativeRealtimeOrigin,
    /// Only tools from this V3 sampling attempt can stop its automatic follow-up.
    pub(crate) worker_self_stop: Option<Arc<WorkerSelfStop>>,
    /// Final serving value for this invocation; retained by its code cell across waits.
    pub(crate) serving_assessment: Option<Arc<crate::guardian::ServingAssessment>>,
    /// Existing serving review flag, retained only for shadow logging.
    pub(crate) guardian_probe: Option<bool>,
    pub(crate) hook_rewrote_input: bool,
    pub(crate) turn: Arc<TurnContext>,
    /// Cancels work owned by this turn, independently of steers or session shutdown.
    pub(crate) turn_cancellation: CancellationToken,
    /// Preempts this request and yields its code-mode observations when user input arrives.
    pub(crate) preempt: Option<CancellationToken>,
    /// Realtime call activity and instructions captured for this sampling request.
    pub(crate) realtime: RealtimeConversationSnapshot,
    /// One immutable settings version captured before request preparation.
    pub(crate) settings: Arc<ResolvedStepSettings>,
    /// None until the first Plan turn. Carried into replacement context during compaction.
    pub(crate) active_collaboration_mode: Option<ModeKind>,
    /// Frozen turn preferences resolved against this step's captured model.
    pub(crate) token_budget: Option<TokenBudgetConfig>,
    /// Telemetry context tagged with this sampling request's model.
    pub(crate) session_telemetry: SessionTelemetry,
    pub(crate) environments: TurnEnvironmentSnapshot,
    /// Lookup retained by yielded cells. Parent names come first, then child-only names.
    /// Use the corresponding snapshot to check which environments are selected.
    pub(crate) environment_names: EnvironmentNames,
    /// Child bindings captured with this step; configured-only when opted in.
    pub(crate) inherited_environments: TurnEnvironmentSnapshot,
    /// Admitted executor hooks bound to this step's discovery, plugin policy, and MCP routing.
    pub(crate) executor_hook_sources: Vec<ExecutorPluginHookSource>,
    /// Keeps the extension inputs used to build this step's tools for its World State as well.
    pub(crate) extension_data: Arc<ExtensionData>,
    /// The exact MCP connections, configuration, and catalog captured for this step.
    pub(crate) mcp: Arc<McpBinding>,
    /// The finalized tool plan advertised and executed for this exact sampling request.
    pub(crate) tool_router: Arc<ToolRouter>,
    /// The canonical AGENTS.md value observed with this environment snapshot.
    pub(crate) loaded_agents_md: Option<Arc<LoadedAgentsMd>>,
    /// Selected after prompt preparation and shared across retries of this request.
    pub(crate) renderer: Option<Arc<AgentMessageRenderer>>,
}

impl StepContext {
    /// Inspection and waiting also accept selected executors that are still starting.
    pub(crate) fn selected_environment(&self, name: &str) -> Option<&TurnEnvironmentState> {
        self.environments.get_by_name(&self.environment_names, name)
    }

    /// Only model input uses these names. Execution and grants keep registered IDs.
    pub(crate) fn resolve_env(
        &self,
        target: Option<&str>,
    ) -> Result<&TurnEnvironment, ResolveEnvError> {
        self.environments
            .resolve_model_env(&self.environment_names, target)
    }

    pub(crate) fn environment_name(
        &self,
        env: &TurnEnvironment,
    ) -> Result<String, ResolveEnvError> {
        self.environment_names
            .display(&env.selection.environment_id)
            .ok_or(ResolveEnvError::NoSelection)
    }

    pub(super) fn token_budget_enabled(&self) -> bool {
        self.turn.config.features.enabled(Feature::TokenBudget)
            && self.settings.model_info.resolved_context_window().is_some()
    }

    /// History and Notes identify windows even when compaction uses summaries.
    pub(super) fn needs_window_identity(&self) -> bool {
        self.token_budget_enabled() || self.turn.config.history_notes().enabled()
    }

    pub(super) fn persistent_turn_budget(&self) -> Option<&PersistentTurnBudget> {
        if self.turn.root_capabilities_restricted
            || self.settings.effective_reasoning_effort() != Some(ReasoningEffort::Persistent)
        {
            return None;
        }
        ResolvedModelMessages::from_model(&self.settings.model_info).persistent_turn_budget()
    }

    /// A hook rewrite retains the call ID, so even later scores for that ID cover the old action.
    pub(crate) fn mark_hook_input_rewritten(&mut self) {
        self.serving_assessment = None;
        self.guardian_probe = None;
        self.hook_rewrote_input = true;
    }

    /// Feature that selects the tool layout of new windows on this route.
    pub(crate) fn incremental_tools_feature(&self) -> Option<Feature> {
        if self.settings.model_info.use_responses_lite {
            Some(Feature::IncrementalTools)
        } else {
            match self.turn.config.model_provider_id.as_str() {
                AMAZON_BEDROCK_PROVIDER_ID | AMAZON_BEDROCK_RUNTIME_PROVIDER_ID => {
                    Some(Feature::IncrementalToolsLegacy)
                }
                // Custom Vertex catalogs can still use regular Responses with tools in history.
                GCP_PROVIDER_ID => Some(Feature::IncrementalTools),
                _ => None,
            }
        }
    }

    /// Whether new context windows should record tool declarations in history.
    pub(crate) fn incremental_tools_enabled(&self) -> bool {
        self.incremental_tools_feature()
            .is_some_and(|feature| self.turn.config.features.enabled(feature))
    }

    /// Pairs the step's environments with access using current session and originating-turn grants.
    pub(crate) fn environments(&self) -> Vec<(&TurnEnvironment, impl EnvironmentAccess + '_)> {
        self.environments
            .turn_environments()
            .map(|environment| (environment, self.fs_accessor(environment)))
            .collect()
    }

    pub(crate) fn fs_accessor<'a>(
        &self,
        environment: &'a TurnEnvironment,
    ) -> impl EnvironmentAccess + 'a + use<'a> {
        let grants = self
            .turn
            .granted_permissions(&environment.selection.environment_id);
        environment.fs_accessor(grants)
    }

    /// Persist the context captured for this request, even after a live update.
    pub(crate) fn to_turn_context_item(&self) -> TurnContextItem {
        let mut item = self.turn.context_item_with_mode(
            self.active_collaboration_mode
                .map(|_| self.settings.effective_collaboration_mode()),
        );
        item.realtime_active = Some(self.realtime.active);
        item
    }

    pub(crate) fn model_context(&self) -> ModelInvocationContext {
        ModelInvocationContext {
            model_slug: self.settings.model_info.slug.clone(),
            reasoning_effort: self
                .settings
                .effective_reasoning_effort()
                .map(|effort| effort.to_string()),
        }
    }

    pub(crate) fn message_renderer_format(&self) -> Option<AgentMessageFormat> {
        self.renderer.as_ref().map(|renderer| renderer.format)
    }

    pub(crate) fn message_renderer(&self) -> Option<(&AgentMessageRenderer, &CancellationToken)> {
        Some((self.renderer.as_deref()?, &self.turn_cancellation))
    }
}
