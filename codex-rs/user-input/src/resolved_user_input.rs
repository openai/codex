//! Resolves client and executor inputs. A local attachment carries its captured contents
//! or its read error. Its path is retained for display, labels, and diagnostics.

use crate::local_media::audio_mime_for_path;
use crate::local_media::read_local_audio_url;
use crate::local_media::read_local_image_bytes;
use codex_file_system::EnvironmentAccess;
use codex_file_system::GetMetadataOptions;
use codex_protocol::models::AudioReference;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ContentItemMetadata;
use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::models::MAX_PROMPT_AUDIO_INPUT_BYTES;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::audio_close_tag_text;
use codex_protocol::models::local_audio_open_tag_text_with_path;
use codex_protocol::models::local_image_content_items;
use codex_protocol::models::local_image_content_items_with_label_number;
use codex_protocol::user_input::TextElement;
use codex_protocol::user_input::UserInput;
use codex_utils_image::MAX_PROMPT_IMAGE_INPUT_BYTES;
use codex_utils_image::data_url_from_bytes;
use codex_utils_path_uri::PathUri;
use futures::TryStreamExt;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalImagePreparation {
    Process,
    Defer,
}

/// Per-part attribution and the positions of client images in the rendered message.
#[derive(Default)]
pub struct UserInputMapping {
    pub image_positions: HashMap<usize, usize>,
    pub kinds: Vec<ContentItemKind>,
    pub sources: Vec<ContentItemMetadata>,
}

/// One input admitted to the harness. Clones share captured attachment payloads.
#[derive(Clone, PartialEq, derive_more::Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResolvedUserInput {
    Text {
        #[debug("{:?} <{} bytes>", &text[..text.floor_char_boundary(/*index*/ 512)], text.len())]
        text: String,
        #[serde(default)]
        text_elements: Vec<TextElement>,
    },
    /// Built-in review template selected by Core. Custom instructions use `Text`.
    ReviewPrompt {
        #[debug(skip)]
        text: String,
    },
    Image {
        #[debug(skip)]
        #[serde(flatten)]
        image: Arc<ImageReference>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<ImageDetail>,
    },
    LocalImage {
        path: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<ImageDetail>,
        #[debug(skip)]
        bytes: Result<Arc<[u8]>, String>,
    },
    Audio {
        #[debug(skip)]
        #[serde(flatten)]
        audio: Arc<AudioReference>,
    },
    LocalAudio {
        path: PathBuf,
        #[debug(skip)]
        audio_url: Result<Arc<str>, String>,
    },
    Skill {
        name: String,
        path: PathBuf,
    },
    Mention {
        name: String,
        path: String,
    },
}

impl ResolvedUserInput {
    /// Reads client-selected attachments on this host. Failures remain visible in the message.
    pub fn from_client(input: UserInput) -> Self {
        match InputToResolve::try_from(input) {
            Err(message) => Self::text(message.to_owned()),
            Ok(InputToResolve::Ready(input)) => input,
            Ok(InputToResolve::LocalImage { path, detail }) => {
                let bytes = read_local_image_bytes(&path).map(Arc::from).map_err(|err| {
                    format!(
                        "Codex could not read the local image at `{}`: {err}",
                        path.display()
                    )
                });
                Self::LocalImage {
                    path,
                    detail,
                    bytes,
                }
            }
            Ok(InputToResolve::LocalAudio { path }) => {
                let audio_url = read_local_audio_url(&path).map(Arc::from).map_err(|err| {
                    let name = path.display();
                    if audio_mime_for_path(&path).is_none() {
                        format!("Codex cannot attach audio at `{name}`: unsupported audio format; use wav, mp3, m4a, webm, or ogg.")
                    } else {
                        format!("Codex could not read the local audio at `{name}`: {err}")
                    }
                });
                Self::LocalAudio { path, audio_url }
            }
        }
    }

