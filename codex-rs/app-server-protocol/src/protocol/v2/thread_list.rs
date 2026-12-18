//! Image references for history responses. Inputs and persisted items keep their original types.

use super::ImageGenerationFailure;
use super::ImageGenerationInputImage;
use super::ThreadItem;
use super::ThreadItemEntry;
use super::ThreadItemsListPage;
use super::ThreadItemsListResponse;
use super::ThreadTurnMetadataPage;
use super::ThreadTurnsListPage;
use super::ThreadTurnsListResponse;
use super::ThreadTurnsListTurn;
use super::Turn;
use super::UserInput;
use crate::ClientResponsePayload;
use crate::JsonSchema;
use crate::TS;
use codex_protocol::models::ImageDetail;
use codex_utils_path_uri::EnvironmentPathUri;
use codex_utils_path_uri::LegacyAppPathString;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadImageRef {
    pub turn_id: String,
    pub item_id: String,
    /// Position in the full user content array, or zero for a generated image.
    pub index: u32,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Client message ID and zero-based image attachment position, if available.
    pub source_key: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(untagged)]
#[ts(untagged, export_to = "v2/")]
pub enum ThreadListInput {
    Input(UserInput),
    Deferred(DeferredImageInput),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(tag = "type", export_to = "v2/")]
pub enum DeferredImageInput {
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    Image {
        image_ref: ThreadImageRef,
        #[serde(default)]
        detail: Option<ImageDetail>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(untagged)]
#[ts(untagged, export_to = "v2/")]
pub enum ThreadListItem {
    Item(ThreadItem),
    Deferred {
        #[serde(flatten)]
        item: ThreadItem<DeferredImagePayload>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(tag = "type", export_to = "v2/")]
pub enum DeferredImagePayload {
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    UserMessage {
        id: String,
        client_id: Option<String>,
        content: Vec<ThreadListInput>,
    },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    ImageGeneration {
        id: String,
        status: String,
        revised_prompt: Option<String>,
        image_ref: Box<ThreadImageRef>,
        #[serde(default)]
        transparent_background: Option<bool>,
        failure: Option<Box<ImageGenerationFailure>>,
        #[serde(
            default,
            deserialize_with = "codex_extension_items::image_generation::deserialize_saved_image_path",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "Option<codex_utils_absolute_path::AbsolutePathBuf>")]
        #[ts(as = "Option<codex_utils_absolute_path::AbsolutePathBuf>", optional)]
        saved_path: Option<LegacyAppPathString>,
        #[ts(optional, as = "Option<Option<EnvironmentPathUri>>")]
        saved_path_uri: Option<Box<EnvironmentPathUri>>,
        #[ts(optional, as = "Option<Option<String>>")]
        saved_path_display: Option<Box<str>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<_>", optional)]
        input_images: Vec<ImageGenerationInputImage>,
        generation_id: Option<String>,
        #[serde(default, skip_serializing_if = "Map::is_empty")]
        #[ts(as = "Option<_>", optional)]
        image_metadata: Map<String, Value>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadListEntry {
    #[serde(flatten)]
    pub entry: ThreadItemEntry<ThreadListItem>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[ts(export_to = "v2/")]
pub struct ThreadListTurn {
    #[serde(flatten)]
    pub turn: Turn<ThreadListItem>,
    /// First page of saved metadata, if available.
    pub metadata: Option<ThreadTurnMetadataPage>,
}

/// The original rows already serialize correctly when no images are deferred.
/// Both variants serialize as a single array, including on mixed-image pages.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(untagged)]
pub enum ThreadListRows<T, U> {
    Original(Vec<T>),
    Projected(Vec<U>),
}

pub type ThreadItemRows = ThreadListRows<ThreadItemEntry, ThreadListEntry>;
pub type ThreadTurnRows = ThreadListRows<ThreadTurnsListTurn, ThreadListTurn>;

impl From<ThreadItemsListResponse> for ClientResponsePayload {
    fn from(page: ThreadItemsListResponse) -> Self {
        Self::ThreadItemsList(ThreadItemsListPage {
            data: ThreadListRows::Original(page.data),
            next_cursor: page.next_cursor,
            backwards_cursor: page.backwards_cursor,
        })
    }
}

impl From<ThreadTurnsListResponse> for ClientResponsePayload {
    fn from(page: ThreadTurnsListResponse) -> Self {
        Self::ThreadTurnsList(ThreadTurnsListPage {
            data: ThreadListRows::Original(page.data),
            items_revision: page.items_revision,
            next_cursor: page.next_cursor,
            backwards_cursor: page.backwards_cursor,
        })
    }
}
