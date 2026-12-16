//! Walks image-bearing rollout fields and projects missing payloads into their enclosing types.

use std::collections::HashSet;
use std::sync::Arc;

use codex_context_fragments::UNAVAILABLE_IMAGE_TEXT;
use codex_context_fragments::replace_unavailable_message_images;
use codex_extension_items::ExtensionItem;
use codex_extension_items::image_generation::GeneratedImageRef;
use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::UserMessageEvent;
use codex_protocol::protocol::UserMessageImageKind;
use codex_protocol::user_input::UserInput;

use super::IMAGE_REFERENCE_PREFIX;
use super::RolloutImage;
use crate::ResponseItemEnvelope;
use crate::RolloutItem;

/// Missing blobs and unusable optional replay originals for this rollout owner.
#[derive(Debug, Default)]
#[must_use = "replace unavailable references in the selected history before returning it"]
pub struct UnavailableRolloutImages {
    pub(super) digests: HashSet<String>,
    // A broken replay entry must never mask a required image with the same digest.
    pub(super) invalid_replay_sources: usize,
}

impl UnavailableRolloutImages {
    /// Reports whether every selected image was available to its owner.
    pub fn is_empty(&self) -> bool {
        self.digests.is_empty() && self.invalid_replay_sources == 0
    }

    /// Checks a typed image slot against the owner-checked misses in this batch.
    fn contains(&self, value: &str) -> bool {
        value
            .strip_prefix(IMAGE_REFERENCE_PREFIX)
            .and_then(|json| serde_json::from_str::<super::Image<'_>>(json).ok())
            .is_some_and(|image| self.digests.contains(image.digest))
    }

    /// Replaces missing image parts while preserving surrounding text, tool calls and turn metadata.
    pub fn replace_in_rollout(&self, items: &mut [RolloutItem]) {
        if !self.is_empty() {
            RolloutImageFields::Unavailable(self).rollout(items);
        }
    }
}

pub(super) fn rollout_images<'a>(
    items: impl IntoIterator<Item = &'a mut RolloutItem>,
) -> Vec<RolloutImage<'a>> {
    let mut fields = Vec::new();
    RolloutImageFields::Collect(&mut fields).rollout(items);
    fields
}