    /// Resolves model-supplied input before dispatch. Only local paths need the sender's
    /// executor and permissions. An unsupported input or a failed read rejects the batch.
    pub async fn resolve_in_executor<'a, F: EnvironmentAccess>(
        input: UserInput,
        source: impl FnOnce() -> Result<(&'a PathUri, F), String> + Send,
    ) -> Result<Self, String> {
        enum Media {
            Image(Option<ImageDetail>),
            Audio,
        }

        let (path, media) = match InputToResolve::try_from(input)? {
            InputToResolve::Ready(input) => return Ok(input),
            InputToResolve::LocalImage { path, detail } => (path, Media::Image(detail)),
            InputToResolve::LocalAudio { path } => (path, Media::Audio),
        };
        let (cwd, fs) = source()?;
        let uri = cwd
            .join_native_no_dotdot(path.as_os_str().as_encoded_bytes())
            .map_err(|err| format!("local media {err}"))?;
        let (kind, mime, limit) = match media {
            Media::Image(_) => (
                "image",
                "application/octet-stream",
                MAX_PROMPT_IMAGE_INPUT_BYTES,
            ),
            Media::Audio => {
                let mime = uri
                    .basename()
                    .and_then(|name| audio_mime_for_path(Path::new(&name)))
                    .ok_or_else(|| format!("unsupported audio format: {uri}"))?;
                ("audio", mime, MAX_PROMPT_AUDIO_INPUT_BYTES)
            }
        };
        let read_error = |err| format!("failed to read local {kind} at {uri}: {err}");
        if fs
            .get_metadata(&uri, GetMetadataOptions::default())
            .await
            .map_err(read_error)?
            .size
            > limit as u64
        {
            return Err(format!("{kind} input exceeds {limit} bytes"));
        }
        let mut stream = fs.read_file_stream(&uri).await.map_err(read_error)?;
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.try_next().await.map_err(read_error)? {
            if bytes.len().saturating_add(chunk.len()) > limit {
                return Err(format!("{kind} input exceeds {limit} bytes"));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(match media {
            Media::Image(detail) => Self::LocalImage {
                path,
                detail,
                bytes: Ok(bytes.into()),
            },
            Media::Audio => Self::LocalAudio {
                path,
                audio_url: Ok(data_url_from_bytes(mime, &bytes).into()),
            },
        })
    }

    pub fn text(text: String) -> Self {
        Self::Text {
            text,
            text_elements: Vec::new(),
        }
    }

    /// Projects the original client-facing input, including UI text spans and local display paths.
    pub fn to_user_input(&self) -> UserInput {
        match self {
            Self::Text {
                text,
                text_elements,
            } => UserInput::Text {
                text: text.clone(),
                text_elements: text_elements.clone(),
            },
            Self::ReviewPrompt { text } => UserInput::Text {
                text: text.clone(),
                text_elements: Vec::new(),
            },
            Self::Image { image, detail } => UserInput::Image {
                image: image.as_ref().clone(),
                detail: *detail,
            },
            Self::LocalImage { path, detail, .. } => UserInput::LocalImage {
                path: path.clone(),
                detail: *detail,
            },
            Self::Audio { audio } => UserInput::Audio {
                audio: audio.as_ref().clone(),
            },
            Self::LocalAudio { path, .. } => UserInput::LocalAudio { path: path.clone() },
            Self::Skill { name, path } => UserInput::Skill {
                name: name.clone(),
                path: path.clone(),
            },
            Self::Mention { name, path } => UserInput::Mention {
                name: name.clone(),
                path: path.clone(),
            },
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text, .. } | Self::ReviewPrompt { text } => Some(text),
            _ => None,
        }
    }

    pub fn is_uploaded_audio_file(&self) -> bool {
        matches!(self, Self::Audio { audio } if matches!(audio.as_ref(), AudioReference::File { .. }))
    }

    pub fn is_image(&self) -> bool {
        matches!(self, Self::Image { .. } | Self::LocalImage { .. })
    }

    /// Attribute each part while its input is known. Literal user text may look like a media tag.
    pub fn into_message(
        items: &[Self],
        images: LocalImagePreparation,
    ) -> (ResponseInputItem, UserInputMapping) {
        let mut mapping = UserInputMapping::default();
        let mut content = Vec::new();
        let mut image_number = 0;
        let mut audio_number = 0;
        for (index, item) in items.iter().enumerate() {
            let start = content.len();
            match item {
                Self::Text { text, .. } | Self::ReviewPrompt { text } => {
                    content.push(ContentItem::InputText { text: text.clone() })
                }
                Self::Image { image, detail } => {
                    image_number += 1;
                    content.push(ContentItem::InputImage {
                        image: image.as_ref().clone(),
                        detail: Some(detail.unwrap_or(DEFAULT_IMAGE_DETAIL)),
                    });
                }
                Self::LocalImage {
                    path,
                    bytes,
                    detail,
                } => {
                    image_number += 1;
                    let detail = detail.unwrap_or(DEFAULT_IMAGE_DETAIL);
                    match bytes {
                        Ok(bytes) => content.extend(match images {
                            LocalImagePreparation::Process => {
                                local_image_content_items_with_label_number(
                                    path,
                                    bytes.to_vec(),
                                    Some(image_number),
                                    detail,
                                )
                            }
                            LocalImagePreparation::Defer => local_image_content_items(
                                path,
                                data_url_from_bytes("application/octet-stream", bytes),
                                Some(image_number),
                                detail,
                            ),
                        }),
                        Err(message) => content.push(ContentItem::InputText {
                            text: message.clone(),
                        }),
                    }
                }
                Self::Audio { audio } => {
                    audio_number += 1;
                    content.push(ContentItem::InputAudio {
                        audio: audio.as_ref().clone(),
                    });
                }
                Self::LocalAudio { path, audio_url } => {
                    audio_number += 1;
                    match audio_url {
                        Ok(audio_url) => content.extend([
                            ContentItem::InputText {
                                text: local_audio_open_tag_text_with_path(audio_number, path),
                            },
                            ContentItem::InputAudio {
                                audio: AudioReference::Inline {
                                    audio_url: audio_url.to_string(),
                                },
                            },
                            ContentItem::InputText {
                                text: audio_close_tag_text(),
                            },
                        ]),
                        Err(message) => content.push(ContentItem::InputText {
                            text: message.clone(),
                        }),
                    }
                }
                Self::Skill { .. } | Self::Mention { .. } => continue,
            }
            let parts = &content[start..];
            for (offset, part) in parts.iter().enumerate() {
                let (kind, source) = match part {
                    ContentItem::InputImage { .. } => {
                        mapping.image_positions.insert(index, start + offset);
                        ("user.image", ContentItemMetadata::user())
                    }
                    ContentItem::InputAudio { .. } => ("user.audio", ContentItemMetadata::user()),
                    ContentItem::InputText { .. } | ContentItem::OutputText { .. } => match item {
                        Self::LocalImage { .. } if parts.len() > 1 => {
                            ("images.wrapper", ContentItemMetadata::harness())
                        }
                        Self::LocalAudio { .. } if parts.len() > 1 => {
                            ("audio.wrapper", ContentItemMetadata::harness())
                        }
                        Self::LocalImage { .. } => (
                            "user.image_preparation_error",
                            ContentItemMetadata::harness(),
                        ),
                        Self::LocalAudio { .. } => (
                            "user.audio_preparation_error",
                            ContentItemMetadata::harness(),
                        ),
                        Self::ReviewPrompt { .. } => {
                            ("review.prompt", ContentItemMetadata::harness())
                        }
                        _ => ("user.text", ContentItemMetadata::user()),
                    },
                };
                mapping.kinds.push(ContentItemKind(kind.to_string()));
                mapping.sources.push(source);
            }
        }
        (
            ResponseInputItem::Message {
                role: "user".into(),
                content,
                phase: None,
            },
            mapping,
        )
    }
}

/// Separates inputs that are already portable from paths that still require an authorized read.
enum InputToResolve {
    Ready(ResolvedUserInput),
    LocalImage {
        path: PathBuf,
        detail: Option<ImageDetail>,
    },
    LocalAudio {
        path: PathBuf,
    },
}

impl TryFrom<UserInput> for InputToResolve {
    type Error = &'static str;

    fn try_from(input: UserInput) -> Result<Self, Self::Error> {
        let ready = match input {
            UserInput::Text {
                text,
                text_elements,
            } => ResolvedUserInput::Text {
                text,
                text_elements,
            },
            UserInput::Image { image, detail } => ResolvedUserInput::Image {
                image: Arc::new(image),
                detail,
            },
            UserInput::Audio { audio } => ResolvedUserInput::Audio {
                audio: Arc::new(audio),
            },
            UserInput::Skill { name, path } => ResolvedUserInput::Skill { name, path },
            UserInput::Mention { name, path } => ResolvedUserInput::Mention { name, path },
            UserInput::LocalImage { path, detail } => return Ok(Self::LocalImage { path, detail }),
            UserInput::LocalAudio { path } => return Ok(Self::LocalAudio { path }),
            _ => return Err("Codex cannot prepare this input type."),
        };
        Ok(Self::Ready(ready))
    }
}

#[cfg(test)]
#[path = "resolved_user_input_tests.rs"]
mod tests;
