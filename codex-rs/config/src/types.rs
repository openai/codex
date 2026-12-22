//! Types used to define loaded and effective Codex configuration values.

// Note this file should generally be restricted to simple struct/enum
// definitions that do not contain business logic.

pub use crate::mcp_ema::McpEmaAuthScope;
pub use crate::mcp_ema::McpEnterpriseManagedAuthConfig;
pub use crate::mcp_ema::McpServerIdpOAuthConfig;
pub use crate::mcp_types::AppToolApproval;
pub use crate::mcp_types::McpHttpHeadersHelper;
pub use crate::mcp_types::McpServerAuth;
pub use crate::mcp_types::McpServerConfig;
pub use crate::mcp_types::McpServerDisabledReason;
pub use crate::mcp_types::McpServerEnvVar;
pub use crate::mcp_types::McpServerOAuthConfig;
pub use crate::mcp_types::McpServerToolConfig;
pub use crate::mcp_types::McpServerTransportConfig;
pub use crate::mcp_types::McpStartupReadiness;
pub use crate::mcp_types::RawMcpServerConfig;
pub use crate::shell_environment_policy::ShellEnvironmentPolicyToml;
pub use codex_protocol::config_types::AltScreenMode;
pub use codex_protocol::config_types::ApprovalsReviewer;
pub use codex_protocol::config_types::ModeKind;
pub use codex_protocol::config_types::Personality;
pub use codex_protocol::config_types::PluginsDefaultConfig;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
pub use codex_protocol::config_types::ServiceTier;
use codex_protocol::config_types::ToolExposureSurface;
pub use codex_protocol::config_types::WebSearchMode;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroU64;

use codex_utils_redacted_string::RedactedString;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

pub use crate::tui_effects::TuiEffects;
pub use crate::tui_keymap::KeybindingSpec;
pub use crate::tui_keymap::KeybindingsSpec;
pub use crate::tui_keymap::MAX_FUNCTION_KEY;
pub use crate::tui_keymap::TuiAgentsKeymap;
pub use crate::tui_keymap::TuiApprovalKeymap;
pub use crate::tui_keymap::TuiChatKeymap;
pub use crate::tui_keymap::TuiComposerKeymap;
pub use crate::tui_keymap::TuiEditorKeymap;
pub use crate::tui_keymap::TuiGlobalKeymap;
pub use crate::tui_keymap::TuiKeymap;
pub use crate::tui_keymap::TuiListKeymap;
pub use crate::tui_keymap::TuiPagerKeymap;
pub use crate::tui_keymap::TuiVimNormalKeymap;
pub use crate::tui_keymap::TuiVimOperatorKeymap;
pub use crate::tui_keymap::TuiVimSearchKeymap;
pub use crate::tui_rendering::TuiRendering;

pub const DEFAULT_OTEL_ENVIRONMENT: &str = "dev";
pub const DEFAULT_MEMORIES_MAX_ROLLOUTS_PER_STARTUP: usize = 2;
pub const DEFAULT_MEMORIES_MAX_ROLLOUT_AGE_DAYS: i64 = 10;
pub const DEFAULT_MEMORIES_MIN_ROLLOUT_IDLE_HOURS: i64 = 6;
pub const DEFAULT_MEMORIES_MIN_RATE_LIMIT_REMAINING_PERCENT: i64 = 25;
pub const DEFAULT_MEMORIES_MAX_RAW_MEMORIES_FOR_CONSOLIDATION: usize = 256;
pub const DEFAULT_MEMORIES_MAX_UNUSED_DAYS: i64 = 30;
const MIN_MEMORIES_MAX_RAW_MEMORIES_FOR_CONSOLIDATION: usize = 1;
const MAX_MEMORIES_MAX_RAW_MEMORIES_FOR_CONSOLIDATION: usize = 4096;
const MIN_MEMORIES_MAX_ROLLOUTS_PER_STARTUP: usize = 1;
const MAX_MEMORIES_MAX_ROLLOUTS_PER_STARTUP: usize = 128;

const fn default_enabled() -> bool {
    true
}

/// Prompt guidance added when the model looks up the deferred image generation tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageGenerationPromptGuidance {
    Control,
    Contextual,
    MinimalRewrite,
}

/// Resolved per-thread settings for the standalone image generation tool.
pub struct ImageGenerationSettings {
    pub provider: codex_model_provider_info::ModelProviderInfo,
    pub http_client_factory: codex_http_client::HttpClientFactory,
    pub gif_enabled: bool,
    pub per_environment_context: bool,
    pub deferred: bool,
    pub prompt_guidance: ImageGenerationPromptGuidance,
}

impl ImageGenerationSettings {
    pub const NAMESPACE: &str = "image_gen";
}

/// Last selected grouping in Agent Command Center.
#[derive(Serialize, Deserialize, Debug, Default, Copy, Clone, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum AgentsOverviewGrouping {
    #[default]
    Project,
    Status,
    Model,
}

impl AgentsOverviewGrouping {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Status => "status",
            Self::Model => "model",
        }
    }
}

/// Preferred layout for the resume/fork session picker.
#[derive(Serialize, Deserialize, Debug, Default, Copy, Clone, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SessionPickerViewMode {
    Comfortable,
    #[default]
    Dense,
}

impl SessionPickerViewMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Comfortable => "comfortable",
            Self::Dense => "dense",
        }
    }
}

impl fmt::Display for SessionPickerViewMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Working directory to use when resuming or forking a session.
#[derive(Serialize, Deserialize, Debug, Copy, Clone, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ResumeCwdMode {
    /// Use the directory where Codex was launched.
    Current,
    /// Use the latest working directory recorded in the selected session.
    Session,
}

impl ResumeCwdMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Session => "session",
        }
    }
}

/// Determine where Codex should store CLI auth credentials.
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AuthCredentialsStoreMode {
    #[default]
    /// Persist credentials in CODEX_HOME/auth.json.
    File,
    /// Persist credentials in the keyring. Fail if unavailable.
    Keyring,
    /// Use keyring when available; otherwise, fall back to a file in CODEX_HOME.
    Auto,
    /// Store credentials in memory only for the current process.
    Ephemeral,
}

