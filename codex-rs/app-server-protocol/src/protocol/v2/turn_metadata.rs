//! Experimental record pages derived from verified local history.

use crate::JsonSchema;
use crate::TS;
use codex_utils_path_uri::LegacyAppPathString;
use serde::Deserialize;
use serde::Serialize;
use serde_with::rust::unwrap_or_skip;

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadTurnMetadataAttachment {
    pub path: LegacyAppPathString,
}

/// One file in an original patch. Only the final occurrence carries net counts.
/// Both counts are null for earlier occurrences and fully reverted edits.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadTurnMetadataFileEdit {
    pub path: LegacyAppPathString,
    pub renamed_to: Option<LegacyAppPathString>,
    pub added: Option<u32>,
    pub removed: Option<u32>,
}

/// Search occurrences and result links can span multiple entries for the same item.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadTurnMetadataWebSearch {
    /// The search action's singular query, carried only on the item's first record.
    pub query: Option<String>,
    pub queries: Vec<String>,
    pub viewed_url: Option<String>,
    pub links: Vec<ThreadTurnSearchLink>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadTurnMetadataMcpToolCall {
    pub server: String,
    pub tool: String,
    pub plugin_id: Option<String>,
    pub app_context: Option<super::McpToolCallAppContext>,
    /// When absent, use the URI from appContext.
    pub resource_uri: Option<String>,
    /// Widgets and errors need the original item for display. Sources remain available.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<bool>")]
    pub requires_full_item: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub card: Option<Box<ThreadTurnToolCard>>,
    /// Null uses the tool's default attribution. An empty list explicitly suppresses it.
    pub providers: Option<Vec<ThreadTurnProviderCredit>>,
    /// Use only declared resources when true, even if the declaration is empty.
    pub has_explicit_resource_activities: bool,
    /// Occurrences in source order, including repeated references to the same resource.
    pub resources: Vec<ThreadTurnMetadataExternalResource>,
}

#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize, TS,
)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase", export_to = "v2/")]
pub enum ThreadTurnMetadataResourceActivity {
    Read,
    Created,
    Updated,
}

#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/", optional_fields)]
pub struct ThreadTurnMetadataExternalResource {
    /// Scoped to the call's provider.
    pub id: String,
    pub url: String,
    #[serde(default, deserialize_with = "unwrap_or_skip::deserialize")]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "unwrap_or_skip::deserialize")]
    pub mime_type: Option<String>,
    pub activities: Vec<ThreadTurnMetadataResourceActivity>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(tag = "type", rename_all = "camelCase", export_to = "v2/")]
