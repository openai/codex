use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::EnvironmentPathUri;
use codex_utils_path_uri::LegacyAppPathString;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;
use serde_with::serde_as;
use std::sync::Arc;
use ts_rs::TS;

#[derive(Debug, Clone, Deserialize, Serialize, TS, JsonSchema, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(tag = "type", rename_all = "camelCase")]
pub enum ImageGenerationFailure {
    UsageLimitExceeded {
        #[serde(rename = "limitId")]
        #[ts(rename = "limitId")]
        limit_id: String,
        #[serde(rename = "resetsAt")]
        #[ts(rename = "resetsAt")]
        #[ts(type = "number | null")]
        resets_at: Option<i64>,
    },
}

/// An image file read for this request, with the path as it appears on the source computer.
#[derive(Debug, Clone, Deserialize, Serialize, TS, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub struct ImageGenerationInputImage {
    pub path: LegacyAppPathString,
    #[ts(optional, as = "Option<Option<EnvironmentPathUri>>")]
    pub path_uri: Option<EnvironmentPathUri>,
    /// Lowercase SHA-256 of the file bytes read before image normalization.
    pub sha256: String,
}

// Standalone image-generation item owned by the image extension. This is also
// the field-level representation exposed by app-server; core and rollout
// persistence only carry it inside an ExtensionItem envelope.
#[serde_as]
#[derive(Debug, Clone, Deserialize, Serialize, TS, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub struct ImageGenerationItem {
    pub id: String,
    pub status: String,
    pub revised_prompt: Option<String>,
    #[serde(flatten)]
    pub image: GeneratedImageRef,
    #[serde(default)]
    #[ts(optional)]
    pub transparent_background: Option<bool>,
    #[serde(default)]
    pub failure: Option<ImageGenerationFailure>,
    /// Absolute spelling on the producing machine, which can run another OS.
    #[serde(
        default,
        deserialize_with = "deserialize_saved_image_path",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<AbsolutePathBuf>")]
    #[ts(as = "Option<AbsolutePathBuf>", optional)]
    pub saved_path: Option<LegacyAppPathString>,
    #[ts(optional, as = "Option<Option<EnvironmentPathUri>>")]
    pub saved_path_uri: Option<Box<EnvironmentPathUri>>,
    /// Original spelling for display only when the file's machine is unknown
    /// and the legacy savedPath field cannot represent the path on this OS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub saved_path_display: Option<Box<str>>,
    /// Observed file inputs for a completed generation, absent on older items.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(as = "Option<_>", optional)]
    pub input_images: Vec<ImageGenerationInputImage>,
    /// Exact nested ImageGen request ID retained only for in-process analytics.
    ///
    /// This is deliberately excluded from the extension/app-server wire shape
    /// and rollout persistence because it is not a client-facing item field.
    #[serde(skip)]
    #[schemars(skip)]
    #[ts(skip)]
    pub imagegen_request_id: Option<String>,
    /// Image generation identifier for the generated image, when provided by the image backend.
    #[serde(default)]
    pub generation_id: Option<String>,
    /// Per-image metadata selected by the backend for the receiving surface.
    #[serde_as(deserialize_as = "serde_with::DefaultOnError")]
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    #[ts(as = "Option<_>", optional)]
    pub image_metadata: Map<String, Value>,
}

/// Keep the producer's absolute path on the wire. A Windows reader must be
/// able to replay a POSIX receipt and vice versa. Never resolve a relative
/// spelling against a deserializer's working directory.
pub fn deserialize_saved_image_path<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<LegacyAppPathString>, D::Error> {
    let path = Option::<LegacyAppPathString>::deserialize(deserializer)?;
    if let Some(path) = &path
        && (path.as_str().contains('\0')
            || (!path.as_str().starts_with('/') && path.to_inferred_path_uri().is_none()))
    {
        return Err(serde::de::Error::custom(
            "expected an absolute saved image path",
        ));
    }
    Ok(path)
}

/// Either inline generated-image data or its durable attachment-store identity.
///
/// `File` must remain first so rollouts written during the migration, which contain both an empty
/// `result` and a `fileId`, retain the file reference when deserialized.
#[derive(Debug, Clone, Deserialize, Serialize, TS, JsonSchema, PartialEq)]
#[serde(untagged)]
#[ts(untagged)]
pub enum GeneratedImageRef {
    File {
        #[serde(rename = "fileId")]
        #[ts(rename = "fileId")]
        file_id: String,
    },
    Inline {
        result: Arc<str>,
    },
}