/// Local MCP OAuth credential storage policy.
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum OAuthCredentialsStoreMode {
    /// Prefer `Keyring` and use `File` when keyring storage is unavailable.
    /// Once an MCP client loads credentials from one store, that client keeps the resolved store
    /// for its lifetime so refreshes cannot switch to a possibly stale credential source.
    /// Credentials stored in the keyring will only be readable by Codex unless the user explicitly grants access via OS-level keyring access.
    #[default]
    Auto,
    /// CODEX_HOME/.credentials.json
    /// This file will be readable to Codex and other applications running as the same user.
    File,
    /// Keyring when available, otherwise fail.
    Keyring,
    /// Skip local MCP OAuth credential storage and login. Use credentials supplied by the host.
    Disabled,
}

/// Determine how auth credentials should use keyring-backed storage.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AuthKeyringBackendKind {
    /// Store the serialized auth payload directly in the OS keyring.
    Direct,
    /// Store auth payloads in the local encrypted secrets file, with the file key in the OS keyring.
    Secrets,
}

impl Default for AuthKeyringBackendKind {
    fn default() -> Self {
        if cfg!(windows) {
            Self::Secrets
        } else {
            Self::Direct
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum WindowsSandboxModeToml {
    Elevated,
    Unelevated,
    Mxc,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct WindowsToml {
    pub sandbox: Option<WindowsSandboxModeToml>,
    /// False blocks both explicit MXC configuration and automatic selection.
    pub allow_mxc: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Copy, Clone, PartialEq, JsonSchema)]
pub enum UriBasedFileOpener {
    #[serde(rename = "vscode")]
    VsCode,

    #[serde(rename = "vscode-insiders")]
    VsCodeInsiders,

    #[serde(rename = "windsurf")]
    Windsurf,

    #[serde(rename = "cursor")]
    Cursor,

    /// Option to disable the URI-based file opener.
    #[serde(rename = "none")]
    None,
}

/// Settings that govern if and what will be written to `~/.codex/history.jsonl`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct History {
    /// If true, history entries will not be written to disk.
    pub persistence: HistoryPersistence,

    /// If set, the maximum size of the history file in bytes. The oldest entries
    /// are dropped once the file exceeds this limit.
    pub max_bytes: Option<usize>,
}

#[derive(Serialize, Deserialize, Debug, Copy, Clone, PartialEq, Default, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum HistoryPersistence {
    /// Save all history entries to disk.
    #[default]
    SaveAll,
    /// Do not write history to disk.
    None,
}

// ===== Analytics configuration =====

/// Analytics settings loaded from config.toml. Fields are optional so we can apply defaults.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct AnalyticsConfigToml {
    /// When `false`, disables OpenAI analytics across Codex product surfaces in this profile.
    /// Custom OTLP metrics exporters remain enabled; set `otel.metrics_exporter = "none"` to disable them.
    pub enabled: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct FeedbackConfigToml {
    /// When `false`, disables feedback uploads and background Guardian review retention. Explicit local exports remain available.
    pub enabled: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolSuggestDiscoverableType {
    Connector,
    Plugin,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ToolSuggestDiscoverable {
    #[serde(rename = "type")]
    pub kind: ToolSuggestDiscoverableType,
    pub id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ToolSuggestDisabledTool {
    #[serde(rename = "type")]
    pub kind: ToolSuggestDiscoverableType,
    pub id: String,
}

impl ToolSuggestDisabledTool {
    pub fn plugin(id: impl Into<String>) -> Self {
        Self {
            kind: ToolSuggestDiscoverableType::Plugin,
            id: id.into(),
        }
    }

    pub fn connector(id: impl Into<String>) -> Self {
        Self {
            kind: ToolSuggestDiscoverableType::Connector,
            id: id.into(),
        }
    }

    pub fn normalized(&self) -> Option<Self> {
        let id = self.id.trim();
        (!id.is_empty()).then(|| Self {
            kind: self.kind,
            id: id.to_string(),
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ToolSuggestConfig {
    #[serde(default)]
    pub discoverables: Vec<ToolSuggestDiscoverable>,
    #[serde(default)]
    pub disabled_tools: Vec<ToolSuggestDisabledTool>,
}

pub use codex_protocol::MemoryVersion;

/// Memories settings loaded from config.toml.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct MemoriesToml {
    /// Selects the memory pipeline. Fresh profiles default to v2 when memories are enabled,
    /// unless dual-write is explicitly disabled; existing v1 profiles default to v1.
    pub version: Option<MemoryVersion>,
    /// Generate both versions while v1 is selected; v2 runs alone after cutover.
    pub dual_write: Option<bool>,
    /// When `true`, external context sources mark the thread `memory_mode` as `"polluted"`.
    #[serde(alias = "no_memories_if_mcp_or_web_search")]
    pub disable_on_external_context: Option<bool>,
    /// When `false`, newly created threads are stored with `memory_mode = "disabled"` in the state DB.
    pub generate_memories: Option<bool>,
    /// When `false`, skip injecting memory usage instructions into developer prompts.
    pub use_memories: Option<bool>,
    /// When `true`, expose dedicated memory tools through the extension tool surface.
    pub dedicated_tools: Option<bool>,
    /// Maximum number of recent raw memories retained for global consolidation.
    #[schemars(range(min = 1, max = 4096))]
    pub max_raw_memories_for_consolidation: Option<usize>,
    /// Maximum number of days since a memory was last used before it becomes ineligible for phase 2 selection.
    pub max_unused_days: Option<i64>,
    /// Maximum age of the threads used for memories.
    pub max_rollout_age_days: Option<i64>,
    /// Maximum number of rollout candidates processed per pass.
    #[schemars(range(min = 1, max = 128))]
    pub max_rollouts_per_startup: Option<usize>,
    /// Minimum idle time between last thread activity and memory creation (hours). > 12h recommended.
    pub min_rollout_idle_hours: Option<i64>,
    /// Minimum remaining percentage required in Codex rate-limit windows before memory startup runs.
    #[schemars(range(min = 0, max = 100))]
    pub min_rate_limit_remaining_percent: Option<i64>,
    /// Model used for thread summarisation.
    pub extract_model: Option<String>,
    /// Model used for memory consolidation.
    pub consolidation_model: Option<String>,
    /// Service tier for memory consolidation. Defaults to Standard (`"default"`).
    pub consolidation_service_tier: Option<String>,
}

/// Effective memories settings after defaults are applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoriesConfig {
    pub version: MemoryVersion,
    pub dual_write: bool,
    pub disable_on_external_context: bool,
    pub generate_memories: bool,
    pub use_memories: bool,
    pub dedicated_tools: bool,
    pub max_raw_memories_for_consolidation: usize,
    pub max_unused_days: i64,
    pub max_rollout_age_days: i64,
    pub max_rollouts_per_startup: usize,
    pub min_rollout_idle_hours: i64,
    pub min_rate_limit_remaining_percent: i64,
    pub extract_model: Option<String>,
    pub consolidation_model: Option<String>,
    pub consolidation_service_tier: String,
}

impl Default for MemoriesConfig {
    fn default() -> Self {
        Self {
            version: MemoryVersion::V1,
            dual_write: false,
            disable_on_external_context: false,
            generate_memories: true,
            use_memories: true,
            dedicated_tools: false,
            max_raw_memories_for_consolidation: DEFAULT_MEMORIES_MAX_RAW_MEMORIES_FOR_CONSOLIDATION,
            max_unused_days: DEFAULT_MEMORIES_MAX_UNUSED_DAYS,
            max_rollout_age_days: DEFAULT_MEMORIES_MAX_ROLLOUT_AGE_DAYS,
            max_rollouts_per_startup: DEFAULT_MEMORIES_MAX_ROLLOUTS_PER_STARTUP,
            min_rollout_idle_hours: DEFAULT_MEMORIES_MIN_ROLLOUT_IDLE_HOURS,
            min_rate_limit_remaining_percent: DEFAULT_MEMORIES_MIN_RATE_LIMIT_REMAINING_PERCENT,
            extract_model: None,
            consolidation_model: None,
            consolidation_service_tier: SERVICE_TIER_DEFAULT_REQUEST_VALUE.to_string(),
        }
    }
}

impl From<MemoriesToml> for MemoriesConfig {
    fn from(toml: MemoriesToml) -> Self {
        let defaults = Self::default();
        Self {
            version: toml.version.unwrap_or(defaults.version),
            dual_write: toml.dual_write.unwrap_or(defaults.dual_write),
            disable_on_external_context: toml
                .disable_on_external_context
                .unwrap_or(defaults.disable_on_external_context),
            generate_memories: toml.generate_memories.unwrap_or(defaults.generate_memories),
            use_memories: toml.use_memories.unwrap_or(defaults.use_memories),
            dedicated_tools: toml.dedicated_tools.unwrap_or(defaults.dedicated_tools),
            max_raw_memories_for_consolidation: toml
                .max_raw_memories_for_consolidation
                .unwrap_or(defaults.max_raw_memories_for_consolidation)
                .clamp(
                    MIN_MEMORIES_MAX_RAW_MEMORIES_FOR_CONSOLIDATION,
                    MAX_MEMORIES_MAX_RAW_MEMORIES_FOR_CONSOLIDATION,
                ),
            max_unused_days: toml
                .max_unused_days
                .unwrap_or(defaults.max_unused_days)
                .clamp(0, 365),
            max_rollout_age_days: toml
                .max_rollout_age_days
                .unwrap_or(defaults.max_rollout_age_days)
                .clamp(0, 90),
            max_rollouts_per_startup: toml
                .max_rollouts_per_startup
                .unwrap_or(defaults.max_rollouts_per_startup)
                .clamp(
                    MIN_MEMORIES_MAX_ROLLOUTS_PER_STARTUP,
                    MAX_MEMORIES_MAX_ROLLOUTS_PER_STARTUP,
                ),
            min_rollout_idle_hours: toml
                .min_rollout_idle_hours
                .unwrap_or(defaults.min_rollout_idle_hours)
                .clamp(1, 48),
            min_rate_limit_remaining_percent: toml
                .min_rate_limit_remaining_percent
                .unwrap_or(defaults.min_rate_limit_remaining_percent)
                .clamp(0, 100),
            extract_model: toml.extract_model,
            consolidation_model: toml.consolidation_model,
            consolidation_service_tier: toml
                .consolidation_service_tier
                .map(|tier| {
                    ServiceTier::from_request_value(&tier)
                        .map_or(tier, |tier| tier.request_value().to_string())
                })
                .unwrap_or(defaults.consolidation_service_tier),
        }
    }
}

/// Default settings that apply to all apps.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct AppsDefaultConfig {
    /// When `false`, apps are disabled unless overridden by per-app settings.
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// Reviewer for approval prompts unless overridden by per-app settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals_reviewer: Option<ApprovalsReviewer>,

    /// Whether tools with `destructive_hint = true` are allowed by default.
    #[serde(
        default = "default_enabled",
        skip_serializing_if = "std::clone::Clone::clone"
    )]
    pub destructive_enabled: bool,

    /// Whether tools with `open_world_hint = true` are allowed by default.
    #[serde(
        default = "default_enabled",
        skip_serializing_if = "std::clone::Clone::clone"
    )]
    pub open_world_enabled: bool,

    /// Approval mode for tools unless overridden by per-app or per-tool settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tools_approval_mode: Option<AppToolApproval>,
}

/// Per-tool settings for a single app tool.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct AppToolConfig {
    /// Whether this tool is enabled. `Some(true)` explicitly allows this tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,

