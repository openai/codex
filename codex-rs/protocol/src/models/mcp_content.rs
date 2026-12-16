//! Converts individual MCP content blocks into model-visible tool output.

use super::DEFAULT_IMAGE_DETAIL;
use super::FunctionCallOutputContentItem;
use super::ImageDetail;
use super::ImageReference;
use crate::mcp::Resource;
use crate::mcp::ResourceContent;
use codex_utils_json_equality::equivalent;
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum McpContent<'a> {
    Text {
        text: String,
    },
    Image(#[serde(borrow)] McpMedia<'a>),
    Audio(#[serde(borrow)] McpMedia<'a>),
    ResourceLink {
        #[serde(flatten)]
        _link: Resource,
    },
    Resource {
        #[serde(rename = "resource")]
        _resource: ResourceContent,
    },
}

#[derive(Deserialize)]
struct McpMedia<'a> {
    data: &'a str,
    #[serde(rename = "mimeType", alias = "mime_type")]
    mime_type: Option<&'a str>,
}

impl McpMedia<'_> {
    fn data_url(&self) -> String {
        if self
            .data
            .get(.."data:".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
        {
            self.data.to_owned()
        } else {
            let mime_type = self.mime_type.unwrap_or("application/octet-stream");
            format!("data:{mime_type};base64,{}", self.data)
        }
    }
}

/// An MCP block ready for a tool result. Image URLs stay owned until the caller
/// chooses between a transport string and a shared model-history item.
pub enum McpToolOutput {
    Text(String),
    EncryptedText(String),
    Image {
        image_url: String,
        detail: ImageDetail,
    },
    Audio(String),
}

impl McpToolOutput {
    /// Projects one MCP ContentBlock using its wire discriminator and Codex metadata.
    pub fn from_content_block(block: &Value) -> serde_json::Result<Self> {
        let meta = block.get("_meta");
        Ok(match McpContent::deserialize(block)? {
            McpContent::Text { text } => {
                if meta
                    .and_then(|meta| meta.get("codex/encryptedContent"))
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    Self::EncryptedText(text)
                } else {
                    Self::Text(text)
                }
            }
            McpContent::Image(media) => Self::Image {
                image_url: media.data_url(),
                detail: meta
                    .and_then(|meta| meta.get("codex/imageDetail"))
                    .filter(|detail| detail.is_string())
                    .and_then(|detail| ImageDetail::deserialize(detail).ok())
                    .unwrap_or(DEFAULT_IMAGE_DETAIL),
            },
            McpContent::Audio(media) => Self::Audio(media.data_url()),
            McpContent::ResourceLink { .. } | McpContent::Resource { .. } => {
                Self::Text(serde_json::to_string(block)?)
            }
        })
    }
}

impl FunctionCallOutputContentItem {
    /// Projects one MCP ContentBlock into a model-visible tool result.
    pub fn from_mcp_content_block(block: &Value) -> serde_json::Result<Self> {
        Ok(match McpToolOutput::from_content_block(block)? {
            McpToolOutput::Text(text) => Self::InputText { text },
            McpToolOutput::EncryptedText(encrypted_content) => {
                Self::EncryptedContent { encrypted_content }
            }
            McpToolOutput::Image { image_url, detail } => Self::InputImage {
                image: ImageReference::Inline {
                    image_url: image_url.into(),
                },
                detail: Some(detail),
            },
            McpToolOutput::Audio(audio_url) => Self::inline_audio(audio_url),
        })
    }
}

/// Only bare text blocks can be compatibility copies. Projection loses annotations
/// and also turns resources into text, so inspect the original block.
pub(super) fn is_json_fallback(block: &Value, structured: &RawValue) -> bool {
    let Some(fields) = block.as_object() else {
        return false;
    };
    if fields.len() != 2 || block["type"] != "text" {
        return false;
    }
    let Some(text) = block["text"].as_str() else {
        return false;
    };
    serde_json::from_str(text).is_ok_and(|fallback| equivalent(structured, fallback))
}

pub(super) fn convert_mcp_content_to_items(
    contents: &[Value],
) -> Vec<FunctionCallOutputContentItem> {
    contents
        .iter()
        .map(|block| {
            FunctionCallOutputContentItem::from_mcp_content_block(block).unwrap_or_else(|_| {
                FunctionCallOutputContentItem::InputText {
                    text: serde_json::to_string(block).unwrap_or_else(|_| "<content>".to_string()),
                }
            })
        })
        .collect()
}
