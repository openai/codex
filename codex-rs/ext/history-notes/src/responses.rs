//! Result types shared by the local tools and the hosted Code Mode signatures.

use crate::requests::HistoryRole;
use codex_protocol::models::FunctionCallOutputContentItem;
use schemars::JsonSchema;
use serde::Serialize;

pub(crate) type HistoryListWindowsResult = Page<(String, usize)>;
pub(crate) type HistoryListItemsResult = Page<ListedItem>;
pub(crate) type HistorySearchContentsResult = Page<SearchMatch>;
pub(crate) type NotesListFilesByPrefixResponse = Page<FileMetadata>;
pub(crate) type NotesSearchContentsResponse = Page<FileMatches>;

#[derive(Serialize, JsonSchema)]
pub(crate) struct Page<R> {
    pub(crate) results: Vec<R>,
    pub(crate) n_returned: usize,
    /// Trailing results omitted from the selection to fit the output budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rows_omitted: Option<usize>,
    /// Continue with the same arguments to fetch the next rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_cursor: Option<String>,
}

#[derive(Clone, Serialize, JsonSchema)]
pub(crate) struct ItemMetadata {
    pub(crate) timestamp: String,
    pub(crate) role: HistoryRole,
    pub(crate) tool_namespace: Option<String>,
    pub(crate) tool_name: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ItemLocation {
    pub(crate) agent_name: String,
    pub(crate) window_id: String,
    pub(crate) item_id: String,
    #[serde(flatten)]
    pub(crate) metadata: ItemMetadata,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ListedItem {
    #[serde(flatten)]
    pub(crate) location: ItemLocation,
    pub(crate) truncated_content: String,
    /// Text or attachments were omitted. Use history.read_item for the full item.
    pub(crate) content_incomplete: bool,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct SearchMatch {
    #[serde(flatten)]
    pub(crate) location: ItemLocation,
    pub(crate) matched_snippet: String,
    /// Text or attachments were omitted. Use history.read_item for the full item.
    pub(crate) content_incomplete: bool,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct HistoryReadItemResult {
    #[serde(flatten)]
    pub(crate) metadata: ItemMetadata,
    pub(crate) content: String,
    /// Total characters in the item.
    pub(crate) n_chars: usize,
    /// Continue at this offset if it is less than n_chars.
    pub(crate) next_offset_chars: usize,
    /// Ordered media attached to the returned range.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) attachments: Vec<FunctionCallOutputContentItem>,
}

#[derive(JsonSchema, Serialize)]
pub(crate) struct FileMetadata {
    pub(crate) path: String,
    pub(crate) n_lines: usize,
    pub(crate) size_in_bytes: usize,
}

#[derive(JsonSchema, Serialize)]
pub(crate) struct NotesReadFileResponse {
    pub(crate) text: String,
    /// Lines touched by this page, including partial lines.
    pub(crate) returned_lines: usize,
    /// Pass as offset_chars with the same path and line range. Absent at the end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_offset_chars: Option<usize>,
}

#[derive(JsonSchema, Serialize)]
pub(crate) struct FileMatches {
    pub(crate) path: String,
    pub(crate) matches: Vec<(usize, String)>,
    /// The sole displayed line is shortened. Use notes.read_file with its line number.
    pub(crate) line_truncated: bool,
    /// Total matching lines in the file.
    pub(crate) match_count: usize,
    /// Continue this file's matching lines independently of the next page of files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_cursor: Option<String>,
}

#[derive(JsonSchema, Serialize)]
pub(crate) struct WriteResult {
    pub(crate) path: String,
    pub(crate) old_line_count: usize,
    pub(crate) new_line_count: usize,
    pub(crate) line_delta: i64,
    pub(crate) size_in_bytes: usize,
}