    /// Approval mode for this tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<AppToolApproval>,

    /// Reviewer for this tool's approval prompts, overriding link-level and app-level settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals_reviewer: Option<ApprovalsReviewer>,
}

/// Tool settings for a single app.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct AppToolsConfig {
    /// Per-tool overrides keyed by tool name (for example `repos/list`).
    #[serde(default, flatten)]
    pub tools: HashMap<String, AppToolConfig>,
}

impl AppToolsConfig {
    /// Match a tool by its raw name first and use its title as a fallback.
    pub fn for_tool(&self, name: &str, title: Option<&str>) -> Option<&AppToolConfig> {
        self.tools
            .get(name)
            .or_else(|| title.and_then(|title| self.tools.get(title)))
    }
}

/// Approval settings for a connected account within an app.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct AppLinkConfig {
    /// Reviewer for approval prompts from this account, overriding the app default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals_reviewer: Option<ApprovalsReviewer>,

    /// Approval mode for this account unless a tool override exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tools_approval_mode: Option<AppToolApproval>,
}

/// Account settings for a single app.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct AppLinksConfig {
    /// Per-account approval settings keyed by link ID.
    #[serde(default, flatten)]
    pub links: HashMap<String, AppLinkConfig>,
}

/// Config values for a single app/connector.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct AppConfig {
    /// When `false`, Codex does not surface this app.
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// Model-facing surfaces from which this connector's tools must be omitted,
    /// in addition to any server-level omissions. `None` leaves lower-priority
    /// configuration unchanged; an empty list clears connector-level omissions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omit_tools_from: Option<Vec<ToolExposureSurface>>,

    /// Reviewer for approval prompts from this app, overriding the thread default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals_reviewer: Option<ApprovalsReviewer>,

    /// Whether tools with `destructive_hint = true` are allowed for this app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_enabled: Option<bool>,

    /// Whether tools with `open_world_hint = true` are allowed for this app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_enabled: Option<bool>,

    /// Approval mode for tools in this app unless a tool override exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tools_approval_mode: Option<AppToolApproval>,

    /// Whether tools are enabled by default for this app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tools_enabled: Option<bool>,

    /// Per-tool settings for this app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<AppToolsConfig>,

    /// Per-account approval settings keyed by link ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<AppLinksConfig>,
}