/// Visits typed image fields either to collect them or to repair just the unavailable ones.
pub enum RolloutImageFields<'a, 'visit> {
    /// Collect the borrowed fields for one owner-checked hydration batch.
    Collect(&'visit mut Vec<RolloutImage<'a>>),
    /// Replace unavailable image parts with their enclosing type's missing representation.
    Unavailable(&'visit UnavailableRolloutImages),
}

impl<'a> RolloutImageFields<'a, '_> {
    /// Visit typed parts, borrowing their URLs for loads or replacing missing parts in place.
    pub fn data_urls<T: 'a>(
        &mut self,
        parts: impl IntoIterator<Item = &'a mut T>,
        url: impl Fn(&mut T) -> Option<&mut Arc<str>>,
        placeholder: impl Fn() -> T,
    ) {
        match self {
            Self::Collect(fields) => fields.extend(
                parts
                    .into_iter()
                    .filter_map(url)
                    .map(RolloutImage::data_url),
            ),
            Self::Unavailable(images) => {
                for part in parts {
                    if url(part).is_some_and(|value| images.contains(value)) {
                        *part = placeholder();
                    }
                }
            }
        }
    }

    /// Generated images already use an empty result to represent an omitted payload.
    pub fn base64(&mut self, value: &'a mut Arc<str>) {
        match self {
            Self::Collect(fields) => fields.push(RolloutImage::base64(value)),
            Self::Unavailable(images) if images.contains(value) => *value = Arc::from(""),
            Self::Unavailable(_) => {}
        }
    }

    /// Visits image slots in selected records without changing their order or offsets.
    pub fn rollout(&mut self, items: impl IntoIterator<Item = &'a mut RolloutItem>) {
        for item in items {
            match item {
                RolloutItem::ResponseItem(item) => self.envelope(item),
                RolloutItem::Compacted(item) => {
                    for entry in item
                        .replacement_history
                        .iter_mut()
                        .chain(
                            item.guardian_history
                                .iter_mut()
                                .map(|history| &mut history.0),
                        )
                        .flatten()
                    {
                        self.envelope(entry);
                    }
                }
                RolloutItem::EventMsg { event, .. } => self.event(event),
                _ => {}
            }
        }
    }

    fn envelope(&mut self, envelope: &'a mut ResponseItemEnvelope) {
        self.response(&mut envelope.item);
        let Some(metadata) = &mut envelope.metadata else {
            return;
        };
        // Replay originals are optional. If one is unavailable, keep the prepared
        // image and let replay fall back to it without exposing a blob reference.
        match self {
            Self::Collect(fields) => {
                fields.extend(metadata.image_replay_sources.iter_mut().map(|source| {
                    RolloutImage {
                        value: &mut source.original_data_url,
                        representation: super::ImageRepresentation::ReplaySource,
                    }
                }));
            }
            // Every successfully hydrated original is now a data URL.
            Self::Unavailable(_) => metadata.image_replay_sources.retain(|source| {
                !crate::is_rollout_image_reference(source.original_data_url.as_bytes())
            }),
        }
    }

    fn response(&mut self, item: &'a mut ResponseItem) {
        match item {
            ResponseItem::Message { role, .. }
                if role == "user"
                    && let Self::Unavailable(images) = self =>
            {
                replace_unavailable_message_images(item, |image| {
                    matches!(image,
                    ImageReference::Inline { image_url } if images.contains(image_url))
                });
            }
            ResponseItem::Message { role, content, .. } if role == "user" => {
                if let Self::Collect(fields) = self {
                    fields.extend(content.iter_mut().filter_map(|part| match part {
                        ContentItem::InputImage {
                            image: ImageReference::Inline { image_url },
                            ..
                        } => Some(RolloutImage::data_url(image_url)),
                        _ => None,
                    }));
                }
            }
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                self.function_output(&mut output.body);
            }
            ResponseItem::ImageGenerationCall { result, .. } => self.base64(result),
            _ => {}
        }
    }

    /// Visits image parts in a structured function or custom tool output.
    pub fn function_output(&mut self, output: &'a mut FunctionCallOutputBody) {
        if let FunctionCallOutputBody::ContentItems(content) = output {
            self.data_urls(
                content,
                |part| match part {
                    FunctionCallOutputContentItem::InputImage {
                        image: ImageReference::Inline { image_url },
                        ..
                    } => Some(image_url),
                    _ => None,
                },
                || FunctionCallOutputContentItem::InputText {
                    text: String::from(UNAVAILABLE_IMAGE_TEXT),
                },
            );
        }
    }

    fn event(&mut self, event: &'a mut EventMsg) {
        match event {
            EventMsg::UserMessage(event) => match self {
                Self::Collect(fields) => fields.extend(
                    event
                        .images
                        .iter_mut()
                        .flatten()
                        .map(RolloutImage::data_url),
                ),
                Self::Unavailable(images) => images.replace_in_user_event(event),
            },
            EventMsg::ImageGenerationEnd(event) => {
                if let GeneratedImageRef::Inline { result } = &mut event.image {
                    self.base64(result);
                }
            }
            EventMsg::ItemStarted(event) => self.turn(&mut event.item),
            EventMsg::ItemCompleted(event) => self.turn(&mut event.item),
            EventMsg::RawResponseItem(event) => self.response(&mut event.item),
            _ => {}
        }
    }

    fn turn(&mut self, item: &'a mut TurnItem) {
        match item {
            TurnItem::UserMessage(item) => {
                self.data_urls(
                    &mut item.content,
                    |part| match part {
                        UserInput::Image {
                            image: ImageReference::Inline { image_url },
                            ..
                        } => Some(image_url),
                        _ => None,
                    },
                    || UserInput::Text {
                        text: String::from(UNAVAILABLE_IMAGE_TEXT),
                        text_elements: Vec::new(),
                    },
                );
            }
            TurnItem::FunctionCallOutput(item) => self.function_output(&mut item.output),
            TurnItem::DynamicToolCall(item) => {
                self.data_urls(
                    item.content_items.iter_mut().flatten(),
                    |part| match part {
                        DynamicToolCallOutputContentItem::InputImage { image_url } => {
                            Some(image_url)
                        }
                        _ => None,
                    },
                    || DynamicToolCallOutputContentItem::InputText {
                        text: String::from(UNAVAILABLE_IMAGE_TEXT),
                    },
                );
            }
            TurnItem::ImageGeneration(item) => self.base64(&mut item.result),
            TurnItem::Extension(ExtensionItem::ImageGeneration(item)) => {
                if let GeneratedImageRef::Inline { result } = &mut item.image {
                    self.base64(result);
                }
            }
            _ => {}
        }
    }
}

impl UnavailableRolloutImages {
    fn replace_in_user_event(&self, event: &mut UserMessageEvent) {
        let Some(urls) = &mut event.images else {
            return;
        };
        let keep: Vec<_> = urls.iter().map(|url| !self.contains(url)).collect();
        if keep.iter().all(|keep| *keep) {
            return;
        }
        let mut positions = keep.iter().copied();
        urls.retain(|_| positions.next().unwrap_or(true));
        let mut positions = keep.iter().copied();
        event
            .image_details
            .retain(|_| positions.next().unwrap_or(true));
        let mut positions = keep.iter().copied();
        event.image_order.retain(|kind| {
            *kind != UserMessageImageKind::Inline || positions.next().unwrap_or(true)
        });
        if !event.message.is_empty() {
            event.message.push('\n');
        }
        event.message.push_str(UNAVAILABLE_IMAGE_TEXT);
    }
}
