//! Experimental record pages derived from verified local history.

use crate::JsonSchema;
use crate::TS;
use serde::Deserialize;
use serde::Serialize;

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
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(tag = "type", rename_all = "camelCase", export_to = "v2/")]
pub enum ThreadTurnMetadataRecord {
    WebSearch(ThreadTurnMetadataWebSearch),
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadTurnSearchLink {
    pub url: String,
    pub title: Option<String>,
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
