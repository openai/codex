use crate::FeatureConfig;
use crate::FeatureToml;
use codex_network_policy_types::CredentialProviderConfig;
use codex_protocol::openai_models::ReasoningEffort;
use codex_utils_redacted_string::RedactedString;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;

/// Connection settings for a remote message board.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoteMessageBoardConfigToml {
    pub url: String,
    /// Board credential supplied directly by a runtime config override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bearer_token: Option<RedactedString>,
    /// Read the credential from this environment variable instead of bearer_token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bearer_token_env_var: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolRegistryConfigToml {
    /// Fail the turn when multiple tools share the same effective name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_on_tool_collisions: Option<bool>,
    /// Include authoritative tool information in per-turn request metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_metadata_includes_tool_info: Option<bool>,
}

/// Controls which agents can send async user messages and how they call the tool.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendMessageToUserAsyncConfigToml {
    /// Sets the root agent's feature flag, just like the plain boolean shorthand.
    /// The model catalog can still enable the tool for the root when this is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_agent: Option<bool>,
    /// Allow spawned subagents to use the tool independently of `root_agent`
    /// and the model catalog. Defaults to false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagents: Option<bool>,
    /// Keep async user messages top-level only (default). Set to false to follow the session's tool mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direct_only: Option<bool>,
}

impl FeatureConfig for SendMessageToUserAsyncConfigToml {
    fn enabled(&self) -> Option<bool> {
        self.root_agent
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeModeConfigToml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Default yield timeout for code-mode exec calls, in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_exec_yield_time_ms: Option<u64>,
    /// Show handler duration, code-mode host duration, and harness overhead
    /// in each code-mode cell response.
    /// Experimental: this option and the response format may change or be removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experimental_show_cell_overhead: Option<bool>,
    /// Maximum UTF-8 bytes per rendered tool input type, with a 16,000-byte minimum and default.
    /// For ordinary MCP tools, this is also at least their server's explicitly configured input limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_input_schema_max_bytes: Option<NonZeroUsize>,
    /// Exact tool namespaces to omit from the code-mode nested tool surface.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_tool_namespaces: Option<Vec<String>>,
    /// Exact tool namespaces to expose only as direct model tools.
    /// These tools bypass deferral, remain top-level in code-mode-only sessions, and are omitted
    /// from the nested code-mode tool surface.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direct_only_tool_namespaces: Option<Vec<String>>,
}

impl FeatureConfig for CodeModeConfigToml {
    fn enabled(&self) -> Option<bool> {
        self.enabled
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeModeHostConfigToml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Keep code mode fail-closed when the standalone host is unavailable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_in_process_fallback: Option<bool>,
}

impl FeatureConfig for CodeModeHostConfigToml {
    fn enabled(&self) -> Option<bool> {
        self.enabled
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NonPrefixedMcpToolNamesConfigToml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// MCP servers whose tools should omit the legacy `mcp__` namespace prefix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_names: Option<Vec<String>>,
}

impl FeatureConfig for NonPrefixedMcpToolNamesConfigToml {
    fn enabled(&self) -> Option<bool> {
        self.enabled
    }
}

/// Optional conversation sources available to the Guardian v2 classifier.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GuardianV2TranscriptSource {
    ToolCalls,
    ToolOutputs,
    Reasoning,
}

/// Bounds and optional sources for the Guardian v2 conversation transcript.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuardianV2TranscriptConfigToml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<GuardianV2TranscriptSource>>,
    /// Include recent screenshots from messages and configured tool outputs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_images: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 100, max = 100000))]
    pub max_message_entry_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 100, max = 100000))]
    pub max_tool_entry_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 100, max = 100000))]
    pub max_message_transcript_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 100, max = 100000))]
    pub max_tool_transcript_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub max_recent_non_user_entries: Option<usize>,
}