pub enum ThreadTurnMetadataRecord {
    /// Ordered changes from one patch, with the last preceding command's working directory.
    FileEdits {
        cwd: Option<LegacyAppPathString>,
        files: Vec<ThreadTurnMetadataFileEdit>,
    },
    ToolCard {
        card: ThreadTurnToolCard,
    },
    McpToolCall(ThreadTurnMetadataMcpToolCall),
    Agent(ThreadTurnMetadataAgent),
    Command,
    Reasoning,
    Commentary,
    Steer(ThreadTurnMetadataSteer),
    /// Read the original steering input at this index for preview bytes.
    SteerInlineImage {
        #[serde(rename = "contentIndex")]
        #[ts(rename = "contentIndex")]
        content_index: u32,
        /// Original message ID supplied by the client, only at content index zero.
        #[serde(rename = "clientId", default, skip_serializing_if = "Option::is_none")]
        #[ts(rename = "clientId", optional)]
        client_id: Option<String>,
    },
    Attachment(ThreadTurnMetadataAttachment),
    GeneratedImage(ThreadTurnMetadataGeneratedImage),
    WebSearch(ThreadTurnMetadataWebSearch),
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadTurnMetadataSteer {
    pub content_index: u32,
    /// Original message ID supplied by the client, only at content index zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub client_id: Option<String>,
    pub input: super::UserInput,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadTurnSearchLink {
    pub url: String,
    pub title: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadTurnMetadataAgent {
    pub activity: ThreadTurnAgentActivity,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(
    tag = "type",
    rename_all_fields = "camelCase",
    rename_all = "camelCase"
)]
#[ts(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    export_to = "v2/"
)]
pub enum ThreadTurnAgentActivity {
    #[schemars(rename_all = "camelCase")]
    Lifecycle {
        kind: super::SubAgentActivityKind,
        agent_thread_id: String,
        agent_path: String,
        model: Option<String>,
    },
    #[schemars(rename_all = "camelCase")]
    Collaboration {
        tool: super::CollabAgentTool,
        status: super::CollabAgentToolCallStatus,
        sender_thread_id: String,
        model: Option<String>,
        /// Bounded title input for each recipient. Null preserves the prior assignment unless deferred.
        assignment_preview: Option<String>,
        /// The assignment changed. Read the source item to display its title.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[ts(optional, as = "Option<bool>")]
        assignment_preview_deferred: bool,
    },
    /// A recipient or reported state of the same collaboration item.
    #[schemars(rename_all = "camelCase")]
    Participant {
        thread_id: String,
        receiver_index: Option<u32>,
        status: Option<super::CollabAgentStatus>,
    },
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(
    tag = "type",
    rename_all_fields = "camelCase",
    rename_all = "camelCase"
)]
#[ts(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    export_to = "v2/"
)]
pub enum ThreadTurnToolCard {
    /// Successful review before environment setup. Details remain on the source item.
    EnvironmentReview,
    #[schemars(rename_all = "camelCase")]
    CreatedTask {
        kind: String,
        thread_id: Option<String>,
        client_thread_id: Option<String>,
        host_id: Option<String>,
        target: Option<String>,
    },
    #[schemars(rename_all = "camelCase")]
    AutomationView { automation_id: String },
    #[schemars(rename_all = "camelCase")]
    AutomationDelete {
        automation_id: String,
        status: AutomationDeleteStatus,
        snapshot: Option<AutomationSnapshot>,
    },
    #[schemars(rename_all = "camelCase")]
    EnvironmentSetup {
        name: String,
        access: String,
        network_enabled: bool,
        success: bool,
        repositories: Vec<String>,
        secret_names: Vec<String>,
        /// A missing domain list is distinct from an explicitly empty list.
        network_domains: Option<Vec<String>>,
    },
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum AutomationDeleteStatus {
    Deleted,
    NotFound,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct AutomationSnapshot {
    pub kind: AutomationKind,
    pub name: String,
    pub rrule: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase", export_to = "v2/")]
pub enum AutomationKind {
    Cron,
    Heartbeat,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadTurnMetadataGeneratedImage {
    pub status: String,
    pub file_id: Option<String>,
    pub saved_path: Option<LegacyAppPathString>,
    pub has_panorama_prompt: Option<bool>,
    pub failure: Option<super::ImageGenerationFailure>,
    pub transparent_background: Option<bool>,
}

#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/", optional_fields)]
pub struct ThreadTurnProviderCredit {
    pub id: String,
    pub title: String,
    #[serde(
        default,
        deserialize_with = "serde_with::As::<serde_with::DefaultOnError>::deserialize"
    )]
    pub icons: Option<Vec<ThreadTurnProviderIcon>>,
    #[serde(default, deserialize_with = "unwrap_or_skip::deserialize")]
    pub access_mode: Option<String>,
    #[serde(default, deserialize_with = "unwrap_or_skip::deserialize")]
    pub delay_minutes: Option<u32>,
}

#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/", optional_fields)]
pub struct ThreadTurnProviderIcon {
    pub src: String,
    #[serde(default, deserialize_with = "unwrap_or_skip::deserialize")]
    pub theme: Option<String>,
}

/// List metadata records for a thread or a single visible turn.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadMetadataListParams {
    pub thread_id: String,
    /// Scope the list to one turn. Repeat the same scope on subsequent pages.
    #[ts(optional = nullable)]
    pub turn_id: Option<String>,
    /// Continuation from this list or from the specified turn's summary metadata page.
    #[ts(optional = nullable)]
    pub cursor: Option<String>,
    /// Maximum number of records to return, defaulting to 128 and capped at 128.
    #[ts(optional = nullable)]
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadMetadataEntry {
    pub turn_id: String,
    /// Original history item for disclosure. Null for facts captured at turn completion.
    pub source_item_id: Option<String>,
    /// Rollout ordinal of the originating item or completion event.
    #[ts(type = "number")]
    pub first_seen_ordinal: i64,
    pub record: ThreadTurnMetadataRecord,
}

/// A page of facts. Multiple entries can refer to the same original item.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadTurnMetadataPage {
    pub data: Vec<ThreadMetadataEntry>,
    /// Continue with `thread/metadata/list` in the same scope. Null marks the end.
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadMetadataListResponse {
    /// Newest turns first, in source order within each turn.
    pub data: Vec<ThreadMetadataEntry>,
    /// Continue in the same scope, including when this page contains no records.
    /// Null marks the end of the list.
    pub next_cursor: Option<String>,
    /// Visible turns scanned on this page whose metadata is pending or unavailable.
    pub unavailable_turn_ids: Vec<String>,
}