/// App/connector settings loaded from `config.toml`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct AppsConfigToml {
    /// Default settings for all apps.
    #[serde(default, rename = "_default", skip_serializing_if = "Option::is_none")]
    pub default: Option<AppsDefaultConfig>,

    /// Per-app settings keyed by app ID (for example `[apps.google_drive]`).
    #[serde(default, flatten)]
    pub apps: HashMap<String, AppConfig>,
}

impl AppsConfigToml {
    /// Restore normal approval checks wherever an app preference preapproves a tool.
    /// Preserve omitted modes so they still inherit from their enclosing scope.
    pub fn remove_tool_preapprovals(&mut self) {
        fn normalize(mode: &mut Option<AppToolApproval>) {
            match mode {
                Some(AppToolApproval::Approve) => *mode = Some(AppToolApproval::Auto),
                Some(AppToolApproval::Auto | AppToolApproval::Prompt | AppToolApproval::Writes)
                | None => {}
            }
        }

        if let Some(defaults) = &mut self.default {
            normalize(&mut defaults.default_tools_approval_mode);
        }
        for app in self.apps.values_mut() {
            normalize(&mut app.default_tools_approval_mode);
            if let Some(tools) = &mut app.tools {
                for tool in tools.tools.values_mut() {
                    normalize(&mut tool.approval_mode);
                }
            }
            if let Some(links) = &mut app.links {
                for link in links.links.values_mut() {
                    normalize(&mut link.default_tools_approval_mode);
                }
            }
        }
    }
}

// ===== OTEL configuration =====

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum OtelHttpProtocol {
    /// Binary payload
    Binary,
    /// JSON payload
    Json,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
#[serde(rename_all = "kebab-case")]
pub struct OtelTlsConfig {
    pub ca_certificate: Option<AbsolutePathBuf>,
    pub client_certificate: Option<AbsolutePathBuf>,
    pub client_private_key: Option<AbsolutePathBuf>,
}

/// Which OTEL exporter to use.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema)]
#[schemars(deny_unknown_fields)]
#[serde(rename_all = "kebab-case")]
pub enum OtelExporterKind {
    None,
    /// Binary OTLP/HTTP to the managed inference gateway using its saved OAuth login.
    Gateway,
    Statsig,
    OtlpHttp {
        endpoint: String,
        #[serde(default)]
        #[schemars(with = "HashMap<String, String>")]
        headers: HashMap<String, RedactedString>,
        protocol: OtelHttpProtocol,
        #[serde(default)]
        tls: Option<OtelTlsConfig>,
    },
    OtlpGrpc {
        endpoint: String,
        #[serde(default)]
        #[schemars(with = "HashMap<String, String>")]
        headers: HashMap<String, RedactedString>,
        #[serde(default)]
        tls: Option<OtelTlsConfig>,
    },
}

impl OtelExporterKind {
    /// Explicit OTLP destinations still require separate opt-ins for content logging.
    pub fn is_explicit_otlp(&self) -> bool {
        match self {
            Self::Gateway | Self::OtlpHttp { .. } | Self::OtlpGrpc { .. } => true,
            Self::None | Self::Statsig => false,
        }
    }
}

/// OTEL settings loaded from config.toml. Fields are optional so we can apply defaults.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct OtelConfigToml {
    /// Command that prints a JSON object of HTTP headers for explicit OTLP HTTP exporters.
    /// Runs from CODEX_HOME. Repository-local configuration cannot set OTel options.
    pub headers_helper: Option<String>,
    /// Interval between helper executions in milliseconds. Defaults to 29 minutes.
    pub headers_helper_refresh_interval_ms: Option<NonZeroU64>,
    /// Byte limit for tool-result log output; independent of model-visible output.
    pub tool_result: Option<codex_protocol::config_types::ToolResultLogConfig>,
    /// Log successful SSE events whose kind ends in `.delta`. Defaults to true.
    /// Disabling this preserves errors, completion events, and metrics.
    pub log_sse_deltas: Option<bool>,
    /// Log user prompt in traces
    pub log_user_prompt: Option<bool>,
    /// Opt in to logging final main-agent and spawned-subagent responses to an OTLP log exporter.
    /// Defaults to false. Response text can be sensitive and is capped at 64 KiB.
    pub log_agent_responses: Option<bool>,
    /// Opt in to logging completed Guardian assessments to an OTLP log exporter.
    /// Defaults to false. Rationales can be sensitive and are capped at 64 KiB.
    pub log_guardian_assessments: Option<bool>,

    /// Mark traces with environment (dev, staging, prod, test). Defaults to dev.
    pub environment: Option<String>,

    /// Optional log exporter
    pub exporter: Option<OtelExporterKind>,

    /// Optional trace exporter
    pub trace_exporter: Option<OtelExporterKind>,

    /// Metrics exporter. Defaults to `statsig`, which follows `analytics.enabled`.
    /// Custom OTLP exporters are independent of `analytics.enabled`; `none` disables metrics export.
    pub metrics_exporter: Option<OtelExporterKind>,

    /// Attributes to add to every exported trace span.
    pub span_attributes: Option<HashMap<String, String>>,

    /// Resource attributes for explicitly configured OTLP logs, traces, and metrics.
    /// Codex-owned attributes take precedence. Not sent to built-in analytics.
    pub resource_attributes: Option<HashMap<String, String>>,

    /// Semicolon-separated `key:value` fields to upsert into W3C tracestate members.
    pub tracestate: Option<BTreeMap<String, BTreeMap<String, String>>>,
}