/// Optional tool-call categories available to the Guardian v2 classifier.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuardianV2ReviewScopeConfigToml {
    /// Restrict asynchronous classification and fast approvals to browser and computer-use tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub computer_use_only: Option<bool>,
    /// Include sandboxed shell command calls in Guardian v2 classification.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandboxed_exec_commands: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuardianElasticSectionConfigToml {
    /// Exact Code Mode tool names for the transcript_selected_exec_results section.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nested_tool_names: Vec<String>,
    pub min_total_section_tokens: usize,
    pub max_section_entry_tokens: usize,
    /// Upper bound for the section's allocation.
    /// Omit to use the global request budget as the upper bound.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_total_section_tokens: Option<usize>,
}

/// User-configurable prompt, approval, and context settings for Guardian v2.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuardianV2ConfigToml {
    /// Asynchronous scoring follows synchronous budgeting by default. Set false to use fixed limits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub async_elastic_budgeting: Option<bool>,
    /// Deprecated and ignored. Use `sync_elastic_sections` with an explicit `sync_elastic_budgeting` setting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub async_elastic_sections: Option<BTreeMap<String, GuardianElasticSectionConfigToml>>,
    /// Synchronous Guardian requests use the built-in elastic budget by default.
    /// Set false for fixed budgeting or true to use `sync_elastic_sections`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_elastic_budgeting: Option<bool>,
    /// Section limits shared by synchronous review and asynchronous scoring.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_elastic_sections: Option<BTreeMap<String, GuardianElasticSectionConfigToml>>,
    /// Transcript encoding for synchronous Guardian review and asynchronous scoring. Defaults to line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_mode: Option<codex_protocol::TranscriptFormat>,
    /// Deprecated and ignored; asynchronous classification always uses conversations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub async_classifier_mode: Option<codex_protocol::openai_models::AsyncClassifierMode>,
    /// Soft reset limit for retained async history. Defaults to 100,000 tokens.
    /// If a fresh review reaches this limit, projected input may grow up to 20,000
    /// tokens beyond that review's reported usage. Even a limit of 1 can allow reuse.
    /// The model's input limit still applies.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub async_classifier_conversation_token_limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Legacy setting retained for config compatibility; the backend now controls Guardian billing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_guardian: Option<bool>,
    /// Deprecated and ignored; thread-owned Guardian context is always enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_context: Option<bool>,
    /// Persist reviewed actions and risk scores to rollout files for debugging.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persist_scores: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier_instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0.0, max = 1.0))]
    pub review_threshold: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tool_call_lag: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 100, max = 100000))]
    pub max_action_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 100, max = 100000))]
    pub max_classifier_instruction_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reuse_parent_compaction: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 100, max = 100000))]
    pub max_parent_compaction_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_scope: Option<GuardianV2ReviewScopeConfigToml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript: Option<GuardianV2TranscriptConfigToml>,
}

impl FeatureConfig for GuardianV2ConfigToml {
    fn enabled(&self) -> Option<bool> {
        self.enabled
    }
}

