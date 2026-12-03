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