/// Effective OTEL settings after defaults are applied.
#[derive(Debug, Clone, PartialEq)]
pub struct OtelConfig {
    pub headers_helper: Option<String>,
    pub headers_helper_refresh_interval_ms: Option<NonZeroU64>,
    pub tool_result: codex_protocol::config_types::ToolResultLogConfig,
    pub log_sse_deltas: bool,
    pub log_user_prompt: bool,
    pub log_agent_responses: bool,
    pub log_guardian_assessments: bool,
    pub environment: String,
    pub exporter: OtelExporterKind,
    pub trace_exporter: OtelExporterKind,
    pub metrics_exporter: OtelExporterKind,
    pub span_attributes: HashMap<String, String>,
    pub resource_attributes: HashMap<String, String>,
    pub tracestate: BTreeMap<String, BTreeMap<String, String>>,
}

impl Default for OtelConfig {
    fn default() -> Self {
        OtelConfig {
            headers_helper: None,
            headers_helper_refresh_interval_ms: None,
            tool_result: Default::default(),
            log_sse_deltas: true,
            log_user_prompt: false,
            log_agent_responses: false,
            log_guardian_assessments: false,
            environment: DEFAULT_OTEL_ENVIRONMENT.to_owned(),
            exporter: OtelExporterKind::None,
            trace_exporter: OtelExporterKind::None,
            metrics_exporter: OtelExporterKind::Statsig,
            span_attributes: HashMap::new(),
            resource_attributes: HashMap::new(),
            tracestate: BTreeMap::new(),
        }
    }
}

impl OtelConfig {
    /// Response text requires a separate opt-in and an explicit OTLP log destination.
    pub fn agent_response_logging_enabled(&self) -> bool {
        self.log_agent_responses && self.exporter.is_explicit_otlp()
    }

    /// Assessment text requires an explicit opt-in and an OTLP log destination.
    pub fn guardian_assessment_logging_enabled(&self) -> bool {
        self.log_guardian_assessments && self.exporter.is_explicit_otlp()
    }
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Notifications {
    Enabled(bool),
    Custom(Vec<String>),
}

impl Default for Notifications {
    fn default() -> Self {
        Self::Enabled(true)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, Default)]
#[serde(rename_all = "lowercase")]
pub enum NotificationMethod {
    #[default]
    Auto,
    Osc9,
    Osc777,
    Bel,
}

impl fmt::Display for NotificationMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NotificationMethod::Auto => write!(f, "auto"),
            NotificationMethod::Osc9 => write!(f, "osc9"),
            NotificationMethod::Osc777 => write!(f, "osc777"),
            NotificationMethod::Bel => write!(f, "bel"),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, Default)]
#[serde(rename_all = "lowercase")]
pub enum NotificationCondition {
    /// Emit TUI notifications only while the terminal is unfocused.
    #[default]
    Unfocused,
    /// Emit TUI notifications regardless of terminal focus.
    Always,
}

impl fmt::Display for NotificationCondition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NotificationCondition::Unfocused => write!(f, "unfocused"),
            NotificationCondition::Always => write!(f, "always"),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, Default)]
#[serde(rename_all = "kebab-case")]
pub enum TuiPetAnchor {
    /// Anchor the pet to the bottom of the current TUI composer viewport.
    #[default]
    Composer,
    /// Anchor the pet to the physical bottom of the terminal screen.
    ScreenBottom,
}

/// Right-click text paste when the fullscreen TUI has no selection.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, Default)]
#[serde(rename_all = "lowercase")]
pub enum RightClickPaste {
    /// Enable on Windows/WSL/Linux, except recognized terminal-owned paste paths.
    #[default]
    Auto,
    /// Enable on supported local platforms; selection and terminal-owned paste still win.
    On,
    /// Leave right-click paste to the terminal.
    Off,
}