pub(crate) fn deserialize_guardian_v2_feature<'de, D>(
    deserializer: D,
) -> Result<Option<FeatureToml<GuardianV2ConfigToml>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    const MIN_TOKENS: usize = 100;
    const MAX_TOKENS: usize = 100_000;

    let feature = Option::<FeatureToml<GuardianV2ConfigToml>>::deserialize(deserializer)?;
    let Some(FeatureToml::Config(config)) = feature.as_ref() else {
        return Ok(feature);
    };

    if let Some(threshold) = config.review_threshold
        && (!threshold.is_finite() || !(0.0..=1.0).contains(&threshold))
    {
        return Err(serde::de::Error::custom(
            "Guardian v2 review_threshold must be between 0.0 and 1.0",
        ));
    }

    let transcript = config.transcript.as_ref();
    if config.async_classifier_conversation_token_limit == Some(0) {
        return Err(serde::de::Error::custom(
            "Guardian v2 async_classifier_conversation_token_limit must be positive",
        ));
    }
    let message_entry = transcript.and_then(|value| value.max_message_entry_tokens);
    let tool_entry = transcript.and_then(|value| value.max_tool_entry_tokens);
    let message_total = transcript.and_then(|value| value.max_message_transcript_tokens);
    let tool_total = transcript.and_then(|value| value.max_tool_transcript_tokens);
    for (field, tokens) in [
        ("max_action_tokens", config.max_action_tokens),
        (
            "max_classifier_instruction_tokens",
            config.max_classifier_instruction_tokens,
        ),
        (
            "max_parent_compaction_tokens",
            config.max_parent_compaction_tokens,
        ),
        ("transcript max_message_entry_tokens", message_entry),
        ("transcript max_tool_entry_tokens", tool_entry),
        ("transcript max_message_transcript_tokens", message_total),
        ("transcript max_tool_transcript_tokens", tool_total),
    ] {
        if let Some(tokens) = tokens
            && !(MIN_TOKENS..=MAX_TOKENS).contains(&tokens)
        {
            return Err(serde::de::Error::custom(format!(
                "Guardian v2 {field} must be between {MIN_TOKENS} and {MAX_TOKENS} tokens"
            )));
        }
    }

    if transcript
        .and_then(|value| value.max_recent_non_user_entries)
        .is_some_and(|count| count == 0)
    {
        return Err(serde::de::Error::custom(
            "Guardian v2 transcript max_recent_non_user_entries must be positive",
        ));
    }

    for (kind, entry, total) in [
        ("message", message_entry, message_total),
        ("tool", tool_entry, tool_total),
    ] {
        if let (Some(entry), Some(total)) = (entry, total)
            && entry > total
        {
            return Err(serde::de::Error::custom(format!(
                "Guardian v2 transcript max_{kind}_entry_tokens must not exceed max_{kind}_transcript_tokens"
            )));
        }
    }

    Ok(feature)
}

/// User-configurable settings for Guardian V3.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuardianV3ConfigToml {
    /// Maximum evidence per root shadow board in MiB. Defaults to 32. Ignored in project config.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shadow_board_limit_mib: Option<NonZeroU32>,
    /// Defaults to true for shadow boards and false for live boards. False disables shadow reviews.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_board_in_memory: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Run shadow reviews alongside Guardian V2 without changing approval decisions. Ignored in project config.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shadow_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub housekeeper: Option<GuardianV3HousekeeperConfigToml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<GuardianV3ReviewerConfigToml>,
    /// Maximum estimated tokens per custom routing or retrieval prompt. Unset means uncapped. Ignored in project config.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_instruction_tokens: Option<usize>,
    /// Percentages of eligible shadow roots. Must total 100. Defaults to all dedicated turns.
    /// Ignored in project config. Does not enable shadow reviews.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_variant_split: Option<GuardianV3ShadowVariantSplit>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuardianV3ShadowVariantSplit {
    #[schemars(range(min = 0, max = 100))]
    pub dedicated_turn: u8,
    #[schemars(range(min = 0, max = 100))]
    pub persistent: u8,
}

