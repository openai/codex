//! Resolves model-owned messages from catalog values and bundled defaults.
//! Resolution preserves sparse catalog data and source identity, with family-specific validation.
//! Prompt composition and runtime settings remain with consumers; each accessor
//! selects and resolves only the requested message family.

use codex_protocol::openai_models::CodeModeToolMessages;
use codex_protocol::openai_models::ConfirmationPolicies;
use codex_protocol::openai_models::IndirectDescriptionPrefixes;
use codex_protocol::openai_models::McpResourceToolMessages;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelMessages;
use codex_protocol::openai_models::PersistentTurnBudget;
use codex_protocol::openai_models::ToolDescriptionPrefixes;
use codex_protocol::openai_models::ToolMessage;
use codex_utils_cached_str::CodexCachedStr;
use permissions::ResolvedApprovalMessages;
use permissions::ResolvedPermissionMessages;

mod apps;
mod collaboration;
mod guardian;
mod incremental_tools;
mod multi_agent;
pub(crate) mod permissions;
mod plugins;

pub use apps::ResolvedAppsInstructions;
pub use collaboration::ResolvedCollaborationModeMessages;
pub use guardian::ResolvedAutoReviewMessages;
pub use incremental_tools::ResolvedIncrementalToolMessages;
pub use multi_agent::ResolvedMultiAgentMessages;
pub use plugins::ResolvedGenericPluginMessages;
pub use plugins::ResolvedPluginRecommendationMessages;
pub use plugins::ResolvedSelectedPluginMessages;

/// Text together with whether it was supplied by the catalog, even when it equals the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedMessage<'a> {
    Catalog(&'a str),
    Bundled(&'static str),
}

impl<'a> ResolvedMessage<'a> {
    pub(crate) fn new(catalog: Option<&'a str>, bundled: &'static str) -> Self {
        catalog.map_or(Self::Bundled(bundled), Self::Catalog)
    }

    pub fn text(self) -> &'a str {
        match self {
            Self::Catalog(text) | Self::Bundled(text) => text,
        }
    }

    pub fn catalog_override(self) -> Option<&'a str> {
        match self {
            Self::Catalog(text) => Some(text),
            Self::Bundled(_) => None,
        }
    }
}

const REQUEST_USER_INPUT_ASYNC_DESCRIPTION: &str = "Ask the user one or more questions during ongoing work. Use this tool only to request missing information, preferences, constraints, clarification, or approval. The tool returns immediately without ending the turn or waiting for a reply; any reply arrives asynchronously as a new user message. Keep questions concise, self-contained, and easy to understand, using a level of detail appropriate to the user and task. The UI always allows a free-text answer, including when suggested options are provided. A preselected option is not submitted automatically.";
const REMINDER_MESSAGE_TEMPLATE: &str = concat!(
    "Your context window is nearly exhausted (only {n_remaining} tokens remaining) and will be automatically reset for you soon. ",
    "Once reset, message items in current context window will be cleared in the new window, but notes and history items will be persistent across windows."
);
const PERSISTENT_INSTRUCTIONS: &str = include_str!("../templates/persistent_mode.md");
const CONTENT_FILTER_GUIDANCE: &str = "Your previous response was blocked by a content filter. Do not treat this as a transient failure or try to reproduce or work around the blocked content through repeated attempts, altered formatting, splitting, encoding, tools, subagents, or later wakes. Briefly explain the limitation and offer a permitted alternative. Continue unrelated authorized work.";
const MAX_CONTENT_FILTER_GUIDANCE_BYTES: usize = 512;
const MAX_ASYNC_COMPACTION_MESSAGE_BYTES: usize = 512;
const DEFAULT_DESCRIPTION_PREFIX_BUDGET_BYTES: usize = 512;