/// When mouse selections are copied on release.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, Default)]
#[serde(rename_all = "lowercase")]
pub enum CopyOnSelect {
    /// Use the terminal-specific default.
    #[default]
    Auto,
    /// Copy every nonempty transcript, footer, or composer mouse selection on release.
    Always,
    /// Require an explicit copy action.
    Never,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct TuiNotificationSettings {
    /// Enable desktop notifications from the TUI.
    /// Defaults to `true`.
    #[serde(default, rename = "notifications")]
    pub notifications: Notifications,

    /// Notification method to use for terminal notifications.
    /// Defaults to `auto`.
    #[serde(default, rename = "notification_method")]
    pub method: NotificationMethod,

    /// Controls whether TUI notifications are delivered only when the terminal is unfocused or
    /// regardless of focus. Defaults to `unfocused`.
    #[serde(default, rename = "notification_condition")]
    pub condition: NotificationCondition,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ModelAvailabilityNuxConfig {
    /// Number of times a startup availability NUX has been shown per model slug.
    #[serde(default, flatten)]
    pub shown_count: HashMap<String, u32>,
}

/// Fallback resize-reflow row cap when Codex cannot identify a terminal-specific scrollback size.
pub const DEFAULT_TERMINAL_RESIZE_REFLOW_FALLBACK_MAX_ROWS: usize = 1_000;

/// One reusable prompt or slash command submitted through the TUI composer.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields, rename = "Preset")]
pub struct QuickDial {
    /// Plain-text input, limited to 8,000 UTF-8 bytes.
    pub input: String,
    /// Optional short name for the picker and shortcut hints.
    pub label: Option<String>,
}

impl QuickDial {
    /// Keep stored inputs nonempty and below the context-item limit even with byte tokenization.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.input.trim().is_empty() {
            return Err("Preset input cannot be empty.");
        }
        if self.input.trim_start().starts_with('!') {
            return Err("Presets support prompts and slash commands, not shell commands.");
        }
        if self.input.len() > 8_000 {
            return Err("Preset input cannot exceed 8,000 UTF-8 bytes.");
        }
        Ok(())
    }
}

/// The configured MCP server and advertised tool name identify a status line provider.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatusLineProviderId {
    pub server: String,
    pub tool: String,
}

/// An explicit default overrides an MCP provider from a lower configuration layer.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(untagged)]
pub enum StatusLineSelection {
    Builtin(BuiltinStatusLine),
    Mcp(StatusLineProviderId),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum BuiltinStatusLine {
    Default,
}

fn deserialize_max_conversation_width<'de, D>(deserializer: D) -> Result<Option<u16>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let width = Option::<u16>::deserialize(deserializer)?;
    if width.is_some_and(|width| width < 20) {
        return Err(serde::de::Error::custom(
            "tui.max_conversation_width must be at least 20 columns",
        ));
    }
    Ok(width)
}