pub(crate) fn deserialize_guardian_v3_feature<'de, D>(
    deserializer: D,
) -> Result<Option<FeatureToml<GuardianV3ConfigToml>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let feature = Option::<FeatureToml<GuardianV3ConfigToml>>::deserialize(deserializer)?;
    if let Some(FeatureToml::Config(config)) = &feature
        && let Some(split) = config.shadow_variant_split
        && split.dedicated_turn.checked_add(split.persistent) != Some(100)
    {
        return Err(serde::de::Error::custom(
            "features.guardianv3.shadow_variant_split percentages must sum to 100",
        ));
    }
    Ok(feature)
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuardianV3HousekeeperConfigToml {
    /// Guidance for grouping originals into channels and describing their topics. Ignored in project config.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routing_instructions: Option<String>,
    /// Size limit for one routing batch. Defaults to 100,000 estimated tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_limit: Option<GuardianV3HousekeeperBatchLimit>,
    /// Time budget for routing one batch, in milliseconds. Defaults to 90,000.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_timeout_ms: Option<NonZeroU32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(
    tag = "mode",
    content = "limit",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum GuardianV3HousekeeperBatchLimit {
    /// Estimated tokens in the serialized channel catalog and new evidence.
    Tokens(NonZeroU32),
    /// Number of new evidence records, counting each tool call and result separately.
    Messages(NonZeroU32),
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuardianV3ReviewerConfigToml {
    /// Guidance for searching the Guardian board and managing channel subscriptions. Ignored in project config.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retrieval_instructions: Option<String>,
}

impl FeatureConfig for GuardianV3ConfigToml {
    fn enabled(&self) -> Option<bool> {
        self.enabled
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MultiAgentV2ConfigToml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub max_concurrent_threads_per_session: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = 3600000))]
    pub min_wait_timeout_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = 3600000))]
    pub max_wait_timeout_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = 3600000))]
    pub default_wait_timeout_ms: Option<i64>,
    /// Deprecated compatibility field. Its value is ignored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_hint_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_hint_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_agent_usage_hint_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_usage_hint_text: Option<String>,
    /// Overrides inherited developer instructions for subagents without role-specific instructions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_developer_instructions: Option<String>,
    /// Preserve the parent's model-visible history on full forks and append child instructions.
    /// Defaults to true. Legacy compaction without a reusable context baseline still rebuilds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preserve_fork_prefix: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multi_agent_mode_hint_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 64), regex(pattern = r"^[a-zA-Z0-9_-]+$"))]
    pub tool_namespace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hide_spawn_agent_metadata: Option<bool>,
    /// Adds an optional `environment_ids` argument to `spawn_agent` so the parent
    /// can choose which of its execution environments the child inherits.
    /// Defaults to false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expose_spawn_agent_environment_ids: Option<bool>,
    /// Exposes `model` and `reasoning_effort` on the multi-agent v2 spawn tool and adds
    /// corresponding guidance to root and subagent usage hints.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expose_spawn_agent_model_overrides: Option<bool>,
    /// Allow V1 and V2 `spawn_agent` to select a `service_tier` for one child. Defaults to false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expose_spawn_agent_service_tier: Option<bool>,
    /// Expose the multi-agent v2 `wait_agent` tool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_agent_enabled: Option<bool>,
    /// Let a subagent finish its current output item while cancelling tools immediately.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interrupt_at_item_boundary: Option<bool>,
    /// Hide native multi-agent tools while retaining the V2 runtime for host-provided tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_native_tools: Option<bool>,
    /// Disable direct messages. V2 still delivers child results automatically. V3 workers need `post` to report results.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_direct_message: Option<bool>,
    /// Keep the message board in memory for a training session, including ephemeral sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_board_in_memory: Option<bool>,
    /// Use a session-scoped remote board instead of local storage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_board_remote: Option<RemoteMessageBoardConfigToml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub non_code_mode_only: Option<bool>,
}

impl FeatureConfig for MultiAgentV2ConfigToml {
    fn enabled(&self) -> Option<bool> {
        self.enabled
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContextManagementConfigToml {
    /// Enables experimental context management.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experimental_mode: Option<bool>,
}

impl FeatureConfig for ContextManagementConfigToml {
    fn enabled(&self) -> Option<bool> {
        self.experimental_mode
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TokenBudgetConfigToml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Whether to expose the built-in history and notes extension.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_history_notes_extension: Option<bool>,
    /// Render the context window and its hints as an agent.thread_hint tool output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window_as_tool_output: Option<bool>,
    /// Number of tokens remaining before auto-compaction when the wrap-up reminder is emitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub reminder_threshold_tokens: Option<i64>,
    /// Reminder template. `{n_remaining}` is replaced with the tokens remaining before
    /// auto-compaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 2000))]
    pub reminder_message_template: Option<String>,
    /// Guidance appended to the context-window metadata in a developer message.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 2000))]
    pub guidance_message: Option<String>,
    /// Developer message sampled before an automatic context-window rollover.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 2000))]
    pub auto_compact_fallback_prompt: Option<String>,
    /// Additional tokens available after the compaction threshold for fallback note-taking.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub auto_compact_fallback_buffer_tokens: Option<i64>,
}

impl FeatureConfig for TokenBudgetConfigToml {
    fn enabled(&self) -> Option<bool> {
        self.enabled
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RolloutBudgetConfigToml {
    /// Stop when the shared budget is exhausted. Defaults to true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enforce_limit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    // TODO: Remove limit_tokens once clients write limit_budget and persisted thread configs have migrated.
    /// Positive whole-token allowance. Set either limit_tokens or limit_budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub limit_tokens: Option<i64>,
    /// Positive, finite allowance in budget units. Set either limit_tokens or limit_budget.
    /// Spending exactly this amount is allowed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "positive_budget_limit_schema")]
    pub limit_budget: Option<f64>,
    /// Restate the balance when a thread starts or its context is compacted.
    /// Defaults to true. Set false with an empty threshold list for no budget reminders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reminder_at_context_start: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Remaining weighted-token values that trigger reminders when crossed.
    pub reminder_at_remaining_tokens: Option<Vec<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0.0))]
    pub sampling_token_weight: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0.0))]
    pub prefill_token_weight: Option<f64>,
}