/// Resolves model-owned text from catalog overrides or bundled defaults, one family at a time.
///
/// The view borrows the consumer's captured model metadata without resolving any families.
/// Missing values select bundled text or retain delegation to consumer-owned settings.
/// Explicit empty strings remain overrides unless a message family validates them.
#[derive(Debug, Clone, Copy)]
pub struct ResolvedModelMessages<'a> {
    catalog_messages: Option<&'a ModelMessages>,
}

impl<'a> ResolvedModelMessages<'a> {
    /// Borrows messages from the selected model; absent catalog values still use defaults.
    pub fn from_model(model_info: &'a ModelInfo) -> Self {
        Self {
            catalog_messages: model_info.model_messages.as_ref(),
        }
    }

    /// Resolves only bundled defaults, independently of any selected model.
    pub fn bundled() -> Self {
        Self {
            catalog_messages: None,
        }
    }

    /// Resolves the literal instruction template, preserving missing values.
    pub fn instructions_template(&self) -> Option<&'a str> {
        self.catalog_messages
            .and_then(|messages| messages.instructions_template.as_deref())
    }

    /// Resolves bounded literal Apps wording; callers retain availability and feature gates.
    pub fn apps_usage_instructions(&self, mcp_server_name: &str) -> ResolvedAppsInstructions {
        ResolvedAppsInstructions::new(
            self.catalog_messages
                .and_then(|messages| messages.apps.as_ref()),
            mcp_server_name,
        )
    }

    /// Resolves approval messages and their bundled alternatives.
    pub(crate) fn approvals(self) -> ResolvedApprovalMessages<'a> {
        ResolvedApprovalMessages::new(
            self.catalog_messages
                .and_then(|messages| messages.approvals.as_ref()),
        )
    }

    /// Resolves permission templates without preparing runtime permission facts.
    pub(crate) fn permissions(self) -> ResolvedPermissionMessages<'a> {
        ResolvedPermissionMessages::new(
            self.catalog_messages
                .and_then(|messages| messages.permissions.as_ref()),
        )
    }

    /// Resolves mode overrides while retaining bundled alternatives and absent values.
    pub fn collaboration_modes(&self) -> ResolvedCollaborationModeMessages<'a> {
        ResolvedCollaborationModeMessages::new(
            self.catalog_messages
                .and_then(|messages| messages.collaboration_modes.as_ref()),
        )
    }

    /// Resolves multi-agent messages while preserving their catalog or bundled source.
    pub fn multi_agent(&self) -> ResolvedMultiAgentMessages<'a> {
        ResolvedMultiAgentMessages::new(
            self.catalog_messages
                .and_then(|messages| messages.multi_agent.as_ref()),
            codex_protocol::protocol::MultiAgentVersion::V2,
        )
    }

    /// Resolves auto-review policy messages and rejection/timeout instructions.
    pub fn auto_review(&self) -> ResolvedAutoReviewMessages<'a> {
        ResolvedAutoReviewMessages::new(
            self.catalog_messages
                .and_then(|messages| messages.auto_review.as_ref()),
        )
    }

    /// Resolves classifier instructions from catalog text or the bundled default.
    pub fn guardian_classifier_instructions(&self) -> &'a str {
        guardian::classifier_instructions(self.catalog_messages)
    }

    /// Resolves reminder text without selecting or validating runtime budget settings.
    pub fn token_budget_reminder_template(&self) -> &'a str {
        self.catalog_messages
            .and_then(|messages| messages.token_budget.as_ref())
            .map_or(REMINDER_MESSAGE_TEMPLATE, |messages| {
                messages.reminder_message_template.as_str()
            })
    }

    /// Selects native history definitions; missing fields delegate to the tool owner.
    pub fn history(self) -> Option<&'a codex_protocol::openai_models::HistoryToolMessages> {
        self.catalog_messages?.tools.as_ref()?.history.as_ref()
    }

    /// Selects native notes definitions; missing fields delegate to the tool owner.
    pub fn notes(self) -> Option<&'a codex_protocol::openai_models::NotesToolMessages> {
        self.catalog_messages?.tools.as_ref()?.notes.as_ref()
    }

    /// Selects context-window control definitions independently of runtime tool names.
    pub fn context_management(
        self,
    ) -> Option<&'a codex_protocol::openai_models::ContextManagementToolMessages> {
        self.catalog_messages?
            .tools
            .as_ref()?
            .context_management
            .as_ref()
    }

    /// Resolves optional confirmation policies, leaving missing values to actor defaults.
    pub fn confirmation_policies(&self) -> Option<&'a ConfirmationPolicies> {
        self.catalog_messages
            .and_then(|messages| messages.confirmation_policies.as_ref())
    }

    /// Selects overrides for the freeform asynchronous message tool.
    pub fn send_message_to_user_async(self) -> Option<&'a ToolMessage> {
        self.catalog_messages?
            .tools
            .as_ref()?
            .send_message_to_user_async
            .as_ref()
    }

    /// Resolves the asynchronous user-input tool description.
    pub fn request_user_input_async_description(&self) -> &'a str {
        self.catalog_messages
            .and_then(|messages| messages.tools.as_ref())
            .and_then(|tools| tools.send_user_message_async.as_ref())
            .and_then(|tool| tool.description.as_deref())
            .unwrap_or(REQUEST_USER_INPUT_ASYNC_DESCRIPTION)
    }

    /// Selects the asynchronous user-input schema; parsing belongs to the tool consumer.
    pub fn request_user_input_async_parameters_override(&self) -> Option<&'a str> {
        self.catalog_messages?
            .tools
            .as_ref()?
            .send_user_message_async
            .as_ref()?
            .parameters
            .as_deref()
    }

    /// Selects a V2 tool's static description by its name, independently of its runtime namespace.
    /// Missing text retains the tool's bundled description; an empty string replaces it.
    pub fn multi_agent_tool_description_override(&self, tool_name: &str) -> Option<&'a str> {
        self.multi_agent_tool(tool_name)?.description.as_deref()
    }

    /// Selects a V2 tool's complete parameter schema; parsing belongs to the tool consumer.
    pub fn multi_agent_tool_parameters_override(&self, tool_name: &str) -> Option<&'a str> {
        self.multi_agent_tool(tool_name)?.parameters.as_deref()
    }

    fn multi_agent_tool(self, tool_name: &str) -> Option<&'a ToolMessage> {
        self.catalog_messages
            .and_then(|messages| messages.tools.as_ref())
            .and_then(|tools| tools.multi_agent.as_ref())?
            .by_name(tool_name)
    }

    /// Selects resource helper messages; schema parsing belongs to the tool owner.
    pub fn mcp_resources(&self) -> Option<&'a McpResourceToolMessages> {
        self.catalog_messages?
            .tools
            .as_ref()?
            .mcp_resources
            .as_ref()
    }

    /// Bound the selected model's configured prefix text before resolving tool availability.
    pub fn validate_description_prefix_budget(&self) -> Result<(), String> {
        let Some(tools) = self
            .catalog_messages
            .and_then(|messages| messages.tools.as_ref())
        else {
            return Ok(());
        };
        let indirect = tools.indirect_description_prefixes.as_ref();
        let bytes: usize = [
            tools
                .functions_namespace_functions_description_prefixes
                .as_ref(),
            indirect.and_then(|prefixes| prefixes.namespaces.as_ref()),
            indirect.and_then(|prefixes| prefixes.builtin_tool_namespaces.as_ref()),
            indirect.and_then(|prefixes| prefixes.mcp_servers.as_ref()),
        ]
        .into_iter()
        .flatten()
        .flat_map(|map| map.values())
        .map(|prefix| prefix.trim().len())
        .sum();
        let limit = tools
            .description_prefix_budget_bytes
            .unwrap_or(DEFAULT_DESCRIPTION_PREFIX_BUDGET_BYTES);
        if bytes > limit {
            return Err(format!(
                "Model catalog tool description prefixes total {bytes} UTF-8 bytes, exceeding description_prefix_budget_bytes ({limit})"
            ));
        }
        Ok(())
    }

    /// Selects indirect tool guidance; tool rendering owns namespace mapping and normalization.
    pub fn indirect_description_prefixes(&self) -> Option<&'a IndirectDescriptionPrefixes> {
        self.catalog_messages?
            .tools
            .as_ref()?
            .indirect_description_prefixes
            .as_ref()
    }

    /// Selects per-function guidance restricted to the default `functions` namespace.
    pub fn functions_namespace_functions_description_prefixes(
        &self,
    ) -> Option<&'a ToolDescriptionPrefixes> {
        self.catalog_messages?
            .tools
            .as_ref()?
            .functions_namespace_functions_description_prefixes
            .as_ref()
    }

    /// Resolves bounded incremental catalog wording for an owned world-state section.
    pub fn incremental_tools(&self) -> ResolvedIncrementalToolMessages {
        ResolvedIncrementalToolMessages::new(
            self.catalog_messages
                .and_then(|messages| messages.tools.as_ref())
                .and_then(|tools| tools.incremental_tools.as_ref()),
        )
    }

    /// Selects Code Mode messages; bundled text and runtime composition belong to the tool owner.
    pub fn code_mode(&self) -> Option<&'a CodeModeToolMessages> {
        self.catalog_messages?.tools.as_ref()?.code_mode.as_ref()
    }

    /// Selects wait's complete description.
    pub fn code_mode_wait_description_override(&self) -> Option<&'a str> {
        self.code_mode()?.wait.as_ref()?.description.as_deref()
    }

    /// Selects wait's parameter schema. Exec uses a harness-owned freeform grammar.
    pub fn code_mode_wait_parameters_override(&self) -> Option<&'a str> {
        self.code_mode()?.wait.as_ref()?.parameters.as_deref()
    }

    /// Treat a blank or oversized guide as absent. Reject the whole guide because
    /// truncation can leave the model with incomplete component instructions.
    pub fn intelligent_ui_instructions(&self) -> Option<&'a CodexCachedStr> {
        const MAX_GUIDE_BYTES: usize = 32 * 1024;
        self.catalog_messages?
            .intelligent_ui_instructions
            .as_ref()
            .filter(|guide| guide.len() <= MAX_GUIDE_BYTES && !guide.trim().is_empty())
    }

    pub fn persistent_turn_budget(&self) -> Option<&'a PersistentTurnBudget> {
        self.catalog_messages?.persistent_turn_budget.as_ref()
    }

    /// Resolves persistent-mode instructions without deciding whether the mode is active.
    pub fn persistent_instructions(&self) -> &'a str {
        self.catalog_messages
            .and_then(|messages| messages.persistent_instructions.as_deref())
            .unwrap_or(PERSISTENT_INSTRUCTIONS)
    }

    /// Frame an async continuation only when both literal messages are usable.
    pub fn async_compaction_framing(&self) -> Option<(&'a str, &'a str)> {
        let messages = self.catalog_messages?.async_compaction.as_ref()?;
        let before = messages.before_suffix.as_deref()?;
        let after = messages.after_suffix.as_deref()?;
        [before, after]
            .into_iter()
            .all(|text| text.len() <= MAX_ASYNC_COMPACTION_MESSAGE_BYTES && !text.trim().is_empty())
            .then_some((before, after))
    }

    /// Resolves bounded recovery guidance, falling back without truncating instructions.
    pub fn content_filter_guidance(&self) -> &'a str {
        self.catalog_messages
            .and_then(|messages| messages.content_filter_guidance.as_deref())
            .filter(|text| {
                !text.trim().is_empty() && text.len() <= MAX_CONTENT_FILTER_GUIDANCE_BYTES
            })
            .unwrap_or(CONTENT_FILTER_GUIDANCE)
    }
}

#[cfg(test)]
#[path = "model_messages/apps_tests.rs"]
mod apps_tests;

#[cfg(test)]
#[path = "model_messages/plugins_tests.rs"]
mod plugins_tests;