/// Collection of settings that are specific to the TUI.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct Tui {
    /// Preferred hosts for new conversations, indexed by project and local user identity.
    /// Read from the user configuration only; values are never endpoints or credentials.
    #[serde(default)]
    pub default_hosts: BTreeMap<String, BTreeMap<String, String>>,

    /// Preferred saved Cloud environment IDs, indexed by project and local user identity.
    /// Read from the user configuration only.
    #[serde(default)]
    pub default_cloud_environments: BTreeMap<String, BTreeMap<String, String>>,

    #[serde(default, flatten)]
    pub notification_settings: TuiNotificationSettings,

    /// Enable animations (welcome screen, shimmer effects, spinners).
    /// Defaults to `true`.
    #[serde(default = "default_true")]
    pub animations: bool,

    /// Records the one-time screen-reader detection attempt. Either value skips detection.
    pub screen_reader_detection_done: Option<bool>,

    /// Individual visual effects. Each also requires animations to be enabled.
    #[serde(default)]
    pub effects: TuiEffects,

    /// Rich content rendering. Independent of animations and visual effects.
    #[serde(default)]
    pub rendering: TuiRendering,

    /// Show startup tooltips in the TUI welcome screen.
    /// Defaults to `true`.
    #[serde(default = "default_true")]
    pub show_tooltips: bool,

    /// Show informational notices about connected app server version differences.
    /// Defaults to `true`; this does not control compatibility errors or version status.
    #[serde(default = "default_true")]
    pub show_server_version_notice: bool,

    /// Generate automatic conversation recaps when the terminal is unfocused.
    /// Defaults to `true`. Disabling this leaves `/recap` available on demand.
    #[serde(default = "default_true")]
    pub auto_recap: bool,

    /// The 2026 recap has been watched or explicitly dismissed on this device.
    #[serde(default)]
    pub recap_2026_seen: bool,

    /// When true, disables burst-paste detection for typed input entirely.
    /// All characters are inserted as they are received, and no buffering
    /// or placeholder replacement will occur for fast keypress bursts.
    /// Overrides the legacy top-level `disable_paste_burst` setting. Defaults to `false`.
    pub disable_paste_burst: Option<bool>,

    /// Start the composer in Vim mode (`Normal`) by default.
    /// Defaults to `false`.
    #[serde(default)]
    pub vim_mode_default: bool,

    /// Escape returns from async questions to the composer, preserving the answer draft.
    #[serde(default = "default_true")]
    pub question_esc_back: bool,

    /// Start the TUI in raw scrollback mode for copy-friendly transcript output.
    /// Defaults to `false`.
    #[serde(default)]
    pub raw_output_mode: bool,

    /// Own the fullscreen transcript, including scrolling, selection, and search.
    /// Defaults to `true`; alternate-screen restrictions take precedence.
    #[serde(default = "default_true")]
    pub fullscreen_transcript: bool,

    /// Summarize tool calls and collapse completed turns in the full-screen transcript. Defaults to `true`.
    #[serde(default = "default_true")]
    pub collapse_turn_details: bool,

    /// Maximum width of the conversation and prompt box, in terminal columns.
    /// Unset uses the available width. Raw inline scrollback keeps native terminal wrapping.
    #[serde(default, deserialize_with = "deserialize_max_conversation_width")]
    #[schemars(range(min = 20, max = 65535))]
    pub max_conversation_width: Option<u16>,

    /// Preferred docked sidebar width as a percentage of the terminal. Defaults to one third.
    #[serde(default)]
    #[schemars(range(min = 1, max = 99))]
    pub sidebar_width_percent: Option<u8>,

    /// Mouse wheel speed multiplier for transcript scrolling, based on one row per event.
    /// Defaults to `1.0`. Positive fractional values slow scrolling; values above `1.0` speed it up.
    #[serde(default, deserialize_with = "crate::tui_mouse_scroll::deserialize")]
    #[schemars(schema_with = "crate::tui_mouse_scroll::schema")]
    pub mouse_scroll_speed: Option<f64>,

    /// Copy selected transcript, footer, or composer text when the mouse button is released.
    /// Defaults to `auto`: enabled except in direct terminals known to forward their native
    /// copy shortcut (Ghostty 1.2+, Kitty on macOS, Windows Terminal, and VS Code on Windows).
    /// Unknown terminals, Ghostty without a recognized version, and tmux/Zellij default to copying.
    #[serde(default)]
    pub copy_on_select: CopyOnSelect,

    /// Deselect read-only transcript or footer text after Copy on select confirms delivery.
    /// Editable composer selections remain visible. Defaults to `false` and has no effect when
    /// Copy on select is off.
    #[serde(default)]
    pub copy_on_select_clear_selection: bool,

    /// Right-click text paste fallback. Defaults to `auto` (Windows/WSL/Linux).
    /// `on` also enables macOS; neither mode reads over SSH or in recognized VS Code terminals.
    /// This controls the fullscreen fallback, not the terminal's own paste binding.
    #[serde(default)]
    pub right_click_paste: RightClickPaste,

    /// Controls whether the TUI uses the terminal's alternate screen buffer.
    ///
    /// - `auto` (default): Use the alternate screen unless the SSH terminal needs
    ///   native scrollback for text selection and copying.
    /// - `always`: Always use alternate screen.
    /// - `never`: Never use alternate screen (inline mode only, preserves scrollback).
    #[serde(default)]
    pub alternate_screen: AltScreenMode,

    /// Ordered list of status line item identifiers.
    ///
    /// When set, the TUI renders the selected items as the status line.
    /// When unset, the TUI defaults to: `model-with-reasoning`, `current-dir`, and `thread-name`.
    #[serde(default)]
    pub status_line: Option<Vec<String>>,

    /// Local status line selection. Set to "default" for built-in items or specify an MCP server and tool.
    pub status_line_provider: Option<Box<StatusLineSelection>>,

    /// Color status line items with colors derived from the active syntax theme.
    /// Defaults to `true`.
    #[serde(default = "default_true")]
    pub status_line_use_colors: bool,

    /// Ordered list of terminal title item identifiers.
    ///
    /// When set, the TUI renders the selected items into the terminal window/tab title.
    /// When unset, the TUI defaults to: `activity`, `thread-name`, and `project-name`.
    /// The `activity` item spins while working and shows an action-required
    /// message when blocked on the user.
    #[serde(default)]
    pub terminal_title: Option<Vec<String>>,

    /// Syntax highlighting theme name (kebab-case).
    ///
    /// When set, overrides automatic light/dark theme detection.
    /// Use `/theme` in the TUI or see `$CODEX_HOME/themes` for custom themes.
    #[serde(default)]
    pub theme: Option<String>,

    /// Pet id to preselect in the terminal pet picker.
    ///
    /// Custom pet ids resolve against CODEX_HOME/pets/<pet-id>/pet.json.
    #[serde(default)]
    pub pet: Option<String>,

    /// Where the terminal pet should anchor vertically.
    ///
    /// Defaults to `composer`, which follows the current TUI composer viewport.
    #[serde(default)]
    pub pet_anchor: TuiPetAnchor,

    /// Preferred layout for resume/fork session picker results.
    #[serde(default)]
    pub session_picker_view: Option<SessionPickerViewMode>,

    /// Last selected grouping in Agent Command Center.
    #[serde(default)]
    pub agents_overview_grouping: AgentsOverviewGrouping,

    /// Close the Command Center sidebar after you switch chats in `/agents`.
    /// Defaults to `false`.
    #[serde(default)]
    pub close_command_center_on_chat_switch: bool,

    /// Working directory to use when resuming or forking a session.
    /// When unset, prompt if the current and session directories differ.
    #[serde(default)]
    pub resume_cwd: Option<ResumeCwdMode>,

    /// Keybinding overrides for the TUI.
    ///
    /// This supports rebinding selected actions globally and by context.
    /// Context bindings take precedence over `global` bindings.
    #[serde(default)]
    pub keymap: TuiKeymap,

    /// Saved inputs keyed by a single digit (`0` through `9`).
    #[serde(default, rename = "presets")]
    pub quick_dials: BTreeMap<String, QuickDial>,

    /// Startup tooltip availability NUX state persisted by the TUI.
    #[serde(default)]
    pub model_availability_nux: ModelAvailabilityNuxConfig,

    /// Trim terminal resize-reflow replay to the most recent rendered terminal rows when the
    /// transcript exceeds this cap. Omit to use Codex's terminal-specific default. Set to `0` to
    /// keep all rendered rows.
    #[serde(default)]
    #[schemars(range(min = 0))]
    pub terminal_resize_reflow_max_rows: Option<usize>,
}

const fn default_true() -> bool {
    true
}