fn positive_budget_limit_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    let mut schema = f64::json_schema(generator).into_object();
    schema.number().exclusive_minimum = Some(0.0);
    schema.into()
}

impl FeatureConfig for RolloutBudgetConfigToml {
    fn enabled(&self) -> Option<bool> {
        self.enabled
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CurrentTimeSource {
    #[default]
    System,
    External,
}

/// Which inference boundaries may receive current-time reminders.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CurrentTimeReminderDeliveryMode {
    /// Allow a reminder before any inference request once the interval is due.
    #[default]
    AnyInference,
    /// Allow reminders after user input or tool output; new context windows still force one.
    AfterUserOrToolOutput,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrentTimeReminderConfigToml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reminder_interval_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock_source: Option<CurrentTimeSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_mode: Option<CurrentTimeReminderDeliveryMode>,
    /// Expose the input-interruptible `clock.sleep` tool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sleep_tool: Option<bool>,
}

impl FeatureConfig for CurrentTimeReminderConfigToml {
    fn enabled(&self) -> Option<bool> {
        self.enabled
    }
}

/// How the sleep tool is selected when its feature gate is enabled.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SleepToolMode {
    /// Preserve the existing model and legacy clock configuration defaults.
    #[default]
    ModelDriven,
    /// Register sleep regardless of the model or legacy clock configuration.
    AlwaysOn,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SleepToolConfigToml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<SleepToolMode>,
}

impl FeatureConfig for SleepToolConfigToml {
    fn enabled(&self) -> Option<bool> {
        self.enabled
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemovedAppsMcpPathOverrideConfigToml {
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NetworkProxyConfigToml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_socks5: Option<bool>,
    /// Route outbound TCP from managed Linux sandbox commands through the managed SOCKS5 proxy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transparent_tcp: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socks_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_socks5_udp: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_upstream_proxy: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dangerously_allow_non_loopback_proxy: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dangerously_allow_all_unix_sockets: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<NetworkProxyModeToml>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domains: Option<BTreeMap<String, NetworkProxyDomainPermissionToml>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unix_sockets: Option<BTreeMap<String, NetworkProxyUnixSocketPermissionToml>>,
    /// Permits local servers and direct host-loopback connections and skips the proxy's
    /// additional private-network destination checks. Proxy domain rules still apply.
    /// Defaults to true for MXC, which cannot enforce false; otherwise defaults to false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_local_binding: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential_broker: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credentials: Option<BTreeMap<String, CredentialProviderConfig>>,
}

impl FeatureConfig for NetworkProxyConfigToml {
    fn enabled(&self) -> Option<bool> {
        self.enabled
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum NetworkProxyModeToml {
    Limited,
    Full,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum NetworkProxyDomainPermissionToml {
    Allow,
    Deny,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum NetworkProxyUnixSocketPermissionToml {
    Allow,
    Deny,
}

/// Background compaction settings. A threshold alone does not enable the feature.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AsyncCompactionConfigToml {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Percentage of the model's full context window that starts background compaction.
    /// Defaults to 65; valid values are 1–100, including when disabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 100))]
    pub model_async_compact_threshold_percent: Option<u8>,
}

impl FeatureConfig for AsyncCompactionConfigToml {
    fn enabled(&self) -> Option<bool> {
        self.enabled
    }
}