/// Settings for notices we display to users via the tui and app-server clients
/// (primarily the Codex IDE extension). NOTE: these are different from
/// notifications - notices are warnings, NUX screens, acknowledgements, etc.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ExternalConfigMigrationPrompts {
    /// Tracks whether home-level external config migration prompts are hidden.
    pub home: Option<bool>,
    /// Tracks the last time the home-level external config migration prompt was shown.
    pub home_last_prompted_at: Option<i64>,
    /// Tracks which project paths have opted out of external config migration prompts.
    #[serde(default)]
    pub projects: BTreeMap<String, bool>,
    /// Tracks the last time a project-level external config migration prompt was shown.
    #[serde(default)]
    pub project_last_prompted_at: BTreeMap<String, i64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct Notice {
    /// Tracks whether the user has acknowledged the AWS GovCloud guidance.
    pub hide_gov_cloud_guidance: Option<bool>,
    /// Tracks whether the user has acknowledged the full access warning prompt.
    pub hide_full_access_warning: Option<bool>,
    /// Tracks whether the user has acknowledged the Windows world-writable directories warning.
    pub hide_world_writable_warning: Option<bool>,
    /// Tracks whether the user opted out of Codex-managed fast defaults.
    pub fast_default_opt_out: Option<bool>,
    /// Tracks whether the user opted out of the rate limit model switch reminder.
    pub hide_rate_limit_model_nudge: Option<bool>,
    /// Tracks whether the user has seen the model migration prompt
    pub hide_gpt5_1_migration_prompt: Option<bool>,
    /// Tracks whether the user has seen the gpt-5.1-codex-max migration prompt
    #[serde(rename = "hide_gpt-5.1-codex-max_migration_prompt")]
    pub hide_gpt_5_1_codex_max_migration_prompt: Option<bool>,
    /// Tracks acknowledged model migrations as old->new model slug mappings.
    #[serde(default)]
    pub model_migrations: BTreeMap<String, String>,
    /// Tracks scopes where external config migration prompts should be suppressed.
    #[serde(default)]
    pub external_config_migration_prompts: ExternalConfigMigrationPrompts,
}

pub use crate::skills_config::BundledSkillsConfig;
pub use crate::skills_config::SkillConfig;
pub use crate::skills_config::SkillsConfig;

/// Plugin activation and capability settings loaded from configuration layers.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct PluginsConfigToml {
    /// Defaults for installed plugin activation. Omission preserves source enablement.
    /// Explicit plugin enablement settings override this default, but cannot enable
    /// an installation disabled by its source.
    #[serde(default, rename = "_default", skip_serializing_if = "Option::is_none")]
    pub default: Option<PluginsDefaultConfig>,

    #[serde(default, flatten)]
    pub plugins: HashMap<String, PluginConfig>,
}

impl PluginsConfigToml {
    /// Whether configuration permits a source-enabled plugin to remain active.
    /// Only plugins without an explicit `enabled` setting inherit `_default`.
    pub fn allows_plugin(&self, plugin_id: &str) -> bool {
        self.plugins
            .get(plugin_id)
            .and_then(|plugin| plugin.enabled)
            .or(self.default.as_ref().map(|default| default.enabled))
            .unwrap_or(true)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct PluginConfig {
    /// Explicit activation override. Omission inherits the installed-plugin default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,

    /// Stable, unique identifier of a ChatGPT-hosted remote plugin.
    /// Availability to the requesting user is determined by Plugin Service at
    /// provisioning time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_plugin_id: Option<String>,

    /// Release identifier used to pin the remote plugin to a specific release.
    /// Omission leaves release selection unchanged.
    /// Core stores this metadata without selecting or fetching a release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<String>,

    /// Provisioning metadata. Omission does not request provisioning.
    /// Only applies with `remote_plugin_id` and Plugin Service availability to the
    /// requesting user at provisioning time. Effective enablement, trusted
    /// provisioning policy, and authentication and authorization restrictions still apply.
    /// This value is not trusted authorization and does not trigger provisioning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_provision: Option<bool>,

    /// Per-MCP-server policy overlays for MCP servers contributed by this plugin.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub mcp_servers: HashMap<String, PluginMcpServerConfig>,

    /// Connector-wide app settings keyed by connector ID. Ignored when this
    /// plugin is disabled by configuration. Explicit top-level app fields win.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub apps: HashMap<String, AppConfig>,
}

/// Policy settings for a plugin-provided MCP server.
///
/// This intentionally excludes transport settings: plugin manifests own how the
/// MCP server is launched, while host config owns enablement, auth, and tool policy.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct PluginMcpServerConfig {
    /// For an enabled plugin, `true` turns on the server even if the plugin's
    /// `.mcp.json` disables it. `false` turns it off. Omission preserves the
    /// bundled value. Auth and tool restrictions still apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,

    /// Retired EMA overlays must disable the server instead of losing their auth policy.
    #[serde(
        default,
        rename = "ema_auth",
        deserialize_with = "unsupported_plugin_ema_auth",
        skip_serializing_if = "std::ops::Not::not"
    )]
    #[schemars(skip)]
    pub has_unsupported_ema_auth: bool,

    /// Approval mode for tools in this server unless a tool override exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tools_approval_mode: Option<AppToolApproval>,

    /// Explicit allow-list of tools exposed from this server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_tools: Option<Vec<String>>,

    /// Explicit deny-list of tools. These tools are removed after applying `enabled_tools`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_tools: Option<Vec<String>>,

    /// Per-tool policy settings keyed by tool name.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub tools: HashMap<String, McpServerToolConfig>,
}

fn unsupported_plugin_ema_auth<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde::de::IgnoredAny::deserialize(deserializer).map(|_| true)
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct MarketplaceConfig {
    /// Check for updates to installed Git plugins from this marketplace when plugins are listed.
    #[serde(default)]
    pub auto_update: bool,
    /// Last time Codex successfully added or refreshed this marketplace.
    #[serde(default)]
    pub last_updated: Option<String>,
    /// Git revision Codex last successfully activated for this marketplace.
    #[serde(default)]
    pub last_revision: Option<String>,
    /// Source kind used to install this marketplace.
    #[serde(default)]
    pub source_type: Option<MarketplaceSourceType>,
    /// Source location used when the marketplace was added.
    #[serde(default)]
    pub source: Option<String>,
    /// Git ref to check out when `source_type` is `git`.
    #[serde(default, rename = "ref")]
    pub ref_name: Option<String>,
    /// Sparse checkout paths used when `source_type` is `git`.
    #[serde(default)]
    pub sparse_paths: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MarketplaceSourceType {
    Git,
    Local,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct SandboxWorkspaceWrite {
    #[serde(default)]
    pub writable_roots: Vec<AbsolutePathBuf>,
    #[serde(default)]
    pub network_access: bool,
    #[serde(default)]
    pub exclude_tmpdir_env_var: bool,
    #[serde(default)]
    pub exclude_slash_tmp: bool,
}

#[cfg(test)]
#[path = "types_tests.rs"]
mod tests;
